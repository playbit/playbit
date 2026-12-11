//! Virtualized outline of the document. Each expanded node owns its sibling page.
use super::*;
use crate::desktop::docdb_icons::Icon;
use crate::desktop::theme::{color as theme_color, color_or as theme_color_or};
use crate::ui::desktop::scrollbar::Scrollbars;
use gpui::{
    ScrollStrategy, UniformListScrollHandle,
    accesskit::{Node, NodeId},
};
use playbit_api::ui::ThemeColor;
use std::cell::RefCell;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Row {
    Node(View),
    Page { parent: View, page: usize },
}

impl View {
    fn tree_ordinal(self, doc: &Document) -> usize {
        match self {
            Self::Types => 0,
            Self::Records(i) | Self::Fields(i, None) => i,
            Self::Fields(_, Some(row)) => row,
            Self::Value(i, _, f) => doc.tree_fields(i).binary_search(&f).expect("navigable field"),
        }
    }

    fn tree_child_count(self, doc: &Document) -> usize {
        match self {
            Self::Fields(i, _) => doc.tree_fields(i).len(),
            _ => self.child_count(doc),
        }
    }

    fn tree_child(self, row: usize, doc: &Document) -> Self {
        match self {
            Self::Fields(i, record) => Self::Value(i, record, doc.tree_fields(i)[row]),
            _ => self.child(row, doc),
        }
    }
}

impl Row {
    fn icon(self, doc: &Document) -> Option<(Icon, &'static str)> {
        let Self::Node(view) = self else { return None };
        Some(match view {
            View::Types => (Icon::Asset("entry-directory"), "Document types"),
            View::Records(i) | View::Fields(i, None) => Icon::for_mode(doc.schema[i].mode),
            View::Fields(_, Some(_)) => (Icon::Asset("entry-file"), "Record"),
            View::Value(i, _, f) => Icon::for_field(doc.schema[i].fields[f].kind),
        })
    }
}

pub(super) struct Tree {
    open: BTreeMap<View, usize>,
    rows: Vec<Row>,
    // Stable row and disclosure identities for the viewport shared with AppKit.
    identities: Rc<RefCell<BTreeMap<Row, Entity<()>>>>,
    cursor: Row,
    reveal_cursor: bool,
    pub(super) focus: gpui::FocusHandle,
    list: UniformListScrollHandle,
    bars: Entity<Scrollbars>,
}

impl Tree {
    pub(super) fn new(cx: &mut Context<Viewer>) -> Self {
        let bars = cx.new(|_| Scrollbars::new(false));
        let list = UniformListScrollHandle::new();
        list.0.borrow_mut().base_handle = bars.read(cx).handle();
        Self {
            open: BTreeMap::new(),
            rows: vec![],
            identities: Default::default(),
            cursor: Row::Node(View::Types),
            reveal_cursor: false,
            focus: cx.focus_handle().tab_stop(true),
            list,
            bars,
        }
    }

    #[cfg(test)]
    pub(super) fn has_previous_page(&self, parent: View) -> bool {
        self.open.get(&parent).is_some_and(|page| *page > 0)
    }

    pub(super) fn reset(&mut self, doc: &Document) {
        self.open.clear();
        self.identities.borrow_mut().clear();
        self.reveal(View::Types, doc);
    }

    pub(super) fn reveal(&mut self, view: View, doc: &Document) {
        for pair in view.path().windows(2) {
            self.open.insert(pair[0], pair[1].tree_ordinal(doc) / ROWS);
        }
        if !matches!(view, View::Value(..)) {
            self.open.entry(view).or_default();
        }
        self.cursor = Row::Node(view);
        self.reveal_cursor = true;
    }

    fn append(&mut self, node: View, doc: &Document) {
        self.rows.push(Row::Node(node));
        let Some(&page) = self.open.get(&node) else { return };
        let count = node.tree_child_count(doc);
        let start = page * ROWS;
        let end = (start + ROWS).min(count);
        if page > 0 {
            self.rows.push(Row::Page { parent: node, page: page - 1 });
        }
        for index in start..end {
            self.append(node.tree_child(index, doc), doc);
        }
        if end < count {
            self.rows.push(Row::Page { parent: node, page: page + 1 });
        }
    }
}

