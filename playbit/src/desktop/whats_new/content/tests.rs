use super::*;

#[gpui::test]
fn wrapped_bullets_reserve_their_painted_height(cx: &mut gpui::TestAppContext) {
    use gpui::{
        accesskit::{Action, ActionRequest, Role, TreeId},
        px,
    };
    struct Pane(Entity<Content>);
    impl Render for Pane {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(px(784.)).h(px(560.)).child(self.0.clone())
        }
    }
    cx.text_system()
        .add_fonts(vec![
            std::borrow::Cow::Borrowed(crate::ui::desktop::UI_FONT_DATA),
            std::borrow::Cow::Borrowed(include_bytes!(
                "../../../../assets/JetBrainsMonoNL-Medium.ttf"
            )),
        ])
        .expect("reader fonts");
    let window = cx.add_window(|_, cx| Pane(cx.new(|cx| {
        let source = "## Dec 7 (v1)\n- Use `pb run --incognito` to try an app on temporary copies of your data before opening the original in [Apps](playbit:view:apps).\n- Open an app's document schema from Finder or the app inspector. You can undo edits and review your changes before saving.\n- Restore items from Trash and choose whether someone can view or edit the files when sharing [volumes](playbit:view:volumes).";
        Content::with_source(source, cx)
    })));
    cx.run_until_parked();
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    for scale in [1., 1.25] {
        visual.update(|window, cx| {
            window.set_rem_size(px(16. * scale));
            window.refresh();
            drop(window.draw(cx));
        });
        let target_node = visual.update(|window, _| {
            window
                .accessibility_nodes_for_test()
                .find(|(_, n)| n.role() == Role::Link && n.label() == Some("Apps"))
                .expect("Apps link")
                .0
        });
        visual.simulate_accessibility_action(ActionRequest {
            action: Action::Focus,
            target_node,
            target_tree: TreeId::ROOT,
            data: None,
        });
        visual.update(|window, cx| {
            drop(window.draw(cx));
            let rect = |prefix, role| {
                window
                    .accessibility_nodes_for_test()
                    .find(|(_, n)| {
                        n.role() == role
                            && n.value().or(n.label()).is_some_and(|s| s.starts_with(prefix))
                    })
                    .and_then(|(_, n)| n.bounds())
                    .expect("painted note geometry")
            };
            let rows = ["Use pb", "Open an app", "Restore items"].map(|s| rect(s, Role::Label));
            let unit = f64::from(scale);
            for row in &rows {
                assert_eq!(row.x0, 36. * unit);
                assert_eq!(row.width(), 460. * unit);
                assert!(row.height() >= 40. * unit, "{row:?}");
            }
            for pair in rows.windows(2) {
                assert_eq!(pair[1].y0 - pair[0].y1, 8. * unit);
            }
            // Links end the first and last bullets. Their last painted line must sit in
            // the paragraph's measured box even when keyboard focus changes its style.
            for (link, row) in [("Apps", rows[0]), ("volumes", rows[2])] {
                let link = rect(link, Role::Link);
                assert!(link.x0 >= row.x0 && link.x1 <= row.x1 && link.width() > 0.);
                assert_eq!(link.y1, row.y1);
            }
        });
    }
}

#[gpui::test]
fn keyboard_pointer_and_voiceover_follow_inline_links(cx: &mut gpui::TestAppContext) {
    use gpui::accesskit::{Action, ActionRequest, Role, TreeId};
    const URL: &str = "https://example.org/notes";
    let event = Rc::new(std::cell::Cell::new(None));
    let record = event.clone();
    let window = cx.add_window(|_, cx| {
        let source =
            format!("## Dec 7 (v1.0)\n- Visit [Apps](playbit:view:apps) or [Docs]({URL}).");
        cx.subscribe_self(move |_, link, _| record.set(Some(*link))).detach();
        Content::with_source(&source, cx)
    });
    cx.run_until_parked();
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    let (apps, docs) = visual.update(|window, _| {
        let link = |label| {
            let (id, node) = window
                .accessibility_nodes_for_test()
                .find(|(_, node)| node.role() == Role::Link && node.label() == Some(label))
                .expect("accessible inline link");
            (id, node.bounds().expect("link bounds"))
        };
        (link("Apps"), link("Docs"))
    });
    assert!(apps.1.width() > 0. && docs.1.x0 > apps.1.x1);
    let action = |action, target_node| ActionRequest {
        action,
        target_node,
        target_tree: TreeId::ROOT,
        data: None,
    };
    visual.simulate_accessibility_action(action(Action::Focus, apps.0));
    visual.simulate_keystrokes("enter");
    assert_eq!(event.take(), Some(ViewLink::Apps));
    visual.simulate_click(
        gpui::point(
            gpui::px(((apps.1.x0 + apps.1.x1) / 2.) as f32),
            gpui::px(((apps.1.y0 + apps.1.y1) / 2.) as f32),
        ),
        Default::default(),
    );
    assert_eq!(event.take(), Some(ViewLink::Apps));
    visual.simulate_accessibility_action(action(Action::Click, docs.0));
    assert_eq!(cx.opened_url().as_deref(), Some(URL));
}

