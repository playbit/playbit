//! Paths, breadcrumbs, and navigation history for the document viewer.
use super::*;
use crate::{runtime::MenuEntry, ui::desktop::zoom};

impl View {
    pub(super) fn parent(self) -> Option<Self> {
        match self {
            Self::Types => None,
            Self::Records(_) | Self::Fields(_, None) => Some(Self::Types),
            Self::Fields(index, Some(_)) => Some(Self::Records(index)),
            Self::Value(index, row, _) => Some(Self::Fields(index, row)),
        }
    }

    pub(super) fn path(self) -> Vec<Self> {
        let mut path: Vec<_> = std::iter::successors(Some(self), |node| node.parent()).collect();
        path.reverse();
        path
    }

    pub(super) fn child_count(self, doc: &Document) -> usize {
        match self {
            Self::Types => doc.schema.len(),
            Self::Records(i) => doc.record_count(i),
            Self::Fields(i, _) => doc.schema[i].fields.len(),
            Self::Value(..) => 0,
        }
    }

    pub(super) fn child(self, row: usize, doc: &Document) -> Self {
        match self {
            Self::Types if doc.schema[row].mode == crate::docdb_schema::Mode::Root => {
                Self::Fields(row, None)
            }
            Self::Types => Self::Records(row),
            Self::Records(i) => Self::Fields(i, Some(row)),
            Self::Fields(i, id) => Self::Value(i, id, row),
            Self::Value(..) => unreachable!("field values have no structural children"),
        }
    }

    pub(super) fn record(self, doc: &Document) -> Option<(String, String)> {
        let Self::Fields(index, Some(row)) = self else { return None };
        let id = doc.record_id(index, row).expect("row in immutable document");
        Some((crate::identifier::encode(&id), doc.record_preview(index, id)))
    }

    pub(super) fn is_record(self) -> bool {
        matches!(self, Self::Fields(_, Some(_)))
    }

    pub(super) fn label(self, doc: &Document) -> controls::IdLabel {
        let mut id_start = None;
        let text = match self {
            Self::Types => "Types".into(),
            Self::Records(i) | Self::Fields(i, None) => doc.schema[i].name.clone(),
            Self::Fields(_, Some(_)) => {
                let (id, mut preview) = self.record(doc).expect("record view");
                if !preview.is_empty() {
                    preview.push_str(" · ");
                }
                id_start = Some(preview.len());
                preview.push_str(&id);
                preview
            }
            Self::Value(i, _, field) => doc.schema[i].fields[field].key.clone(),
        };
        controls::IdLabel { text: text.into(), id_start }
    }
}