impl Viewer {
    pub(super) fn sidebar(&mut self, doc: Option<&Document>, cx: &mut Context<Self>) -> gpui::Div {
        self.tree.rows.clear();
        if let Some(doc) = doc {
            self.tree.append(View::Types, doc);
        }
        if std::mem::take(&mut self.tree.reveal_cursor)
            && let Some(index) = self.tree.rows.iter().position(|r| *r == self.tree.cursor)
        {
            self.tree.list.scroll_to_item(index, ScrollStrategy::Center);
        }
        let owner = cx.weak_entity();
        let identities = self.tree.identities.clone();
        let children = Rc::new(RefCell::new(Vec::new()));
        let visible_children = children.clone();
        let list =
            gpui::uniform_list("docdb-tree", self.tree.rows.len(), move |range, window, cx| {
                let Some(viewer) = owner.upgrade() else { return vec![] };
                let mut ids = identities.borrow_mut();
                // The list measures row zero before requesting the actual viewport.
                if range != (0..1) {
                    let visible = &viewer.read(cx).tree.rows[range.clone()];
                    ids.retain(|row, _| visible.contains(row));
                }
                let mut children = visible_children.borrow_mut();
                children.clear();
                range
                    .map(|index| {
                        let row = viewer.read(cx).tree.rows[index];
                        let identity = ids.entry(row).or_insert_with(|| cx.new(|_| ())).entity_id();
                        let (item, disclosure) = text_editor::accessibility_text_ids(identity);
                        children.push(item);
                        let viewer = viewer.read(cx);
                        viewer.tree_row(
                            viewer.document.as_ref().expect("loaded outline"),
                            index,
                            owner.clone(),
                            window,
                            item,
                            disclosure,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .track_scroll(self.tree.list.clone())
            .size_full();
        let outline_id = self.text_id("docdb-outline", cx);
        let pane = div()
            .id("document-outline")
            .track_focus(&self.tree.focus)
            .on_key_down(cx.listener(Self::tree_key))
            .size_full()
            .relative()
            .child(list)
            .child(
                gpui::canvas(
                    move |bounds, window, _| {
                        let mut outline = Node::new(gpui::accesskit::Role::Tree);
                        outline.set_label("Document structure");
                        outline.set_clips_children();
                        outline.set_children(std::mem::take(&mut *children.borrow_mut()));
                        outline.set_bounds(gpui::accesskit::Rect::new(
                            bounds.left().to_f64(),
                            bounds.top().to_f64(),
                            bounds.right().to_f64(),
                            bounds.bottom().to_f64(),
                        ));
                        window.insert_accessibility_node(outline_id, outline, false, None);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            );
        let color = crate::desktop::theme::column_divider_color();
        div()
            .flex()
            .flex_col()
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(color)
            .bg(rgba(theme().color(Role::PanelBackground).0))
            .child(
                self.text("docdb-tree-heading", "Document structure", cx)
                    .px(ui(12.))
                    .pt(ui(12.))
                    .pb(ui(4.))
                    .text_size(ui(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD),
            )
            .child(scrolling::viewport(pane, &self.tree.bars))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(ui(6.))
                    .p(ui(10.))
                    .border_t_1()
                    .border_color(color)
                    .when(doc.is_some(), |footer| {
                        footer.child(
                            self.text("docdb-schema-name", self.schema_name.clone(), cx)
                                .w_full()
                                .truncate()
                                .text_size(ui(11.)),
                        )
                    })
                    .when(
                        self.schema_page.is_none()
                            && self
                                .browser
                                .upgrade()
                                .is_some_and(|browser| browser.read(cx).docdb_schema.is_some()),
                        |footer| {
                            footer.child(self.button(
                                "docdb-choose-app-schema",
                                "Use App Schema",
                                self.active.is_some(),
                                |viewer, cx| viewer.choose_docdb_schema(SchemaRequest::App, cx),
                                cx,
                            ))
                        },
                    )
                    .child(self.button(
                        "docdb-choose-schema",
                        "Choose Schema File…",
                        self.active.is_some(),
                        |viewer, cx| viewer.choose_docdb_schema(SchemaRequest::File, cx),
                        cx,
                    )),
            )
    }

    fn tree_action(&mut self, row: Row, toggle: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_current(cx) || self.document.is_none() {
            return;
        }
        self.tree.focus.focus(window);
        match row {
            Row::Page { parent, page } => {
                self.tree.open.insert(parent, page);
                let doc = self.document.as_ref().expect("loaded document");
                self.tree.cursor = Row::Node(parent.tree_child(page * ROWS, doc));
            }
            Row::Node(node) if toggle => {
                if self.tree.open.remove(&node).is_none() {
                    self.tree.open.insert(node, 0);
                }
                self.tree.cursor = row;
            }
            Row::Node(node) => {
                self.select_docdb_view(node, cx);
                self.tree.cursor = row;
            }
        }
        self.tree.reveal_cursor = true;
        cx.notify();
    }

    fn tree_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.document.as_ref() else { return };
        if event.keystroke.modifiers.modified() || !self.is_current(cx) {
            return;
        }
        let rows = &self.tree.rows;
        let Some(index) = rows.iter().position(|r| *r == self.tree.cursor) else { return };
        let row = rows[index];
        let key = event.keystroke.key.as_str();
        let mut toggle = false;
        let target = match (key, row) {
            ("up", _) => rows[index.saturating_sub(1)],
            ("down", _) => rows[(index + 1).min(rows.len() - 1)],
            ("home", _) => rows[0],
            ("end", _) => rows[rows.len() - 1],
            ("left", Row::Node(v))
                if self.tree.open.contains_key(&v) && v.tree_child_count(doc) > 0 =>
            {
                toggle = true;
                row
            }
            ("left", Row::Node(v)) => Row::Node(v.parent().unwrap_or(v)),
            ("left", Row::Page { parent, .. }) => Row::Node(parent),
            ("right", Row::Node(v)) if v.tree_child_count(doc) > 0 => {
                if let Some(page) = self.tree.open.get(&v) {
                    Row::Node(v.tree_child(page * ROWS, doc))
                } else {
                    toggle = true;
                    row
                }
            }
            ("enter" | "space", _) | ("right", Row::Page { .. }) => row,
            _ => return,
        };
        window.prevent_default();
        cx.stop_propagation();
        if matches!(key, "up" | "down" | "home" | "end") && matches!(target, Row::Page { .. }) {
            self.tree.cursor = target;
            self.tree.reveal_cursor = true;
            cx.notify();
        } else {
            self.tree_action(target, toggle, window, cx);
        }
    }

    fn tree_row(
        &self,
        doc: &Document,
        index: usize,
        owner: gpui::WeakEntity<Self>,
        window: &Window,
        item_id: NodeId,
        disclosure_id: NodeId,
    ) -> gpui::Div {
        let row = self.tree.rows[index];
        let (label, id, depth, expandable) = match row {
            Row::Node(v) => {
                let (name, id) = match v.record(doc) {
                    Some((id, name)) if name.is_empty() => (id, None),
                    Some((id, name)) => (name, Some(id)),
                    None => (v.label(doc).text.to_string(), None),
                };
                (name, id, v.path().len() - 1, v.tree_child_count(doc) > 0)
            }
            Row::Page { parent, page } => {
                let direction = if page < self.tree.open[&parent] { "Previous" } else { "Next" };
                let kind = match parent {
                    View::Types => "types",
                    View::Records(_) => "records",
                    _ => "fields",
                };
                (format!("{direction} {kind}"), None, parent.path().len(), false)
            }
        };
        let ax_label = id.as_ref().map_or_else(|| label.clone(), |id| format!("{label} · {id}"));
        let icon = row.icon(doc);
        let description = icon.as_ref().map(|(_, kind)| *kind);
        let selected = row == Row::Node(self.location.view);
        let focused = self.tree.focus.is_focused(window) && self.tree.cursor == row;
        let mut frame = div().w_full().h(ui(44.)).px(ui(4.)).flex().items_center();
        frame = frame.child(div().w(ui(10. * depth as f32)).flex_none());
        let mut slot = div().w(ui(22.)).h_full().flex_none().flex().items_center().justify_center();
        if expandable && let Row::Node(v) = row {
            let open = self.tree.open.contains_key(&v);
            let title = format!("{} {ax_label}", if open { "Collapse" } else { "Expand" });
            // Rotate the app's disclosure chevron around its center when expanded.
            let glyph = gpui::svg()
                .path("entry-child")
                .size(ui(16.))
                .flex_none()
                .text_color(rgba(theme().color(Role::TextSecondary).0))
                .when(open, |v| {
                    v.with_transformation(gpui::Transformation::rotate(gpui::Radians(
                        std::f32::consts::FRAC_PI_2,
                    )))
                });
            let mut disclosure = Node::new(gpui::accesskit::Role::DisclosureTriangle);
            disclosure.set_label(title);
            slot = slot.child(
                tree_button(index, row, true, disclosure_id, disclosure, false, owner.clone())
                    .size(ui(22.))
                    .items_center()
                    .justify_center()
                    .child(glyph),
            );
        }
        let is_record = matches!(row,Row::Node(v) if v.is_record());
        let names = div()
            .min_w_0()
            .flex_1()
            .flex()
            .flex_col()
            .child(
                div()
                    .truncate()
                    .line_height(ui(16.))
                    .when(is_record && id.is_none(), |v| v.font_family(ID_FONT))
                    .child(label),
            )
            .when_some(id, |v, id| {
                v.child(
                    div()
                        .truncate()
                        .font_family(ID_FONT)
                        .text_size(ui(11.))
                        .line_height(ui(12.))
                        .child(id),
                )
            });
        let mut node = Node::new(gpui::accesskit::Role::TreeItem);
        node.set_label(ax_label);
        node.set_level(depth + 1);
        node.set_row_index(index);
        node.set_selected(selected);
        if let Some(description) = description {
            node.set_description(description);
        }
        if expandable && let Row::Node(v) = row {
            let expanded = self.tree.open.contains_key(&v);
            node.set_expanded(expanded);
            node.add_action(if expanded {
                gpui::accesskit::Action::Collapse
            } else {
                gpui::accesskit::Action::Expand
            });
            node.push_child(disclosure_id);
        }
        frame.child(slot).child(
            tree_button(index, row, false, item_id, node, focused, owner)
                .h(ui(40.))
                .flex_1()
                .min_w_0()
                .items_center()
                .px(ui(9.))
                .py(ui(6.))
                .when(selected, |v| {
                    v.bg(rgba(theme().color(Role::MenuSelection).0))
                        .text_color(rgba(theme().color(Role::MenuSelectionText).0))
                })
                .when(focused && !selected, |v| {
                    v.border_1().border_color(rgba(theme().color(Role::FocusRing).0))
                })
                .when_some(icon, |button, (icon, kind)| {
                    let color = rgba(
                        theme()
                            .color(if selected {
                                Role::MenuSelectionText
                            } else {
                                Role::TextSecondary
                            })
                            .0,
                    );
                    let glyph = icon.element(color.into());
                    button.gap(ui(5.)).child(
                        div()
                            .id(SharedString::from(format!("docdb-icon-{row:?}")))
                            .on_hover(move |inside, window, _| {
                                controls::set_native_tooltip(window, inside.then_some(kind))
                            })
                            .w(ui(30.))
                            .flex_none()
                            .flex()
                            .justify_center()
                            .items_center()
                            .child(glyph),
                    )
                })
                .child(names),
        )
    }
}

fn tree_button(
    index: usize,
    row: Row,
    toggle: bool,
    id: NodeId,
    mut node: Node,
    focused: bool,
    owner: gpui::WeakEntity<Viewer>,
) -> gpui::Stateful<gpui::Div> {
    use gpui::accesskit::{Action, ActionRequest, Rect};
    let selected = node.is_selected() == Some(true);
    let focus_owner = owner.clone();
    let activate = move |window: &mut Window, cx: &mut App| {
        let _ = owner.update(cx, |viewer, cx| {
            if viewer.tree.rows.get(index) == Some(&row) {
                viewer.tree_action(row, toggle, window, cx);
            }
        });
    };
    let mouse = activate.clone();
    div()
        .id(SharedString::from(format!("docdb-tree-{row:?}-{toggle}")))
        .relative()
        .flex()
        .rounded(ui(4.))
        .when(!selected, |button| {
            button.hover(|v| {
                v.bg(theme_color_or(ThemeColor::ControlPressed, gpui::black().alpha(0.08)))
            })
        })
        .when(crate::desktop::theme::has_custom_palette(), |button| {
            button.active(move |button| {
                button.bg(if selected {
                    theme_color(ThemeColor::MenuSelection)
                        .blend(theme_color(ThemeColor::MenuSelectionText).alpha(0.12))
                } else {
                    theme_color(ThemeColor::Text).alpha(0.18)
                })
            })
        })
        .on_click(move |event, window, cx| {
            if let gpui::ClickEvent::Mouse(mouse_event) = event
                && mouse_event.up.button != gpui::MouseButton::Left
            {
                return;
            }
            mouse(window, cx);
        })
        .child(
            gpui::canvas(
                move |bounds, window, _| {
                    node.set_bounds(Rect::new(
                        bounds.left().to_f64(),
                        bounds.top().to_f64(),
                        bounds.right().to_f64(),
                        bounds.bottom().to_f64(),
                    ));
                    node.add_action(Action::Click);
                    node.add_action(Action::Focus);
                    window.insert_accessibility_node(
                        id,
                        node,
                        focused,
                        Some(Rc::new(move |req: &ActionRequest, window, cx| match req.action {
                            Action::Click => activate(window, cx),
                            Action::Expand | Action::Collapse => {
                                let _ = focus_owner.update(cx, |viewer, cx| {
                                    if let Row::Node(view) = row
                                        && viewer.tree.rows.get(index) == Some(&row)
                                        && viewer.tree.open.contains_key(&view)
                                            != (req.action == Action::Expand)
                                    {
                                        viewer.tree_action(row, true, window, cx);
                                    }
                                });
                            }
                            Action::Focus => {
                                let _ = focus_owner.update(cx, |viewer, cx| {
                                    if viewer.is_current(cx)
                                        && viewer.tree.rows.get(index) == Some(&row)
                                    {
                                        viewer.tree.cursor = row;
                                        viewer.tree.focus.focus(window);
                                        viewer.tree.reveal_cursor = true;
                                        cx.notify();
                                    }
                                });
                            }
                            _ => {}
                        })),
                    );
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docdb_schema::{Declaration, Field, FieldKind, Mode};

    #[test]
    fn paged_tree_fields_round_trip_to_their_schema_positions() {
        let fields = (0..=2 * ROWS + 1)
            .map(|index| Field {
                key: format!("f{index}"),
                kind: if index % 2 == 0 { FieldKind::I32 } else { FieldKind::ListOfI32 },
                extra: Default::default(),
            })
            .collect();
        let root = Declaration {
            name: "Survey".into(),
            mode: Mode::Root,
            fields,
            extra: Default::default(),
        };
        let doc = document::replay(vec![root], |_| Ok(None)).expect("empty sample history");
        let view = View::Fields(0, None);
        assert_eq!(view.tree_child_count(&doc), ROWS + 1);
        let field = view.tree_child(ROWS, &doc);
        assert_eq!(field, View::Value(0, None, 2 * ROWS + 1));
        assert_eq!(field.tree_ordinal(&doc), ROWS);
    }
}