#[test]
fn bundled_notes_have_valid_sections_and_navigation() {
    let rows = parse(BUNDLED).expect("release notes");
    let mut apps = false;
    let mut volumes = false;
    let mut web = false;
    for row in &rows {
        if row.heading {
            assert!(row.text.ends_with(')') && row.text.contains(" (v"));
        }
        for (range, mark) in &row.marks {
            assert!(!row.text[range.clone()].is_empty());
            match mark {
                Mark::Link(Link::View(ViewLink::Apps)) => apps = true,
                Mark::Link(Link::View(ViewLink::Volumes)) => volumes = true,
                Mark::Link(Link::Web(_)) => web = true,
                _ => {}
            }
        }
    }
    assert!(apps && volumes && web);
}

#[test]
fn links_and_emphasis_preserve_utf8_ranges_and_reject_unknown_targets() {
    let source = "## Dec 7 (v1.0)\n- Try **Café**, `pb run`, [Zoë](playbit:view:apps)\n  or [Docs](https://example.org/rules_(guide)?q=1#rules). [Old](playbit:view:other).";
    let rows = parse(source).expect("supported markdown");
    let bullet = &rows[1];
    assert_eq!(bullet.text, "Try Café, pb run, Zoë or Docs. Old.");
    let spans: Vec<_> = bullet.marks.iter().map(|(r, m)| (&bullet.text[r.clone()], m)).collect();
    assert_eq!(
        spans.as_slice(),
        &[
            ("Café", &Mark::Strong),
            ("pb run", &Mark::Code),
            ("Zoë", &Mark::Link(Link::View(ViewLink::Apps))),
            ("Docs", &Mark::Link(Link::Web("https://example.org/rules_(guide)?q=1#rules".into()))),
        ]
    );
    for url in [
        "file:///Applications",
        "javascript:alert",
        "playbit:view:apps?x",
        "/relative",
        "https:/bad",
    ] {
        assert!(Link::parse(url).is_none(), "{url}");
    }
}

#[test]
fn published_notes_start_at_the_installed_release() {
    let bundled = "## Dec 6 (v0.1.7)\n- Original\n";
    let recent = "## Dec 10 (v0.1.8)\n- Newer\n\n## Dec 7 (v0.1.7)\n- Correction\n\n## Nov 27 (v0.1.6)\n- Older\n";
    let rows = parse(published_history(recent, bundled).expect("matching version"))
        .expect("release notes");
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].text, "Dec 7 (v0.1.7)");
    assert_eq!(rows[1].text, "Correction");
    assert!(published_history("## Nov 27 (v0.1.6)\n- Older", bundled).is_none());
}

#[test]
fn malformed_or_oversize_documents_leave_the_bundled_copy_available() {
    for bad in
        ["", "- bullet", "<html>Bad Gateway</html>", "## Empty", "## Empty\n## Another\n- Fine"]
    {
        assert!(parse(bad).is_none(), "{bad}");
    }
    assert!(parse(&format!("## Large\n- {}", "x".repeat(MAX_ROW_BYTES))).is_none());
}

