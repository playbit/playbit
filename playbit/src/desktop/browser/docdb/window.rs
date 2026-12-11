//! Native window and controls for the read-only document viewer.
use super::*;
use crate::ui::desktop::zoom;

pub(super) fn semantic_node(
    id: gpui::accesskit::NodeId,
    mut node: gpui::accesskit::Node,
) -> impl IntoElement {
    gpui::canvas(
        move |bounds, window, _| {
            let clip = window.content_mask().bounds;
            let clip = gpui::accesskit::Rect::new(
                clip.left().to_f64(),
                clip.top().to_f64(),
                clip.right().to_f64(),
                clip.bottom().to_f64(),
            );
            node.set_clips_children();
            node.set_bounds(clip.intersect(gpui::accesskit::Rect::new(
                bounds.left().to_f64(),
                bounds.top().to_f64(),
                bounds.right().to_f64(),
                bounds.bottom().to_f64(),
            )));
            window.insert_accessibility_node(id, node, false, None);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

struct DividerDrag(gpui::EntityId);

impl Viewer {
    // The tree starts at 30% of the viewport. A manual width is in UI units so
    // zoom and window resizing keep both panes usable.
    fn bounded_tree_width(width: f32, available: f32) -> f32 {
        width.clamp(145., (available - 230.).max(145.))
    }

    fn resize_tree(&mut self, x: gpui::Pixels, window: &Window, cx: &mut Context<Self>) {
        let scale = zoom::factor(cx);
        let available = f32::from(window.viewport_size().width) / scale;
        let width = Self::bounded_tree_width(f32::from(x) / scale, available);
        if self.tree_width != Some(width) {
            self.tree_width = Some(width);
            cx.notify();
        }
    }

    fn divider(&self, width: f32, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let owner = cx.weak_entity();
        div()
            .id("docdb-pane-divider")
            .absolute()
            .top_0()
            .bottom_0()
            .left(ui(width - 4.))
            .w(ui(8.))
            .occlude()
            .cursor(gpui::CursorStyle::ResizeLeftRight)
            .on_mouse_down(gpui::MouseButton::Left, |_, window, _| window.prevent_default())
            .on_drag(DividerDrag(cx.entity_id()), move |_, _, window, cx| {
                let _ = owner.update(cx, |viewer, cx| {
                    viewer.resize_tree(window.mouse_position().x, window, cx)
                });
                cx.new(|_| gpui::Empty)
            })
            .on_drag_move::<DividerDrag>(cx.listener(
                |viewer, event: &gpui::DragMoveEvent<DividerDrag>, window, cx| {
                    if event.drag(cx).0 == cx.entity_id()
                        && event.event.pressed_button == Some(gpui::MouseButton::Left)
                    {
                        viewer.resize_tree(event.event.position.x, window, cx);
                    }
                },
            ))
    }

    pub(super) fn open(owner: Entity<Browser>, target: Target, cx: &mut App) {
        if let Some(handle) = owner.read(cx).docdb_window
            && handle
                .update(cx, |viewer, window, cx| {
                    if viewer.target == target && viewer.is_current(cx) {
                        window.activate_window();
                        true
                    } else {
                        window.remove_window();
                        false
                    }
                })
                .unwrap_or(false)
        {
            return;
        }
        let browser = owner.read(cx);
        let Some(details) = &browser.details else { return };
        let title = format!("{} — DocDB Viewer", details.entry.info.name);
        let minimum = minimum_size(cx);
        let bounds = Bounds::centered(
            None,
            size(px(900.).max(minimum.width), px(620.).max(minimum.height)),
            cx,
        );
        let result = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(minimum),
                frame_autosave_name: Some("DocDB Viewer".into()),
                titlebar: Some(crate::desktop::docdb_titlebar::options(title.into())),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| {
                    cx.on_release(|viewer: &mut Self, cx| {
                        if let Some(active) = &viewer.active {
                            active.cancel();
                        }
                        viewer.discard_document(cx);
                    })
                    .detach();
                    let released = cx.observe_release_in(&owner, window, |_, _, window, _| {
                        window.remove_window()
                    });
                    let changed = cx.observe_in(&owner, window, |viewer, _, window, cx| {
                        if !viewer.is_current(cx) {
                            window.remove_window();
                        }
                    });
                    let focus = cx.focus_handle();
                    window.focus(&focus);
                    Self {
                        focus,
                        _browser_observers: gpui::Subscription::join(released, changed),
                        rendered_controls: Default::default(),
                        browser: owner.downgrade(),
                        target,
                        active: None,
                        document: None,
                        schema_name: String::new(),
                        importing: false,
                        picking_schema_file: false,
                        associated_schema: None,
                        schema_page: None,
                        error: None,
                        location: Location::default(),
                        back: Vec::new(),
                        forward: Vec::new(),
                        navigation_revision: 0,
                        report: report::Report::new(cx),
                        tree: tree::Tree::new(cx),
                        tree_width: None,
                        scroll: cx.new(|_| crate::ui::desktop::scrollbar::Scrollbars::new(false)),
                        controls: BTreeMap::new(),
                        value_editors: BTreeMap::new(),
                        exporting: false,
                        copying: false,
                        text_ids: BTreeMap::new(),
                    }
                })
            },
        );
        match result {
            Ok(handle) => {
                owner.update(cx, |browser, _| browser.docdb_window = Some(handle));
                let _ = handle
                    .update(cx, |viewer, _, cx| viewer.choose_docdb_schema(SchemaRequest::App, cx));
            }
            Err(error) => owner.update(cx, |_, cx| {
                cx.emit(Notice(format!("Could not open the DocDB viewer. {error}")))
            }),
        }
    }

    pub(super) fn text(
        &mut self,
        key: &str,
        value: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        host_text::element(value.into(), self.text_id(key, cx), false, key == "docdb-status")
    }

    pub(super) fn text_id(&mut self, key: &str, cx: &mut Context<Self>) -> gpui::accesskit::NodeId {
        let key = format!("ax-{key}");
        self.rendered_controls.insert(key.clone());
        let id = self.text_ids.entry(key).or_insert_with(|| cx.new(|_| ()));
        text_editor::accessibility_text_ids(id.entity_id()).0
    }

    pub(super) fn button(
        &mut self,
        key: &str,
        label: &str,
        disabled: bool,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        self.control(key, label, controls::Kind::Button(ButtonStyle::Default), disabled, action, cx)
    }

    pub(super) fn control(
        &mut self,
        key: &str,
        label: &str,
        kind: controls::Kind,
        disabled: bool,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        self.rendered_controls.insert(key.into());
        let theme = theme();
        let properties = controls::Properties { kind, label, disabled, theme: &theme };
        let weak = cx.weak_entity();
        let activate: controls::Activate = Rc::new(move |_, cx| {
            let _ = weak.update(cx, |viewer, cx| {
                if viewer.is_current(cx) {
                    action(viewer, cx);
                    cx.notify();
                }
            });
        });
        let control = self.controls.entry(key.into()).or_insert_with(|| {
            cx.new(|cx| controls::Control::new(0, properties, activate.clone(), cx))
        });
        control.update(cx, |control, cx| {
            control.set(properties, cx);
            control.set_activation(activate);
        });
        control.clone()
    }
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        zoom::apply(window, cx);
        if !self.is_current(cx) {
            return div();
        }
        #[cfg(target_os = "macos")]
        window.set_min_size(minimum_size(cx));
        self.rendered_controls.clear();
        let document = self.document.clone();
        let toolbar = self.toolbar(document.as_deref(), window, cx);
        let available = f32::from(window.viewport_size().width) / zoom::factor(cx);
        let width = Self::bounded_tree_width(
            self.tree_width.unwrap_or((available * 0.3).min(310.)),
            available,
        );
        let sidebar = self.sidebar(document.as_deref(), cx).w(ui(width));
        let mut content = div()
            .id("docdb-content")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.scroll.read(cx).handle())
            .px(ui(20.))
            .py(ui(16.));
        let status = if let Some(error) = &self.error {
            Some(error.as_str())
        } else if self.importing {
            Some("Importing DocDB history…")
        } else if let Some(doc) = document.as_ref().filter(|doc| doc.cached) {
            Some(if doc.entries == 0 {
                "No log entries are cached on this Mac. Reconnect, then close and reopen this window to check the log."
            } else {
                "Showing cached log entries. Reconnect, then close and reopen this window to check for more."
            })
        } else if self.schema_page.is_some() {
            None
        } else if document.is_none() {
            Some(if self.active.is_some() {
                "Opening schema…"
            } else {
                "Choose a schema to browse this append log."
            })
        } else {
            None
        };
        if let Some(status) = status {
            content = content.child(self.text("docdb-status", status.to_owned(), cx).mb(ui(12.)));
        }
        if let Some(page) = &self.schema_page {
            let (start, bundled) = (page.start, page.bundled.clone());
            let count = bundled.paths.len();
            let end = (start + ROWS).min(count);
            let mut choices = div().flex().flex_col().items_start().gap(ui(8.)).child(
                self.text("docdb-bundled-schemas", "Choose a bundled schema", cx)
                    .font_weight(gpui::FontWeight::SEMIBOLD),
            );
            for index in start..end {
                choices = choices.child(self.button(
                    &format!("docdb-bundled-schema-{index}"),
                    &bundled.paths[index],
                    self.active.is_some(),
                    move |viewer, cx| viewer.choose_docdb_schema(SchemaRequest::Bundled(index), cx),
                    cx,
                ));
            }
            content = content.child(choices.child(self.docdb_pager(
                format!("{}–{end} of {count}", start + 1),
                start > 0,
                end < count,
                move |viewer, _| {
                    if let Some(page) = &mut viewer.schema_page {
                        page.start = start.saturating_sub(ROWS);
                    }
                },
                move |viewer, _| {
                    if let Some(page) = &mut viewer.schema_page {
                        page.start = end;
                    }
                },
                cx,
            )));
            if document.is_some() {
                content = content.child(div().mt(ui(12.)).child(self.button(
                    "docdb-cancel-schema",
                    "Cancel",
                    self.active.is_some(),
                    |viewer, cx| {
                        viewer.schema_page = None;
                        viewer.docdb_scroll_to_top(cx);
                    },
                    cx,
                )));
            }
        } else if let Some(document) = document {
            let heading = self.location.view.label(&document);
            let accessible = heading.text.clone();
            content = content
                .child(
                    host_text::element_with_value(
                        self.selectable(
                            "docdb-heading-selection",
                            &accessible,
                            DisplayText::Heading(heading.id_start),
                            cx,
                        ),
                        accessible,
                        self.text_id("docdb-heading", cx),
                        true,
                        false,
                    )
                    .text_size(ui(19.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .mb(ui(12.)),
                )
                .child(self.docdb_content(&document, self.location.view, window, cx));
        }
        self.text_ids.retain(|key, _| self.rendered_controls.contains(key));
        self.value_editors.retain(|key, _| self.rendered_controls.contains(key));
        self.controls.retain(|key, control| {
            if self.rendered_controls.contains(key) {
                return true;
            }
            if control.read(cx).focused(window) {
                window.focus(&self.focus);
            }
            control.update(cx, |control, _| control.retire());
            false
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(|event, window, cx| {
                let modifiers = event.keystroke.modifiers;
                if event.keystroke.key == "tab"
                    && !modifiers.control
                    && !modifiers.alt
                    && !modifiers.platform
                    && !modifiers.function
                {
                    if modifiers.shift {
                        window.focus_prev();
                    } else {
                        window.focus_next();
                    }
                    cx.stop_propagation();
                }
            })
            .font_family(UI_FONT_FAMILY)
            .text_size(ui(13.))
            .text_color(rgba(theme().color(Role::Text).0))
            .bg(rgba(theme().color(Role::ControlBackground).0))
            .child(toolbar)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(sidebar)
                    .child(scrolling::viewport(content, &self.scroll))
                    .child(self.divider(width, cx)),
            )
    }
}

fn minimum_size(cx: &App) -> gpui::Size<gpui::Pixels> {
    let scale = zoom::factor(cx).max(1.);
    size(px(480. * scale), px(320. * scale))
}
