//! A single replaceable Visual Bell for nonblocking session-management feedback.
use super::*;
use crate::ui::desktop::visual_bell;

pub(super) struct Bell {
    message: String,
    icon: &'static str,
    _dismiss: gpui::Task<()>,
}

pub(crate) fn show_error_feedback(window: gpui::AnyWindowHandle, body: &str, cx: &mut App) {
    if let Some(shell) = window.downcast::<Shell>() {
        let _ = shell.update(cx, |host, _, cx| {
            host.show_visual_bell(body, "sign-in-warning", cx);
        });
    }
}

impl Shell {
    pub(super) fn show_visual_bell(
        &mut self,
        message: &str,
        icon: &'static str,
        cx: &mut Context<Self>,
    ) {
        let message = visual_bell::message(message);
        let dismiss = cx.spawn(async move |host, cx| {
            cx.background_executor().timer(visual_bell::DURATION).await;
            let _ = host.update(cx, |host, cx| {
                host.visual_bell = None;
                cx.notify();
            });
        });
        // Replacing a bell cancels its expiry task; it cannot dismiss a newer notice.
        self.visual_bell = Some(Bell { message, icon, _dismiss: dismiss });
        cx.notify();
    }

    fn feedback_session(&self) -> Option<&str> {
        // Navigation can retain a session's selection and in-flight opening.
        // The invitation form presents its own submitted join's result.
        if self.sidebar_volumes
            || self.browser.is_some()
            || self.personal.is_some()
            || self.new_session.is_some()
            || self.invitation.is_some()
            || self.join_dialog.is_some()
            || self.joining
        {
            return None;
        }
        self.opening.as_deref().or_else(|| self.selected_session_id())
    }

    pub(super) fn visible_opening_error(&self) -> Option<&str> {
        let (session, message) = self.opening_error.as_ref()?;
        (self.feedback_session() == Some(session.as_str())).then_some(message)
    }

    pub(super) fn visible_transfer(&self) -> Option<&TransferStatus> {
        if self.last_transfer.kind == TransferKind::Failed
            && let Some(session) = self.last_transfer.session.as_deref()
            && self.feedback_session() != Some(session)
        {
            return None;
        }
        Some(&self.last_transfer)
    }

    pub(super) fn present_feedback(&mut self, window: &Window, cx: &mut Context<Self>) {
        let error =
            visible_error(&self.error, self.visible_opening_error(), self.visible_transfer())
                .or(window.accessibility_error())
                .unwrap_or_default()
                .to_owned();
        if error.is_empty() {
            self.alerted_error.clear();
        } else if error != self.alerted_error {
            self.alerted_error = error.clone();
            crate::ui::desktop::alert::show_in_window(
                crate::ui::desktop::alert::Kind::Recoverable,
                &error,
                window.window_handle(),
                cx,
            );
        }
        let update = self
            .selected_details()
            .filter(|prepared| self.feedback_session() == Some(prepared.session.id.as_str()))
            .and_then(|prepared| {
                prepared.update.clone().map(|update| (prepared.session.id.clone(), update))
            });
        if update != self.update_notice {
            if let Some((_, status)) = &update {
                match status.kind {
                    crate::engine::UpdateKind::Failed => crate::ui::desktop::alert::show_in_window(
                        crate::ui::desktop::alert::Kind::Recoverable,
                        &status.message,
                        window.window_handle(),
                        cx,
                    ),
                    crate::engine::UpdateKind::Paused => {
                        self.show_visual_bell(&status.message, "session-share", cx);
                    }
                }
            }
            self.update_notice = update;
        }
    }

    pub(super) fn render_visual_bell(&mut self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let bell = self.visual_bell.as_ref()?;
        let message = bell.message.clone();
        let icon = bell.icon;
        Some(visual_bell::render(icon, self.host_text(HostText::VisualBell, message, cx)))
    }
}