impl Location {
    fn menu_label(&self, doc: &Document) -> String {
        let mut path = self
            .view
            .path()
            .into_iter()
            .map(|part| {
                if let View::Fields(_, Some(row)) = part {
                    let (_, name) = part.record(doc).expect("record view");
                    if name.is_empty() {
                        format!("Record {}", row + 1)
                    } else {
                        format!("{} · {name}", row + 1)
                    }
                } else {
                    part.label(doc).text.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" › ");
        if matches!(self.view, View::Records(_)) && self.list_start > 0 {
            path.push_str(&format!(" (from record {})", self.list_start + 1));
        } else {
            let page = (self.list_start / ROWS).max(self.value_pages.len());
            if page > 0 {
                path.push_str(&format!(" (page {})", page + 1));
            }
        }
        path
    }
}

impl Viewer {
    fn bind_history(&self, button: &Entity<controls::Control>, back: bool, cx: &mut Context<Self>) {
        let weak = cx.weak_entity();
        let target = button.downgrade();
        button.update(cx, |b, _| {
            b.set_context_menu(Rc::new(move |event, window, cx| {
                let Some(owner) = weak.upgrade() else { return };
                let viewer = owner.read(cx);
                let Some(doc) = &viewer.document else { return };
                if !viewer.is_current(cx) {
                    return;
                }
                let stack = if back { &viewer.back } else { &viewer.forward };
                let items = stack
                    .iter()
                    .rev()
                    .enumerate()
                    .map(|(index, loc)| crate::runtime::MenuEntry::Action {
                        id: index as u32 + 1,
                        label: loc.menu_label(doc),
                        icon: None,
                        checked: None,
                        disabled: false,
                        destructive: false,
                    })
                    .collect::<Vec<_>>();
                if items.is_empty() {
                    return;
                }
                let revision = viewer.navigation_revision;
                let weak = owner.downgrade();
                let activate = Rc::new(move |steps, cx: &mut App| {
                    let _ = weak.update(cx, |viewer, cx| {
                        if viewer.is_current(cx)
                            && viewer.document.is_some()
                            && viewer.navigation_revision == revision
                        {
                            viewer.jump_history(back, steps as usize, cx);
                            cx.notify();
                        }
                    });
                });
                let request = crate::ui::desktop::popup::Request::context(
                    window,
                    event.position,
                    items,
                    activate,
                    cx,
                )
                .target(target.clone());
                cx.defer(move |cx| crate::ui::desktop::popup::open(request, cx));
            }))
        });
    }

    fn breadcrumbs(&mut self, doc: &Document, cx: &mut Context<Self>) -> impl IntoElement {
        let crumbs = self
            .location
            .view
            .path()
            .into_iter()
            .enumerate()
            .map(|(depth, node)| {
                let label = node.label(doc);
                let button = self.button(
                    &format!("docdb-crumb-{depth}"),
                    &label.text,
                    false,
                    move |viewer, cx| viewer.open_docdb_view(node, cx),
                    cx,
                );
                button.update(cx, |b, cx| b.set_label_id_start(label.id_start, cx));
                (node, label.text, button)
            })
            .collect::<Vec<_>>();
        let overflow = self.control(
            "docdb-crumb-overflow",
            "More breadcrumbs",
            controls::Kind::Popup,
            false,
            |_, _| {},
            cx,
        );
        overflow.update(cx, |control, cx| {
            control.set_navigation_accessory_icon("breadcrumb-overflow", cx);
            control.set_popup_below();
        });
        let owner = cx.weak_entity();
        let revision = self.navigation_revision;
        let current = self.location.view;

        // Resolve the allocated width in this frame. A DocDB path has at most four
        // segments, so measurement and prepaint are bounded even while resizing.
        gpui::canvas(
            move |bounds, window, cx| {
                let gap = zoom::pixels(window, 4.);
                let available = size(gpui::AvailableSpace::MaxContent, bounds.size.height.into());
                let measure_crumb = |depth,
                                     button: &Entity<controls::Control>,
                                     window: &mut Window,
                                     cx: &mut App| {
                    let mut element = div()
                        .flex()
                        .items_center()
                        .gap(ui(4.))
                        .when(depth > 0, |part| part.child("›"))
                        .child(button.clone())
                        .into_any_element();
                    let measured = element.layout_as_root(available, window, cx);
                    (element, measured)
                };
                let mut elements = crumbs
                    .iter()
                    .enumerate()
                    .map(|(depth, (_, _, button))| measure_crumb(depth, button, window, cx))
                    .collect::<Vec<_>>();
                let full_width =
                    elements.iter().fold(-gap, |width, (_, measured)| width + measured.width + gap);
                let mut menu = None;
                let hidden = if full_width <= bounds.size.width {
                    overflow.update(cx, |control, _| control.unmount(window));
                    if overflow.read(cx).focused(window) {
                        let depth = crumbs.len() - 1;
                        let button = &crumbs[depth].2;
                        button.update(cx, |control, cx| {
                            control.focus(window);
                            control.show_keyboard_focus_if_focused(window, cx);
                        });
                        // Paint the focus ring in the same frame as the transfer.
                        elements[depth] = measure_crumb(depth, button, window, cx);
                    }
                    0
                } else {
                    let mut element = overflow.clone().into_any_element();
                    let mut measured = element.layout_as_root(available, window, cx);
                    let mut remaining = bounds.size.width - measured.width;
                    let visible = elements
                        .iter()
                        .rev()
                        .take(elements.len() - 1)
                        .take_while(|(_, size)| {
                            remaining -= gap + size.width;
                            remaining >= px(0.)
                        })
                        .count();
                    let hidden = elements.len() - visible;
                    let collapsed = &crumbs[..hidden];
                    let items = collapsed
                        .iter()
                        .enumerate()
                        .map(|(index, (node, label, _))| MenuEntry::Action {
                            id: index as u32,
                            label: label.to_string(),
                            icon: None,
                            checked: None,
                            disabled: *node == current,
                            destructive: false,
                        })
                        .collect::<Vec<_>>();
                    let targets = collapsed.iter().map(|(node, _, _)| *node).collect::<Vec<_>>();
                    overflow.update(cx, |control, cx| {
                        control.set_popup_items(&items, cx);
                        control.set_activation(Rc::new(move |action, cx| {
                            let Some(&node) = targets.get(action as usize) else { return };
                            let _ = owner.update(cx, |viewer, cx| {
                                if viewer.is_current(cx) && viewer.navigation_revision == revision {
                                    viewer.open_docdb_view(node, cx);
                                    cx.notify();
                                }
                            });
                        }));
                    });
                    if collapsed.iter().any(|(_, _, button)| button.read(cx).focused(window)) {
                        overflow.update(cx, |control, cx| {
                            control.focus(window);
                            control.show_keyboard_focus_if_focused(window, cx);
                        });
                        element = overflow.clone().into_any_element();
                        measured = element.layout_as_root(available, window, cx);
                    }
                    for (_, _, button) in collapsed {
                        button.update(cx, |control, _| control.unmount(window));
                    }
                    menu = Some((element, measured));
                    hidden
                };
                let mut x = bounds.left();
                menu.into_iter()
                    .chain(elements.into_iter().skip(hidden))
                    .map(|(mut element, measured)| {
                        let y = bounds.top() + (bounds.size.height - measured.height) / 2.;
                        element.prepaint_at(gpui::point(x, y), window, cx);
                        x += measured.width + gap;
                        element
                    })
                    .collect::<Vec<_>>()
            },
            |_, elements, window, cx| {
                for mut element in elements {
                    element.paint(window, cx);
                }
            },
        )
        .w_full()
        .h(ui(24.))
    }

    pub(super) fn toolbar(
        &mut self,
        doc: Option<&Document>,
        _window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let path = div()
            .id("docdb-breadcrumbs")
            .flex_1()
            .min_w_0()
            .children(doc.map(|doc| self.breadcrumbs(doc, cx)));
        let back = self.button(
            "docdb-back",
            "Back",
            doc.is_none() || self.back.is_empty(),
            Self::back_docdb,
            cx,
        );
        back.update(cx, |button, cx| button.set_navigation_accessory_icon("history-back", cx));
        let forward = self.button(
            "docdb-forward",
            "Forward",
            doc.is_none() || self.forward.is_empty(),
            Self::forward_docdb,
            cx,
        );
        forward
            .update(cx, |button, cx| button.set_navigation_accessory_icon("history-forward", cx));
        self.bind_history(&back, true, cx);
        self.bind_history(&forward, false, cx);
        let toolbar = div()
            .flex()
            .items_center()
            .flex_none()
            .gap(ui(6.))
            .px(ui(12.))
            .py(ui(9.))
            .border_b_1()
            .border_color(crate::desktop::theme::column_divider_color());
        #[cfg(target_os = "macos")]
        let toolbar = crate::desktop::docdb_titlebar::integrate(toolbar, _window, 0.4);
        toolbar.child(
            div()
                .flex()
                .items_center()
                .flex_1()
                // Leave room for the breadcrumb menu at the minimum window width.
                .min_w(ui(260.))
                .gap(ui(6.))
                .child(back)
                .child(forward)
                .child(
                    div()
                        .mx(ui(4.))
                        .h(ui(20.))
                        .w(px(1.))
                        .flex_none()
                        .bg(crate::desktop::theme::column_divider_color()),
                )
                .child(path)
                .child(self.button(
                    "docdb-export",
                    if self.exporting { "Exporting…" } else { "Export as JSON…" },
                    doc.is_none() || self.exporting,
                    Self::export_json,
                    cx,
                )),
        )
    }
}
