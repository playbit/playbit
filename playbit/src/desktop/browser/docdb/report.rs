//! A paged record grid with one scroll position shared by its headers and cells.
mod data;
use super::window::semantic_node;
use super::*;
use crate::desktop::theme::color as theme_color;
use crate::ui::desktop::{scrollbar::Scrollbars, zoom};
use data::{Cell, Criterion};
use gpui::accesskit::{Node, Role, SortDirection};
use playbit_api::ui::ThemeColor;

const COLUMN_WIDTH: f32 = 164.;
const MIN_COLUMN_WIDTH: f32 = 64.;
// Leave a quarter of the AX window budget for the outline, toolbar and query controls.
// Each column needs three header nodes and at most three nodes per data cell.
const GRID_NODES: usize = gpui::MAX_ACCESSIBILITY_NODES * 3 / 4;
// A single data row must fit even at maximum zoom-out with minimum-width columns.
// Reserve four columns for partially visible columns and horizontal overscan.
const MAX_VIEWPORT_WIDTH: f32 = ((GRID_NODES - 2) / 6 - 4) as f32 * MIN_COLUMN_WIDTH;

#[derive(Clone, Copy)]
struct ColumnDrag {
    owner: gpui::EntityId,
    revision: u64,
    declaration: usize,
    column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Col {
    Id,
    Field(usize),
}
impl Col {
    fn at(n: usize) -> Self {
        n.checked_sub(1).map_or(Self::Id, Self::Field)
    }
    fn name(self, doc: &Document, i: usize) -> &str {
        match self {
            Self::Id => "Record ID",
            Self::Field(f) => &doc.schema[i].fields[f].key,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Search,
    Filter,
}
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub(super) struct Query {
    sort: Option<(Col, bool)>,
    criteria: BTreeMap<Col, Criterion>,
}
struct Input {
    column: Col,
    mode: Mode,
    editor: Entity<text_editor::TextEditor>,
    focus: bool,
}
pub(super) struct Report {
    pub(super) bars: Entity<Scrollbars>,
    pub(super) restore_scroll: bool,
    rows: Option<(usize, Query, Vec<usize>)>,
    // Logical offsets include the leading edge and the end of the final column.
    column_edges: BTreeMap<usize, Vec<f32>>,
    resize_start: Option<(gpui::Pixels, f32)>,
    busy: bool,
    input: Option<Input>,
}
impl Report {
    pub(super) fn new(cx: &mut Context<Viewer>) -> Self {
        Self {
            bars: cx.new(|_| Scrollbars::new(false)),
            restore_scroll: false,
            rows: None,
            column_edges: BTreeMap::new(),
            resize_start: None,
            busy: false,
            input: None,
        }
    }
    pub(super) fn reset(&mut self) {
        self.restore_scroll = false;
        self.rows = None;
        self.column_edges.clear();
        self.resize_start = None;
        self.input = None;
    }
    pub(super) fn close_input(&mut self) {
        self.input = None;
    }
}

impl Viewer {
    // A changed query supersedes the pending result. Only one scan runs at a time.
    fn report_rows(&mut self, i: usize, cx: &mut Context<Self>) -> bool {
        let query = &self.location.query;
        if query.sort.is_none() && query.criteria.is_empty() {
            return true;
        }
        if self.report.rows.as_ref().is_some_and(|(index, q, _)| *index == i && q == query) {
            return true;
        }
        if !self.report.busy {
            self.report.busy = true;
            let doc = self.document.as_ref().expect("loaded document").clone();
            let snapshot = Arc::downgrade(&doc);
            let query = query.clone();
            let work = cx.background_executor().spawn(async move {
                let rows = query.evaluate(&doc, i);
                (query, rows)
            });
            cx.spawn(async move |owner, cx| {
                let (query, rows) = work.await;
                let _ = owner.update(cx, |v, cx| {
                    v.report.busy = false;
                    if v.is_current(cx)
                        && v.location.view == View::Records(i)
                        && v.location.query == query
                        && v.document
                            .as_ref()
                            .is_some_and(|d| Weak::ptr_eq(&Arc::downgrade(d), &snapshot))
                    {
                        v.report.rows = Some((i, query, rows));
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        false
    }

    pub(super) fn record_report(
        &mut self,
        doc: &Document,
        i: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut body = div().flex().flex_col().min_w_0();
        body = body.child(self.report_query_bar(doc, i, window, cx));
        let ready = self.report_rows(i, cx);
        if ready && std::mem::take(&mut self.report.restore_scroll) {
            self.scroll.read(cx).handle().set_offset(self.location.scroll);
        }
        let handle = self.report.bars.read(cx).handle();
        let scale = zoom::factor(cx);
        let columns = doc.schema[i].fields.len() + 1;
        let edges = self
            .report
            .column_edges
            .entry(i)
            .or_insert_with(|| (0..=columns).map(|n| n as f32 * COLUMN_WIDTH).collect());
        let left = -f32::from(handle.offset().x) / scale;
        let right =
            left + (f32::from(window.viewport_size().width) / scale).min(MAX_VIEWPORT_WIDTH);
        let start = edges.partition_point(|x| *x <= left).saturating_sub(2).min(columns - 1);
        let end = (edges.partition_point(|x| *x < right) + 1).min(columns).max(start + 1);
        let inset = edges[start];
        let total_width = edges[columns];
        let visible: Vec<_> = edges[start..=end]
            .windows(2)
            .enumerate()
            .map(|(n, pair)| (start + n, pair[1] - pair[0], pair[1]))
            .collect();
        let grid_row = || div().flex().items_center().w(ui(total_width)).pl(ui(inset));
        let mut headers = grid_row()
            .relative()
            .h(ui(30.))
            .border_b_1()
            .border_color(crate::desktop::theme::column_divider_color());
        let mut header_cells = Vec::new();
        for &(n, width, _) in &visible {
            let col = Col::at(n);
            let name = col.name(doc, i);
            let label = match self.location.query.sort {
                Some((sorted, desc)) if sorted == col => {
                    format!("{name} {}", if desc { "↓" } else { "↑" })
                }
                _ => name.to_owned(),
            };
            let button = self.control(
                &format!("report-header-{n}"),
                &label,
                controls::Kind::TableHeader,
                false,
                move |v, _| {
                    let desc = v.location.query.sort == Some((col, false));
                    v.location.query.sort = Some((col, desc));
                    v.location.list_start = 0;
                },
                cx,
            );
            let filter = self.report_menu(&button, i, n, name, cx);
            let mut header = Node::new(Role::ColumnHeader);
            header.set_label(name);
            header.set_column_index(n);
            if let Some((sorted, desc)) = self.location.query.sort
                && sorted == col
            {
                header.set_sort_direction(if desc {
                    SortDirection::Descending
                } else {
                    SortDirection::Ascending
                });
            }
            header.set_children(
                [button.entity_id(), filter.entity_id()]
                    .map(|id| text_editor::accessibility_text_ids(id).0)
                    .to_vec(),
            );
            let header_id = self.text_id(&format!("report-heading-{n}"), cx);
            header_cells.push(header_id);
            headers = headers.child(
                div()
                    .w(ui(width))
                    .flex_none()
                    .border_r_1()
                    .border_color(crate::desktop::theme::column_divider_color())
                    .flex()
                    .relative()
                    .items_center()
                    .pr(ui(5.))
                    .child(div().flex_1().min_w_0().child(button))
                    .child(filter)
                    .child(semantic_node(header_id, header)),
            );
        }
        for &(n, width, right_edge) in &visible {
            headers = headers.child(self.column_divider(i, n, width, right_edge, cx));
        }
        let filtered =
            self.location.query.sort.is_some() || !self.location.query.criteria.is_empty();
        let count = if !ready {
            0
        } else if filtered {
            self.report.rows.as_ref().expect("current result").2.len()
        } else {
            doc.record_count(i)
        };
        // The header row and each record row need their own semantic node.
        let nodes_per_row = 1 + 3 * visible.len();
        let page_size = ((GRID_NODES - 1) / nodes_per_row - 1).clamp(1, ROWS);
        let first = self.location.list_start;
        let last = (first + page_size).min(count);
        let mut header_row = Node::new(Role::Row);
        header_row.set_row_index(0);
        header_row.set_children(header_cells.clone());
        let header_id = self.text_id("report-headers", cx);
        let mut rows = vec![header_id];
        let mut grid = div()
            .relative()
            .flex()
            .flex_col()
            .w(ui(total_width))
            .child(headers.child(semantic_node(header_id, header_row)));
        for ordinal in first..last {
            let row = if filtered {
                self.report.rows.as_ref().expect("current result").2[ordinal]
            } else {
                ordinal
            };
            let id = doc.record_id(i, row).expect("existing record");
            let mut row_node = Node::new(Role::Row);
            let record = View::Fields(i, Some(row)).label(doc).text;
            row_node.set_label(record.to_string());
            row_node.set_row_index(ordinal + 1);
            let mut line = grid_row().h(ui(26.)).when(ordinal % 2 == 1, |v| {
                let stripe = if crate::desktop::theme::has_custom_palette() {
                    theme_color(ThemeColor::Text).alpha(0.035)
                } else {
                    gpui::black().alpha(0.025)
                };
                v.bg(stripe)
            });
            for &(n, width, _) in &visible {
                let col = Col::at(n);
                let key = format!("report-{i}-{row}-{n}");
                let value = Cell::read(doc, i, id, col, true).display(512);
                let label = if value.is_empty() {
                    "(empty)".into()
                } else {
                    value.replace(['\r', '\n'], " ")
                };
                let target = match col {
                    Col::Id => Some(View::Fields(i, Some(row))),
                    Col::Field(f) if doc.schema[i].fields[f].kind.is_scalar() => None,
                    Col::Field(f) => Some(View::Value(i, Some(row), f)),
                };
                let (cell, content_id) = if let Some(next) = target {
                    let link = self.field_link(&key, &label, next, cx);
                    let id = link.entity_id();
                    (div().min_w_0().max_w_full().child(link), id)
                } else {
                    let editor = self.selectable_editor(&key, &label, DisplayText::Inline, cx);
                    let id = editor.entity_id();
                    (div().min_w_0().flex_1().child(editor), id)
                };
                let mut node = Node::new(Role::Cell);
                node.set_label(format!("{}, {record}", col.name(doc, i)));
                node.set_value(label);
                node.push_labelled_by(header_cells[n - start]);
                node.set_column_index(n);
                node.set_row_index(ordinal + 1);
                node.push_child(text_editor::accessibility_text_ids(content_id).0);
                let cell_id = self.text_id(&format!("{key}-ax"), cx);
                row_node.push_child(cell_id);
                line = line.child(
                    div()
                        .id(SharedString::from(format!("{key}-cell")))
                        .w(ui(width))
                        .flex_none()
                        .px(ui(8.))
                        .h_full()
                        .flex()
                        .items_center()
                        .on_hover(move |inside, window, _| {
                            controls::set_native_tooltip(window, inside.then_some(value.as_str()))
                        })
                        .relative()
                        .child(cell)
                        .child(semantic_node(cell_id, node)),
                );
            }
            let row_id = self.text_id(&format!("report-row-{i}-{row}"), cx);
            rows.push(row_id);
            grid = grid.child(line.relative().child(semantic_node(row_id, row_node)));
        }
        let mut table = Node::new(Role::Table);
        table.set_label(doc.schema[i].name.clone());
        table.set_children(rows);
        table.set_row_count(count + 1);
        table.set_column_count(columns);
        grid = grid.child(semantic_node(self.text_id("report-table", cx), table));
        let height = 30. + 26. * last.saturating_sub(first) as f32 + 14.;
        let viewport = div()
            .id("docdb-report-grid")
            .size_full()
            .overflow_x_scroll()
            .track_scroll(&handle)
            .on_drag_move::<ColumnDrag>(cx.listener(
                |viewer, event: &gpui::DragMoveEvent<ColumnDrag>, _, cx| {
                    if event.event.pressed_button == Some(gpui::MouseButton::Left) {
                        viewer.resize_column(*event.drag(cx), event.event.position.x, cx);
                    }
                },
            ))
            .child(grid);
        body = body.child(
            div()
                .w_full()
                .max_w(ui(MAX_VIEWPORT_WIDTH))
                .h(ui(height))
                .child(scrolling::viewport(viewport, &self.report.bars)),
        );
        if count == 0 {
            body = body.child(
                self.text(
                    "report-empty",
                    if !ready {
                        "Updating records…"
                    } else if filtered && doc.record_count(i) > 0 {
                        "No matching records"
                    } else {
                        "No records"
                    },
                    cx,
                )
                .p(ui(8.)),
            );
        } else {
            body = body.child(self.docdb_list_pager(count, page_size, cx));
        }
        body
    }

    fn column_divider(
        &self,
        declaration: usize,
        column: usize,
        width: f32,
        right_edge: f32,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let drag = ColumnDrag {
            owner: cx.entity_id(),
            revision: self.navigation_revision,
            declaration,
            column,
        };
        let owner = cx.weak_entity();
        div()
            .id(("report-divider", column))
            .absolute()
            .left(ui(right_edge - 4.))
            .top_0()
            .bottom_0()
            .w(ui(8.))
            .occlude()
            .cursor(gpui::CursorStyle::ResizeLeftRight)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |v, e: &gpui::MouseDownEvent, window, _| {
                    v.report.resize_start = Some((e.position.x, width));
                    window.prevent_default();
                }),
            )
            .on_drag(drag, move |drag, _, window, cx| {
                let _ =
                    owner.update(cx, |v, cx| v.resize_column(*drag, window.mouse_position().x, cx));
                cx.new(|_| gpui::Empty)
            })
    }

    fn resize_column(&mut self, drag: ColumnDrag, x: gpui::Pixels, cx: &mut Context<Self>) {
        if drag.owner != cx.entity_id() || drag.revision != self.navigation_revision {
            return;
        }
        let Some((start, initial_width)) = self.report.resize_start else { return };
        let Some(edges) = self.report.column_edges.get_mut(&drag.declaration) else { return };
        let width = (initial_width + f32::from(x - start) / zoom::factor(cx)).max(MIN_COLUMN_WIDTH);
        let delta = width - (edges[drag.column + 1] - edges[drag.column]);
        if delta != 0. {
            for edge in &mut edges[drag.column + 1..] {
                *edge += delta;
            }
            cx.notify();
        }
    }

    fn report_menu(
        &mut self,
        header: &Entity<controls::Control>,
        i: usize,
        column: usize,
        name: &str,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let col = Col::at(column);
        let entries = ["Search column…", "Filter by value…", "Clear column filter"]
            .into_iter()
            .enumerate()
            .filter(|(n, _)| *n != 2 || self.location.query.criteria.contains_key(&col))
            .map(|(n, label)| crate::runtime::MenuEntry::Action {
                id: n as u32 + 1,
                label: label.into(),
                icon: None,
                checked: None,
                disabled: false,
                destructive: false,
            })
            .collect::<Vec<_>>();
        let owner = cx.weak_entity();
        let revision = self.navigation_revision;
        let activate: controls::Activate = Rc::new(move |action, cx| {
            let _ = owner.update(cx, |v, cx| {
                if !v.is_current(cx)
                    || v.location.view != View::Records(i)
                    || v.navigation_revision != revision
                {
                    return;
                }
                match action {
                    1 => v.start_query(col, Mode::Search, cx),
                    2 => v.start_query(col, Mode::Filter, cx),
                    3 => {
                        v.location.query.criteria.remove(&col);
                        v.location.list_start = 0;
                        v.report.close_input();
                    }
                    _ => return,
                }
                cx.notify();
            });
        });
        let filter = self.control(
            &format!("report-filter-{column}"),
            &format!("Search or filter {name}"),
            controls::Kind::Popup,
            false,
            |_, _| {},
            cx,
        );
        filter.update(cx, |control, cx| {
            control.set_navigation_accessory_icon("column-filter", cx);
            control.set_popup_below();
            control.set_popup_items(&entries, cx);
            control.set_activation(activate.clone());
        });
        let target = header.downgrade();
        header.update(cx, |b, _| {
            b.set_context_menu(Rc::new(move |event, window, cx| {
                let menu = crate::ui::desktop::popup::Request::context(
                    window,
                    event.position,
                    entries.clone(),
                    activate.clone(),
                    cx,
                )
                .target(target.clone());
                cx.defer(move |cx| crate::ui::desktop::popup::open(menu, cx));
            }));
        });
        filter
    }

    fn start_query(&mut self, column: Col, mode: Mode, cx: &mut Context<Self>) {
        let owner = cx.weak_entity();
        let text = self
            .location
            .query
            .criteria
            .get(&column)
            .filter(|c| c.mode == mode)
            .map(|c| c.term.as_str())
            .unwrap_or("");
        let editor = cx.new(|cx| {
            text_editor::TextEditor::new(text, cx)
                .literal()
                .bound_edits(4096)
                .inspector_field()
                .on_commit(Arc::new(move |term, _, cx| {
                    let term = term.to_owned();
                    let _ = owner.update(cx, |v, cx| v.apply_query(term, cx));
                    true
                }))
        });
        self.report.input = Some(Input { column, mode, editor, focus: true });
    }

    fn apply_query(&mut self, term: String, cx: &mut Context<Self>) {
        let Some(input) = self.report.input.take() else { return };
        if input.mode == Mode::Search && term.is_empty() {
            self.location.query.criteria.remove(&input.column);
        } else {
            self.location.query.criteria.insert(input.column, Criterion { mode: input.mode, term });
        }
        self.location.list_start = 0;
        cx.notify();
    }

    fn report_query_bar(
        &mut self,
        doc: &Document,
        i: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut bar = div().flex().flex_col();
        for (column, criterion) in self.location.query.criteria.clone() {
            let label = format!(
                "{} {} “{}”",
                column.name(doc, i),
                if criterion.mode == Mode::Search { "contains" } else { "matches" },
                criterion.term
            );
            bar = bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap(ui(8.))
                    .pb(ui(6.))
                    .child(
                        self.text(&format!("criterion-{column:?}"), label, cx).min_w_0().truncate(),
                    )
                    .child(self.button(
                        &format!("clear-{column:?}"),
                        "Clear",
                        false,
                        move |v, _| {
                            v.location.query.criteria.remove(&column);
                            v.location.list_start = 0;
                        },
                        cx,
                    )),
            );
        }
        if let Some(input) = &mut self.report.input {
            let name = input.column.name(doc, i);
            let numeric =
                matches!(input.column,Col::Field(f) if doc.schema[i].fields[f].kind.is_scalar());
            let label = match input.mode {
                Mode::Search => format!("Search {name}"),
                Mode::Filter => format!("Filter {name}"),
            };
            input.editor.update(cx, |e, cx| {
                e.set_placeholder(match input.mode {
                    Mode::Search => "Contains text",
                    Mode::Filter if numeric => "e.g. 10 or >= 10",
                    Mode::Filter => "Exact value",
                });
                if input.focus {
                    e.focus_from_tab(window, cx);
                }
            });
            input.focus = false;
            let editor = input.editor.clone();
            bar = bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap(ui(6.))
                    .pb(ui(8.))
                    .child(self.text("report-query-label", label, cx))
                    .child(div().flex_1().min_w_0().child(editor))
                    .child(self.button(
                        "report-apply",
                        "Apply",
                        false,
                        |v, cx| {
                            if let Some(input) = &v.report.input {
                                let s = input.editor.read(cx).text().to_owned();
                                v.apply_query(s, cx);
                            }
                        },
                        cx,
                    ))
                    .child(self.button(
                        "report-cancel",
                        "Cancel",
                        false,
                        |v, _| v.report.close_input(),
                        cx,
                    )),
            );
        }
        bar
    }
}