// Transfer errors belong to the transfer state, not the independently retained
// local operation error. Retrying a transfer must not clear another error.
fn visible_error<'a>(
    local: &'a str,
    opening: Option<&'a str>,
    transfer: Option<&'a TransferStatus>,
) -> Option<&'a str> {
    if !local.is_empty() {
        return Some(local);
    }
    if opening.is_some() {
        return opening;
    }
    let transfer = transfer?;
    (transfer.kind == TransferKind::Failed)
        .then(|| transfer.message.as_deref().unwrap_or("Transfer failed"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert isolated native feedback state.")]
mod tests {
    use super::*;

    #[gpui::test]
    fn update_failures_and_paused_status_use_expiring_bells(cx: &mut gpui::TestAppContext) {
        // Distinguish failed and canceled updates without changing session content layout.
        let (host, window, _) = test_support::host(cx);
        window.update(cx, |_, window, _| window.activate_window()).unwrap();
        let id = crate::identifier::encode(&[0x01; 32]);
        host.update(cx, |host, cx| {
            host.sidebar_session = Some(id.clone());
            host.sessions = vec![SessionRow {
                app: test_support::app_identity(),
                reference: String::new(),
                id: id.clone(),
                build_state: crate::engine::builds::BuildState::Ready,
                app_name: Some("Example".into()),
                resolved_build_id: crate::identifier::encode(&[0x02; 32]),
            }];
            host.selected = Some(crate::engine::reply::PreparedSession {
                session: crate::store::Session {
                    id: id.clone(),
                    selector: crate::store::BuildSelector::Exact {
                        build_id: crate::identifier::encode(&[0x02; 32]),
                    },
                    resolved_build_id: crate::identifier::encode(&[0x02; 32]),
                    root_volume: crate::store::Id::from_bytes([1; 16]),
                    shared_volume: None,
                    app: crate::package::AppIdentity {
                        publisher: crate::store::Id::from_bytes([3; 16]),
                        app_id: "test".into(),
                    },

                    creator: crate::store::Id::from_bytes([3; 16]),
                    update_authority: crate::store::UpdateAuthority::Creator,
                },
                invitation: String::new(),
                availability: String::new(),
                update: None,
            });
            cx.notify();
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(size(px(800.), px(560.)));
        visual.run_until_parked();
        let before = visual.debug_bounds("session-content").unwrap();
        // Background results still belong to the window that owns the update.
        visual.deactivate_window();
        assert!(visual.update(|_, cx| cx.active_window().is_none()));
        host.update(&mut visual, |host, cx| {
            host.selected.as_mut().unwrap().update = Some(crate::engine::UpdateStatus {
                kind: crate::engine::UpdateKind::Failed,
                build_id: None,
                message: "Updates unavailable. Check for updates to try again.".into(),
            });
            cx.notify();
        });
        visual.run_until_parked();
        assert_eq!(before, visual.debug_bounds("session-content").unwrap());
        assert!(visual.debug_bounds("visual-bell").is_some());
        assert_eq!(
            visual.update(|_, cx| crate::ui::desktop::alert::take_presented(cx)),
            vec![(
                crate::ui::desktop::alert::Kind::Recoverable,
                "Updates unavailable. Check for updates to try again.".into()
            )],
        );
        visual.executor().advance_clock(std::time::Duration::from_secs(6));
        host.update(&mut visual, |_, cx| cx.notify());
        visual.run_until_parked();
        assert!(visual.update(|_, cx| crate::ui::desktop::alert::take_presented(cx)).is_empty());
        host.update(&mut visual, |host, cx| {
            host.selected.as_mut().unwrap().update = Some(crate::engine::UpdateStatus {
                kind: crate::engine::UpdateKind::Paused,
                build_id: None,
                message: "Local update canceled. Publication may already have finished.".into(),
            });
            cx.notify();
        });
        visual.run_until_parked();
        assert_eq!(before, visual.debug_bounds("session-content").unwrap());
        host.read_with(&visual, |host, _| {
            assert_eq!(
                host.visual_bell.as_ref().unwrap().message,
                "Local update canceled. Publication may already have finished."
            );
        });
        assert!(visual.update(|_, cx| crate::ui::desktop::alert::take_presented(cx)).is_empty());
        visual.executor().advance_clock(std::time::Duration::from_secs(6));
        visual.run_until_parked();
        host.update(&mut visual, |_, cx| cx.notify());
        visual.run_until_parked();
        assert!(host.read_with(&visual, |host, _| host.visual_bell.is_none()));
    }

    #[gpui::test]
    fn replacing_a_bell_keeps_the_new_notice_until_its_own_expiry(cx: &mut gpui::TestAppContext) {
        let (host, _, _) = test_support::host(cx);
        host.update(cx, |host, cx| host.show_visual_bell("First", "session-share", cx));
        cx.run_until_parked();
        cx.executor().advance_clock(std::time::Duration::from_secs(4));
        host.update(cx, |host, cx| host.show_visual_bell("Second", "session-share", cx));
        cx.run_until_parked();
        cx.executor().advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        host.read_with(cx, |host, _| {
            assert_eq!(host.visual_bell.as_ref().unwrap().message, "Second")
        });
        cx.executor().advance_clock(std::time::Duration::from_secs(4));
        cx.run_until_parked();
        assert!(host.read_with(cx, |host, _| host.visual_bell.is_none()));
    }

    #[gpui::test]
    fn recoverable_errors_report_once_until_cleared(cx: &mut gpui::TestAppContext) {
        // Render changing, repeated and recurring failures through the feedback owner.
        let (host, _, requests) = test_support::host(cx);
        for (local, transfer, expected) in [
            (
                "Invalid invitation — café 🌱",
                "Transfer failed",
                Some("Invalid invitation — café 🌱"),
            ),
            ("Invalid invitation — café 🌱", "Transfer failed", None),
            ("Try another link", "Transfer failed", Some("Try another link")),
            ("", "Transfer failed", Some("Transfer failed")),
            ("", "Transfer failed", None),
            ("", "", None),
            ("", "Transfer failed", Some("Transfer failed")),
        ] {
            host.update(cx, |host, cx| {
                host.error = local.into();
                host.last_transfer = if transfer.is_empty() {
                    TransferStatus::default()
                } else {
                    TransferStatus {
                        kind: TransferKind::Failed,
                        message: Some(transfer.into()),
                        ..Default::default()
                    }
                };
                cx.notify();
            });
            cx.run_until_parked();
            let presented = cx.update(crate::ui::desktop::alert::take_presented);
            assert_eq!(
                presented,
                expected
                    .into_iter()
                    .map(|message| {
                        (crate::ui::desktop::alert::Kind::Recoverable, message.to_owned())
                    })
                    .collect::<Vec<_>>()
            );
        }
        assert!(requests.try_recv().is_err(), "displaying failures does not dispatch runtime work");
    }

    #[test]
    fn bell_messages_are_single_line_and_mark_admission_truncation() {
        // Preserve short Unicode text and exact boundaries while bounding multiline input.
        assert_eq!(visual_bell::message("Copied café 🌱"), "Copied café 🌱");
        assert_eq!(
            visual_bell::message("one\nline\r\nwith\ttabs\u{0085}and\u{2028}Unicode\u{2029}breaks"),
            "one line  with tabs and Unicode breaks"
        );
        assert_eq!(visual_bell::message(""), "");
        let exact = "é".repeat(visual_bell::MAX_MESSAGE_CHARS);
        assert_eq!(visual_bell::message(&exact), exact);
        assert_eq!(visual_bell::message(&format!("{exact}x")), format!("{}...", "é".repeat(253)));
        let long = visual_bell::message(&"🌱".repeat(1000));
        assert_eq!(long.chars().count(), visual_bell::MAX_MESSAGE_CHARS);
        assert!(long.ends_with("..."));
        assert!(long.len() <= 1024);
    }

    #[gpui::test]
    fn failed_open_is_presented_only_for_its_session(cx: &mut gpui::TestAppContext) {
        let (host, window, requests, responses) = test_support::host_with_responses(cx);
        let session = crate::identifier::encode(&[2; 32]);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let failed = TransferStatus {
            kind: TransferKind::Failed,
            session: Some(session.clone()),
            message: Some("World index access denied".into()),
            ..Default::default()
        };
        let check = |visual: &mut gpui::VisualTestContext, visible| {
            visual.run_until_parked();
            let warning = visual.update(|window, _| {
                window
                    .accessibility_nodes_for_test()
                    .any(|(_, node)| node.value() == Some("Synchronization failed"))
            });
            assert_eq!(warning, visible);
            let alerts = visual.update(|_, cx| crate::ui::desktop::alert::take_presented(cx));
            if visible {
                assert_eq!(
                    alerts,
                    [(
                        crate::ui::desktop::alert::Kind::Recoverable,
                        "World index access denied".into()
                    )]
                );
            } else {
                assert!(alerts.is_empty());
            }
        };
        let reply = || WorkerResponse::from_reply(Ok(Reply::Transfer { transfer: failed.clone() }));
        // The launcher first observes an older opener's raw result.
        responses.try_send(reply()).unwrap();
        check(&mut visual, false);
        host.update(&mut visual, |host, cx| host.open_retained(session.clone(), cx).unwrap());
        let Message::Request(prepare) = requests.try_recv().unwrap() else { panic!("prepare") };
        assert!(
            matches!(&prepare.request, Request::PrepareSession { session: id } if id == &session)
        );
        let mut account = WorkerResponse::new(Ok(()));
        account.account_transfer = Some(failed.clone());
        responses.try_send(account).unwrap();
        check(&mut visual, false);
        let mut failure = reply();
        failure.session = Some(session.clone());
        failure.credit = prepare.credit;
        responses.try_send(failure).unwrap();
        check(&mut visual, true);

        // Retry, then browse a different volume before PrepareSession answers.
        host.update(&mut visual, |host, cx| host.open_retained(session.clone(), cx).unwrap());
        let Message::Request(retry) = requests.try_recv().unwrap() else { panic!("retry") };
        assert!(
            matches!(&retry.request, Request::PrepareSession { session: id } if id == &session)
        );
        host.update(&mut visual, |host, cx| {
            let volume = crate::store::Volume {
                id: crate::store::Id::from_bytes([3; 16]),
                name: "Personal".into(),
                owner: host.account.id,
                personal: true,
                share_key_with_service: false,
            };
            assert!(host.select_volume(volume, cx));
            assert_eq!(host.selected_session_id(), Some(session.as_str()));
        });
        let mut direct = WorkerResponse::new(Err("This session was removed".into()));
        direct.session = Some(session.clone());
        direct.credit = retry.credit;
        responses.try_send(direct).unwrap();
        check(&mut visual, false);
        host.read_with(&visual, |host, _| {
            assert_eq!(
                host.opening_error,
                Some((session.clone(), "This session was removed".into()))
            );
            assert!(host.error.is_empty());
        });

        // Further raw opener results cannot overwrite unrelated account work.
        for (kind, message) in
            [(TransferKind::Running, "Connecting…"), (TransferKind::Failed, "Account sync failed")]
        {
            let status =
                TransferStatus { kind, message: Some(message.into()), ..Default::default() };
            let mut account = WorkerResponse::new(Ok(()));
            account.account_transfer = Some(status.clone());
            responses.try_send(account).unwrap();
            visual.run_until_parked();
            responses.try_send(reply()).unwrap();
            visual.run_until_parked();
            host.read_with(&visual, |host, _| {
                assert_eq!(host.visible_transfer(), Some(&status));
                assert!(host.visible_opening_error().is_none());
            });
            let alerts = visual.update(|_, cx| crate::ui::desktop::alert::take_presented(cx));
            if kind == TransferKind::Failed {
                assert_eq!(
                    alerts,
                    [(crate::ui::desktop::alert::Kind::Recoverable, message.to_owned())]
                );
            } else {
                assert!(alerts.is_empty());
            }
        }
    }

    struct BellFixture(Entity<Shell>);

    impl Render for BellFixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let bell = self.0.update(cx, |host, cx| host.render_visual_bell(cx));
            div().size_full().relative().children(bell)
        }
    }

    #[gpui::test]
    fn bell_text_stays_on_one_line_inside_narrow_and_normal_windows(cx: &mut gpui::TestAppContext) {
        // Exercise the production overlay and its accessible text at constrained widths.
        let (host, _, _) = test_support::host(cx);
        let (_, visual) = cx.add_window_view(|_, _| BellFixture(host.clone()));
        for message in [
            "Copied café 🌱".to_owned(),
            "Copied account info ".repeat(30),
            "First line\nSecond line\tUnicode\u{2028}separator".into(),
        ] {
            host.update(visual, |host, cx| host.show_visual_bell(&message, "menu-check", cx));
            let expected = visual_bell::message(&message);
            for width in [800., 180., 800.] {
                visual.simulate_resize(size(px(width), px(120.)));
                visual.run_until_parked();
                let bell = visual.debug_bounds("visual-bell").unwrap();
                let text = visual.debug_bounds("visual-bell-label").unwrap();
                assert_eq!(bell.size.height, px(28.));
                assert_eq!(bell.center().x, px(width / 2.));
                assert!(bell.left() >= px(16.) && bell.right() <= px(width - 16.));
                assert!(text.size.height <= bell.size.height);
                assert!(text.left() >= bell.left() && text.right() <= bell.right());
                visual.update(|window, _| {
                    let node = window
                        .accessibility_nodes_for_test()
                        .map(|(_, node)| node)
                        .find(|node| node.value() == Some(expected.as_str()))
                        .unwrap();
                    assert_eq!(node.live(), Some(gpui::accesskit::Live::Polite));
                });
            }
        }
    }

    #[test]
    fn transfer_retry_removes_only_its_own_error() {
        let failed = TransferStatus {
            kind: TransferKind::Failed,
            message: Some("AP timed out".into()),
            ..Default::default()
        };
        let complete = TransferStatus { kind: TransferKind::Complete, ..Default::default() };
        assert_eq!(super::visible_error("", None, Some(&failed)), Some("AP timed out"));
        assert_eq!(super::visible_error("", None, Some(&complete)), None);
        assert_eq!(
            super::visible_error("Invalid app view", None, Some(&failed)),
            Some("Invalid app view")
        );
        assert_eq!(
            super::visible_error("Invalid app view", None, Some(&complete)),
            Some("Invalid app view")
        );
    }
}