#[gpui::test]
fn paging_and_corrections_retire_the_previous_links(cx: &mut gpui::TestAppContext) {
    use gpui::accesskit::{Action, ActionRequest, NodeId, Rect, TreeId};
    struct Host {
        reader: Entity<Content>,
        sidebar: FocusHandle,
    }
    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .flex()
                .child(div().w(ui(100.)).track_focus(&self.sidebar))
                .child(div().h_full().flex_1().child(self.reader.clone()))
        }
    }
    fn node(visual: &mut gpui::VisualTestContext, label: &str) -> (NodeId, Rect) {
        visual.update(|window, _| {
            window
                .accessibility_nodes_for_test()
                .find(|(_, n)| n.label() == Some(label) || n.value() == Some(label))
                .map(|(id, n)| (id, n.bounds().expect("node bounds")))
                .expect("reader node")
        })
    }
    fn action(visual: &mut gpui::VisualTestContext, action: Action, target_node: NodeId) {
        visual.simulate_accessibility_action(ActionRequest {
            action,
            target_node,
            target_tree: TreeId::ROOT,
            data: None,
        });
    }
    let source = format!(
        "## New (v2)\n- See [Read](https://example.org/new)\n{}## Old (v1)\n- See [Read](https://example.org/old)\n{}",
        "- New item\n".repeat(200),
        "- Older item\n".repeat(200)
    );
    let window = cx.add_window(|_, cx| Host {
        reader: cx.new(|cx| Content::with_source(&source, cx)),
        sidebar: cx.focus_handle().tab_stop(true),
    });
    cx.run_until_parked();
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    let first = node(&mut visual, "New (v2)").0;
    let (old_link, rect) = node(&mut visual, "Read");
    let position = gpui::point(
        gpui::px(((rect.x0 + rect.x1) / 2.) as f32),
        gpui::px(((rect.y0 + rect.y1) / 2.) as f32),
    );
    // Hold the pointer across a page change at the exact position of the next link.
    visual.simulate_mouse_down(position, gpui::MouseButton::Left, Default::default());
    action(&mut visual, Action::Focus, old_link);
    let older = node(&mut visual, "Older releases").0;
    action(&mut visual, Action::Click, older);
    visual.update(|window, _| {
        assert!(!window.accessibility_nodes_for_test().any(|(id, _)| id == first || id == old_link))
    });
    visual.simulate_mouse_up(position, gpui::MouseButton::Left, Default::default());
    action(&mut visual, Action::Click, old_link);
    visual.simulate_keystrokes("enter");
    assert!(cx.opened_url().is_none());

    window
        .update(&mut visual, |host, window, cx| {
            assert!(host.reader.read(cx).focus.is_focused(window));
            window.focus_next();
        })
        .expect("advance from the reader to its first link");
    visual.simulate_keystrokes("enter");
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.org/old"));

    let newer = node(&mut visual, "Newer releases").0;
    action(&mut visual, Action::Click, newer);
    assert_ne!(node(&mut visual, "New (v2)").0, first);
    let previous = node(&mut visual, "Read").0;
    window
        .update(&mut visual, |host, window, cx| {
            host.sidebar.focus(window);
            let corrected = "## New (v2)\n- See [Read](https://example.org/corrected)";
            let document =
                Document::parse(corrected, blake3::hash(corrected.as_bytes())).expect("correction");
            host.reader.update(cx, |reader, cx| reader.replace_document(document, cx));
        })
        .expect("apply corrected notes");
    visual.run_until_parked();
    window
        .update(&mut visual, |host, window, _| assert!(host.sidebar.is_focused(window)))
        .expect("sidebar retains focus");
    action(&mut visual, Action::Click, previous);
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.org/old"));
    let corrected = node(&mut visual, "Read").0;
    assert_ne!(corrected, previous);
    action(&mut visual, Action::Click, corrected);
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.org/corrected"));
}

#[test]
fn bundled_history_can_exceed_the_network_limit_and_span_multiple_pages_per_release() {
    let plain = "Restore a volume from Trash, then review who has access to its files. ".repeat(56);
    let details = "You can now browse the history of a shared document. ".repeat(28);
    let label = "Read about this document and its changes. ".repeat(24);
    let url = format!("https://example.org/documents/{}", "revision/".repeat(100));
    let entries = format!("- {plain}\n- {details}[{label}]({url}).\n");
    let source = format!(
        "## Long release (v1)\n{}",
        entries.repeat(MAX_DOWNLOAD_BYTES as usize / entries.len() + 1)
    );
    assert!(source.len() as u64 > MAX_DOWNLOAD_BYTES);
    let rows = parse(&source).expect("entire packaged release");
    let pages = pages::paginate(&rows);
    assert!(pages.len() > 1);
    assert_eq!(
        pages.iter().flat_map(|page| page.rows.clone()).collect::<Vec<_>>(),
        (0..rows.len()).collect::<Vec<_>>()
    );
    assert!(pages.iter().all(|page| page.heading == 0));
    for page in &pages {
        // Sum the actual strings published as heading, paragraph values and link metadata.
        let mut bytes = "Long release (v1)".len();
        for row in &rows[page.rows.clone()] {
            if !row.heading {
                bytes += row.text.len();
                if !row.marks.is_empty() {
                    bytes += label.len() + url.len();
                }
            }
        }
        assert!(bytes <= pages::PAGE_TEXT_BYTES, "page contains {bytes} accessibility bytes");
    }
}
