//! Read-only DocDB inspection for the selected append log.
mod document;
mod export;
mod navigation;
mod report;
mod tree;
mod window;

use super::{read::Cancellation, *};
use crate::ui::desktop::table::{self, Column};
use crate::{
    desktop::worker_queue::Gate,
    engine::tool_client::DataContext,
    package::{AppIdentity, DOCDB_SCHEMA_PREFIX, Package, docdb_schema_path},
    runtime::host::{DataCall, DataOperation, DataResult},
    store::volume_index::EntryAddress,
    ui::desktop::zoom::length as ui,
};
use document::{Document, ROWS, RecordId, RecordLink, ValueCursor, ValuePart};
use std::{
    path::{Path, PathBuf},
    sync::Weak,
};
use text_editor::DisplayText;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    address: EntryAddress,
    session: Option<[u8; 32]>,
    epoch: u64,
}

#[derive(Clone, Copy)]
enum SchemaRequest {
    App,
    File,
    Bundled(usize),
}

enum SchemaSource {
    File(PathBuf),
    Bundled(Arc<BundledSchemas>, usize),
}

enum SchemaSelection {
    Source(SchemaSource),
    List(Arc<BundledSchemas>),
    Picker,
}

struct BundledSchemas {
    package: Package,
    paths: Vec<String>,
}

struct SchemaPage {
    bundled: Arc<BundledSchemas>,
    start: usize,
}

const BACK_DEPTH: usize = 32;
use controls::ID_FONT;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum View {
    #[default]
    Types,
    Records(usize),
    Fields(usize, Option<usize>),
    Value(usize, Option<usize>, usize),
}

#[derive(Default)]
struct Location {
    view: View,
    list_start: usize,
    value_pages: Vec<ValueCursor>,
    query: report::Query,
    report_x: gpui::Pixels,
    scroll: gpui::Point<gpui::Pixels>,
}

pub(super) struct Viewer {
    browser: gpui::WeakEntity<Browser>,
    target: Target,
    active: Option<Arc<Cancellation>>,
    document: Option<Arc<Document>>,
    schema_name: String,
    exporting: bool,
    copying: bool,
    value_editors: BTreeMap<String, Entity<text_editor::TextEditor>>,
    importing: bool,
    picking_schema_file: bool,
    associated_schema: Option<DocdbSchema>,
    schema_page: Option<SchemaPage>,
    error: Option<String>,
    location: Location,
    back: Vec<Location>,
    forward: Vec<Location>,
    navigation_revision: u64,
    report: report::Report,
    tree: tree::Tree,
    tree_width: Option<f32>,
    scroll: Entity<crate::ui::desktop::scrollbar::Scrollbars>,
    focus: gpui::FocusHandle,
    _browser_observers: gpui::Subscription,
    rendered_controls: std::collections::BTreeSet<String>,
    controls: BTreeMap<String, Entity<controls::Control>>,
    text_ids: BTreeMap<String, Entity<()>>,
}

#[derive(Default)]
struct ImportSlot(Weak<Cancellation>);
impl gpui::Global for ImportSlot {}

impl Browser {
    pub(super) fn clear_docdb(&mut self, cx: &mut App) {
        if let Some(handle) = self.docdb_window.take() {
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
        }
    }

    pub(in crate::desktop) fn set_docdb_schema(
        &mut self,
        schema: Option<DocdbSchema>,
        cx: &mut App,
    ) {
        if self.docdb_schema == schema {
            return;
        }
        self.docdb_schema = schema;
        let Some(window) = self.docdb_window else { return };
        let Ok(viewer) = window.read(cx) else { return };
        if viewer.associated_schema.is_none() && viewer.schema_page.is_none() {
            return;
        }
        if viewer.picking_schema_file {
            // Keep the open file dialog while discarding choices from the previous build.
            let _ = window.update(cx, |viewer, _, cx| {
                viewer.schema_page = None;
                if viewer.associated_schema.take().is_some() {
                    viewer.discard_document(cx);
                }
                viewer.docdb_scroll_to_top(cx);
                cx.notify();
            });
        } else {
            self.clear_docdb(cx);
        }
    }

    fn docdb_target(&self) -> Option<Target> {
        let details = self.details.as_ref()?;
        let gate = self.send.gate();
        let epoch = gate.epoch();
        (self.selected == Some(details.entry.id)
            && details.entry.info.protocol == Some(DatabaseProtocol::BlobLog)
            && details.readable
            && !details.entry.deleted
            && (!self.entry_deletion_pending() || !self.entry_is_hidden(details.entry.id))
            && gate.accepts(epoch))
        .then_some(Target {
            address: EntryAddress { volume: self.volume.id, entry: details.entry.id },
            session: self.shared_session(),
            epoch,
        })
    }

    pub(super) fn docdb_launcher(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let Some(target) = self.docdb_target() else { return div() };
        let button = self.button(
            "docdb-open",
            "Inspect DocDB…",
            false,
            move |_, cx| {
                let owner = cx.weak_entity();
                // GPUI renders a new window immediately. Release the browser borrow first.
                cx.defer(move |cx| {
                    if let Some(owner) = owner.upgrade()
                        && owner.read(cx).docdb_target() == Some(target)
                    {
                        Viewer::open(owner, target, cx);
                    }
                });
            },
            cx,
        );
        div().flex().child(button)
    }
}

impl Viewer {
    fn is_current(&self, cx: &App) -> bool {
        self.browser.upgrade().is_some_and(|owner| {
            let browser = owner.read(cx);
            browser.docdb_target() == Some(self.target)
                && (self.associated_schema.is_none()
                    || self.associated_schema == browser.docdb_schema)
        })
    }

    fn discard_document(&mut self, cx: &App) {
        self.report.reset();
        if let Some(document) = self.document.take() {
            cx.background_executor().spawn(async move { drop(document) }).detach();
        }
    }

    fn choose_docdb_schema(&mut self, request: SchemaRequest, cx: &mut Context<Self>) {
        let Some(owner) = self.browser.upgrade() else { return };
        if !self.is_current(cx) {
            return;
        }
        let target = self.target;
        if cx.default_global::<ImportSlot>().0.upgrade().is_some() {
            self.error =
                Some("A DocDB import is already in progress. Try again when it finishes.".into());
            cx.notify();
            return;
        }

        let associated = match request {
            SchemaRequest::App | SchemaRequest::Bundled(_) => owner.read(cx).docdb_schema.clone(),
            SchemaRequest::File => None,
        };
        let bundled = self.schema_page.as_ref().map(|page| page.bundled.clone());
        let active = Arc::new(Cancellation::default());
        cx.global_mut::<ImportSlot>().0 = Arc::downgrade(&active);
        self.active = Some(active.clone());
        self.error = None;
        cx.notify();
        let executor = cx.background_executor().clone();
        let gate = owner.read(cx).send.gate();
        let profile = crate::engine::profile_path();
        cx.spawn(async move |owner, cx| {
            let current = |viewer: &Viewer, cx: &App, expected: Option<&DocdbSchema>| {
                viewer.is_current(cx)
                    && expected.is_none_or(|expected| {
                        viewer.browser.upgrade().is_some_and(|owner| {
                            owner.read(cx).docdb_schema.as_ref() == Some(expected)
                        })
                    })
                    && viewer.active.as_ref().is_some_and(|job| Arc::ptr_eq(job, &active))
            };
            let selection = match (request, associated.clone()) {
                (SchemaRequest::App, Some(schema)) => {
                    let profile = profile.clone();
                    executor.spawn(async move { find_schema(&profile, &schema) }).await
                }
                (SchemaRequest::Bundled(index), _) => bundled
                    .filter(|bundle| index < bundle.paths.len())
                    .map(|bundle| SchemaSelection::Source(SchemaSource::Bundled(bundle, index)))
                    .ok_or_else(|| "Bundled schema is unavailable.".into()),
                _ => Ok(SchemaSelection::Picker),
            };
            let mut expected = associated.as_ref();
            let source = match selection {
                Ok(SchemaSelection::Source(source)) => Ok(Some(source)),
                Ok(SchemaSelection::List(bundled)) => {
                    let _ = owner.update(cx, |viewer, cx| {
                        if current(viewer, cx, expected) {
                            viewer.schema_page = Some(SchemaPage { bundled, start: 0 });
                            viewer.docdb_scroll_to_top(cx);
                        }
                    });
                    Ok(None)
                }
                Ok(SchemaSelection::Picker) => {
                    let picker = owner.update(cx, |viewer, cx| {
                        current(viewer, cx, expected).then(|| {
                            viewer.picking_schema_file = true;
                            cx.prompt_for_paths(gpui::PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: false,
                                prompt: Some("Choose DocDB Schema".into()),
                            })
                        })
                    });
                    match picker {
                        Ok(Some(paths)) => {
                            // Once the picker opens, the user's file is independent of the build.
                            expected = None;
                            match paths.await {
                                Ok(Ok(paths)) => Ok(paths
                                    .and_then(|paths| paths.into_iter().next())
                                    .map(SchemaSource::File)),
                                _ => Err("Playbit couldn’t select a schema file.".into()),
                            }
                        }
                        _ => Ok(None),
                    }
                }
                Err(error) => Err(error),
            };
            let result = match source {
                Ok(Some(source)) => {
                    let started = owner.update(cx, |viewer, cx| {
                        if !current(viewer, cx, expected) {
                            return false;
                        }
                        viewer.associated_schema = expected.cloned();
                        viewer.schema_page = None;
                        viewer.picking_schema_file = false;
                        viewer.importing = true;
                        viewer.discard_document(cx);
                        cx.notify();
                        true
                    });
                    if matches!(started, Ok(true)) {
                        let read = active.clone();
                        executor
                            .spawn(async move {
                                read.check(&gate, target.epoch)?;
                                let (name, schema) = source.read().map_err(|error| {
                                    format!("Playbit couldn’t open the schema. {error}")
                                })?;
                                let document =
                                    load_document(schema, &profile, target, &gate, &read)?;
                                Ok(Some((name, document)))
                            })
                            .await
                    } else {
                        Ok(None)
                    }
                }
                result => result.map(|_| None),
            };
            let mut result = Some(result);
            let _ = owner.update(cx, |viewer, cx| {
                if viewer.active.as_ref().is_some_and(|job| Arc::ptr_eq(job, &active)) {
                    let install = current(viewer, cx, expected);
                    viewer.active = None;
                    viewer.picking_schema_file = false;
                    viewer.importing = false;
                    if install && let Some(result) = result.take() {
                        viewer.finish_docdb_import(result, cx);
                    }
                    cx.notify();
                }
            });
            if result.is_some() {
                executor.spawn(async move { drop(result) }).detach();
            }
        })
        .detach();
    }

    fn finish_docdb_import(
        &mut self,
        result: crate::engine::Result<Option<(String, Document)>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Some((name, document))) => {
                self.error = None;
                self.schema_name = name;
                self.tree.reset(&document);
                self.report.reset();
                self.document = Some(Arc::new(document));
                self.back.clear();
                self.forward.clear();
                self.navigation_revision += 1;
                self.location = Location::default();
                self.docdb_scroll_to_top(cx);
            }
            Ok(None) => {}
            Err(error) => {
                let mut message = error.to_string();
                if message.len() > 320 {
                    message.truncate(message.floor_char_boundary(320));
                    message.push('…');
                }
                self.error = Some(message);
            }
        }
    }

    fn docdb_scroll_to_top(&self, cx: &Context<Self>) {
        self.scroll.read(cx).handle().set_offset(gpui::point(px(0.), px(0.)));
    }

    fn open_docdb_view(&mut self, view: View, cx: &mut Context<Self>) {
        if self.select_docdb_view(view, cx) {
            self.tree.reveal(view, self.document.as_ref().expect("loaded document"));
        }
    }

    fn select_docdb_view(&mut self, view: View, cx: &mut Context<Self>) -> bool {
        if self.document.is_none() || self.location.view == view {
            return false;
        }
        self.forward.clear();
        if self.back.len() == BACK_DEPTH {
            self.back.remove(0);
        }
        let previous = self.navigate_to(Location { view, ..Default::default() }, cx);
        self.back.push(previous);
        true
    }

    fn navigate_to(&mut self, next: Location, cx: &Context<Self>) -> Location {
        let scroll = self.scroll.read(cx).handle();
        self.navigation_revision += 1;
        self.report.close_input();
        let horizontal = self.report.bars.read(cx).handle();
        self.location.report_x = horizontal.offset().x;
        horizontal.set_offset(gpui::point(next.report_x, px(0.)));
        if !self.report.restore_scroll {
            self.location.scroll = scroll.offset();
        }
        // A loading report can be shorter than its saved offset. Restore it
        // once its rows are ready for layout.
        self.report.restore_scroll =
            matches!(next.view, View::Records(_)) && next.scroll.y != px(0.);
        scroll.set_offset(next.scroll);
        std::mem::replace(&mut self.location, next)
    }

    fn back_docdb(&mut self, cx: &mut Context<Self>) {
        self.jump_history(true, 1, cx);
    }

    fn forward_docdb(&mut self, cx: &mut Context<Self>) {
        self.jump_history(false, 1, cx);
    }

    fn jump_history(&mut self, back: bool, steps: usize, cx: &Context<Self>) {
        let stack = if back { &mut self.back } else { &mut self.forward };
        if steps == 0 || steps > stack.len() {
            return;
        }
        let mut journey = stack.split_off(stack.len() - steps).into_iter();
        let next = journey.next().expect("nonempty history jump");
        self.tree.reveal(next.view, self.document.as_ref().expect("loaded document"));
        let previous = self.navigate_to(next, cx);
        let opposite = if back { &mut self.forward } else { &mut self.back };
        opposite.push(previous);
        opposite.extend(journey.rev());
    }

    fn docdb_content(
        &mut self,
        document: &Document,
        view: View,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        use crate::docdb_schema::Mode;
        let mut body = div().flex().flex_col();
        if let View::Records(i) = view {
            return self.record_report(document, i, window, cx);
        }
        if let View::Value(index, id, field) = view {
            let id = id.and_then(|row| document.record_id(index, row));
            return body.child(self.docdb_value(document, index, id, field, window, cx));
        }

        let count = view.child_count(document);
        if matches!(view, View::Types) && document.entries == 0 && !document.cached {
            body = body.child(self.text("docdb-empty-log", "The append log is empty.", cx));
        }
        if count == 0 {
            let message = match view {
                View::Types => "The schema declares no types.",
                _ => "No fields",
            };
            return body.child(self.text("docdb-empty", message, cx));
        }

        let (first, second, column) = match view {
            View::Types => ("Type name", "Kind", Column::Name),
            View::Records(_) => unreachable!(),
            View::Fields(..) => ("Field", "Value", Column::Name),
            View::Value(..) => unreachable!(),
        };
        body = body.child(self.docdb_header(first, second, column, window, cx));
        let start = self.location.list_start;
        for row in start..(start + ROWS).min(count) {
            let key = format!("docdb-row-{}", row - start);
            let content = match view {
                View::Types => {
                    let declaration = &document.schema[row];
                    let label = match declaration.mode {
                        Mode::Root => "Root".to_string(),
                        Mode::Table => {
                            format!("Table · {}", document.record_count(row))
                        }
                        Mode::Anon => format!("Anonymous · {}", document.record_count(row)),
                    };
                    self.docdb_row(
                        &key,
                        &declaration.name,
                        label,
                        view.child(row, document),
                        window,
                        cx,
                    )
                }
                View::Records(_) => unreachable!(),
                View::Fields(index, row_id) => {
                    let field = &document.schema[index].fields[row];
                    let next = view.child(row, document);
                    let id = row_id.and_then(|r| document.record_id(index, r));
                    let value = match field.kind {
                        crate::docdb_schema::FieldKind::Utf8String => {
                            document.text_preview(index, id, row, 160)
                        }
                        _ => document.scalar(index, id, row).unwrap_or_else(|| {
                            use crate::docdb_schema::FieldKind::*;
                            match field.kind {
                                Bytes => "Bytes",
                                RichTextDocument => "Rich text",
                                ListOfLinks => "Links",
                                _ => "Integer list",
                            }
                            .into()
                        }),
                    };
                    self.docdb_row(&key, &field.key, value, next, window, cx)
                }
                View::Value(..) => break,
            };
            body = body.child(content);
        }
        body.child(self.docdb_list_pager(count, ROWS, cx))
    }

    fn docdb_list_pager(
        &mut self,
        count: usize,
        page_size: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let start = self.location.list_start;
        self.docdb_pager(
            format!("{}–{} of {count}", start + 1, (start + page_size).min(count)),
            start > 0,
            start + page_size < count,
            move |viewer, _| viewer.location.list_start = start.saturating_sub(page_size),
            move |viewer, _| viewer.location.list_start = start + page_size,
            cx,
        )
    }

    fn docdb_header(
        &mut self,
        first: &str,
        second: &str,
        column: Column,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let labels = [
            self.text("docdb-first-column", first.to_owned(), cx),
            self.text("docdb-second-column", second.to_owned(), cx),
        ];
        table::header(labels, column, window).mb(ui(8.))
    }

    fn selectable(
        &mut self,
        key: &str,
        value: &str,
        display: DisplayText,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div().min_w_0().flex_1().child(self.selectable_editor(key, value, display, cx))
    }

    fn selectable_editor(
        &mut self,
        key: &str,
        value: &str,
        display: DisplayText,
        cx: &mut Context<Self>,
    ) -> Entity<text_editor::TextEditor> {
        // Slots are bounded by the visible page. Keep selection across repaints.
        let key = format!("{key}-{display:?}");
        self.rendered_controls.insert(key.clone());
        let editor = self.value_editors.entry(key).or_insert_with(|| {
            cx.new(|cx| text_editor::TextEditor::new("", cx).display_text_field(display))
        });
        editor.update(cx, |editor, cx| editor.acknowledge(None, value, cx));
        editor.clone()
    }

    fn docdb_row(
        &mut self,
        key: &str,
        name: &str,
        detail: String,
        next: View,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let scalar = matches!(next, View::Value(i,_,f) if self.document.as_ref().is_some_and(|doc| doc.schema[i].fields[f].kind.is_scalar()));
        let name_cell = if scalar {
            self.text(key, name.to_owned(), cx).min_w_0().truncate()
        } else {
            div().min_w_0().child(self.field_link(key, name, next, cx))
        };
        let mut value = div().flex_1().min_w_0().flex().items_center().child(self.selectable(
            &format!("{key}-value"),
            &detail,
            DisplayText::Inline,
            cx,
        ));
        if let View::Value(i, _, f) = next
            && self.document.as_ref().is_some_and(|doc| {
                matches!(
                    doc.schema[i].fields[f].kind,
                    crate::docdb_schema::FieldKind::Utf8String
                        | crate::docdb_schema::FieldKind::RichTextDocument
                )
            })
        {
            value = value.child(self.copy_button(key, name, next, cx));
        }
        div().px(ui(4.)).child(table::row_content(Column::Name, name_cell, value, window))
    }

    fn field_link(
        &mut self,
        key: &str,
        label: &str,
        next: View,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let link = self.control(
            key,
            label,
            controls::Kind::NavigationLink,
            false,
            move |v, cx| v.open_docdb_view(next, cx),
            cx,
        );
        link.update(cx, |b, cx| b.set_label_id_start(next.is_record().then_some(0), cx));
        link
    }

    fn record_row(
        &mut self,
        key: &str,
        id: &str,
        detail: String,
        next: Option<View>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let id_cell = if let Some(next) = next {
            div().min_w_0().child(self.field_link(key, id, next, cx))
        } else {
            self.selectable(&format!("{key}-id"), id, DisplayText::Code, cx)
                .text_color(rgba(theme().color(Role::TextSecondary).0))
        };
        let value = self.selectable(&format!("{key}-preview"), &detail, DisplayText::Inline, cx);
        div().px(ui(4.)).child(table::row_content(Column::RecordId, id_cell, value, window))
    }

    fn copy_button(
        &mut self,
        key: &str,
        name: &str,
        view: View,
        cx: &mut Context<Self>,
    ) -> Entity<controls::Control> {
        let button = self.button(
            &format!("{key}-copy"),
            &format!("Copy {name}"),
            self.copying,
            move |viewer, cx| viewer.copy_field(view, cx),
            cx,
        );
        button.update(cx, |b, cx| b.set_navigation_accessory_icon("menu-copy", cx));
        button
    }

    fn copy_field(&mut self, view: View, cx: &mut Context<Self>) {
        let View::Value(i, row, f) = view else { return };
        let Some(document) = self.document.clone() else { return };
        if self.copying {
            return;
        }
        self.copying = true;
        let snapshot = Arc::downgrade(&document);
        let task = cx.background_executor().spawn(async move {
            document.field_text(i, row.and_then(|r| document.record_id(i, r)), f)
        });
        cx.spawn(async move |owner, cx| {
            let result = task.await;
            let _ = owner.update(cx, |viewer, cx| {
                viewer.copying = false;
                cx.notify();
                if viewer.is_current(cx)
                    && viewer
                        .document
                        .as_ref()
                        .is_some_and(|doc| std::sync::Weak::ptr_eq(&Arc::downgrade(doc), &snapshot))
                {
                    match result {
                        Ok(text) => cx.write_to_clipboard(gpui::ClipboardItem::new_string(text)),
                        Err(err) => viewer.error = Some(format!("Could not copy field. {err}")),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn docdb_value(
        &mut self,
        document: &Document,
        index: usize,
        id: Option<RecordId>,
        field: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if document.schema[index].fields[field].kind == crate::docdb_schema::FieldKind::ListOfLinks
        {
            return match document.links(index, id, field) {
                Ok(links) => self.docdb_links(document, links, window, cx),
                Err(error) => self.text("docdb-value-error", error.to_string(), cx),
            };
        }
        let cursor = self.location.value_pages.last().copied().unwrap_or_default();
        let (value, next) = match document.value(index, id, field, cursor) {
            Ok(value) => value,
            Err(error) => return self.text("docdb-value-error", error.to_string(), cx),
        };
        let mut body = div().flex().flex_col().items_start().gap(ui(10.));
        let definition = &document.schema[index].fields[field];
        let is_text = matches!(
            definition.kind,
            crate::docdb_schema::FieldKind::Utf8String
                | crate::docdb_schema::FieldKind::RichTextDocument
        );
        if is_text {
            body = body.child(self.copy_button(
                "docdb-field",
                &definition.key,
                self.location.view,
                cx,
            ));
        }
        if value.is_empty() {
            body = body.child(self.text("docdb-value", "Empty", cx));
        }
        for (index, part) in value.into_iter().enumerate() {
            let key = format!("docdb-value-{index}");
            let row = match part {
                ValuePart::Text(text) => self
                    .selectable(
                        &key,
                        &text,
                        if is_text { DisplayText::Wrapped } else { DisplayText::Code },
                        cx,
                    )
                    .w_full()
                    .flex_none(),
                ValuePart::Link(id) => self.docdb_link(document, id, &key, window, cx),
            };
            body = body.child(row);
        }
        let pages = self.location.value_pages.len();
        let pager = self.docdb_pager(
            format!("Page {}", pages + 1),
            pages > 0,
            next.is_some(),
            |viewer, _| {
                viewer.location.value_pages.pop();
            },
            move |viewer, _| {
                if let Some(next) = next
                    && viewer
                        .location
                        .value_pages
                        .last()
                        .is_none_or(|page| page.offset < next.offset)
                {
                    viewer.location.value_pages.push(next);
                }
            },
            cx,
        );
        body.child(pager)
    }

    fn docdb_links(
        &mut self,
        document: &Document,
        links: &[RecordId],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if links.is_empty() {
            return self.text("docdb-value", "Empty", cx);
        }
        let start = self.location.list_start;
        let mut body = div().flex().flex_col().child(self.docdb_header(
            "Record ID",
            "Preview",
            Column::RecordId,
            window,
            cx,
        ));
        for (row, id) in links.iter().skip(start).take(ROWS).copied().enumerate() {
            body =
                body.child(self.docdb_link(document, id, &format!("docdb-link-{row}"), window, cx));
        }
        body.child(self.docdb_list_pager(links.len(), ROWS, cx))
    }

    fn docdb_link(
        &mut self,
        document: &Document,
        id: RecordId,
        key: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (detail, target) = match document.record_link(id) {
            RecordLink::Record { declaration: index, row } => {
                let preview = document.record_preview(index, id);
                let name = &document.schema[index].name;
                (
                    if preview.is_empty() { name.clone() } else { format!("{preview} · {name}") },
                    Some(View::Fields(index, Some(row))),
                )
            }
            RecordLink::Missing => ("Record unavailable".into(), None),
            RecordLink::Ambiguous => ("Multiple matching record types".into(), None),
        };
        self.record_row(key, &crate::identifier::encode(&id), detail, target, window, cx)
    }

    fn docdb_pager(
        &mut self,
        label: String,
        previous: bool,
        next: bool,
        go_back: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        go_forward: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if !previous && !next {
            return div();
        }
        let previous = self.button(
            "docdb-prev-page",
            "Previous",
            !previous,
            move |viewer, cx| {
                go_back(viewer, cx);
                viewer.docdb_scroll_to_top(cx);
            },
            cx,
        );
        let next = self.button(
            "docdb-next-page",
            "Next",
            !next,
            move |viewer, cx| {
                go_forward(viewer, cx);
                viewer.docdb_scroll_to_top(cx);
            },
            cx,
        );
        div()
            .flex()
            .items_center()
            .gap(ui(8.))
            .child(previous)
            .child(self.text("docdb-page", label, cx))
            .child(next)
    }
}

fn project_schema(profile: &Path, app: &AppIdentity) -> Option<PathBuf> {
    let source = crate::paths::app_source::find(profile, app)?;
    crate::docdb_schema::project_schema(&source)
}

fn find_schema(profile: &Path, schema: &DocdbSchema) -> crate::engine::Result<SchemaSelection> {
    if let Some(build) = schema.build.as_deref()
        && let Some(bundled) = bundled_schemas(profile, build)?
    {
        let bundled = Arc::new(bundled);
        return Ok(if bundled.paths.len() == 1 {
            SchemaSelection::Source(SchemaSource::Bundled(bundled, 0))
        } else {
            SchemaSelection::List(bundled)
        });
    }
    Ok(match project_schema(profile, &schema.app) {
        Some(path) => SchemaSelection::Source(SchemaSource::File(path)),
        None => SchemaSelection::Picker,
    })
}

fn bundled_schemas(profile: &Path, build: &str) -> crate::engine::Result<Option<BundledSchemas>> {
    let digest = crate::identifier::decode::<32>(build)?;
    let path = profile.join(crate::paths::BUILDS).join(build);
    let package = match Package::open(&path) {
        Ok(package) => package,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if package.digest() != digest {
        return Err("App build content hash mismatch.".into());
    }
    let paths: Vec<_> = package
        .index()
        .entries
        .iter()
        .filter_map(|entry| docdb_schema_path(&entry.path).map(str::to_owned))
        .collect();
    Ok((!paths.is_empty()).then_some(BundledSchemas { package, paths }))
}

impl SchemaSource {
    fn read(&self) -> crate::engine::Result<(String, crate::docdb_schema::Schema)> {
        use crate::docdb_schema::{MAX_BYTES, decode_for_inspection, read_for_inspection};
        match self {
            Self::File(path) => {
                let schema = read_for_inspection(path)?;
                let name = path.file_name().map(|name| name.to_string_lossy().into_owned());
                Ok((name.unwrap_or_default(), schema))
            }
            Self::Bundled(bundled, index) => {
                let name = &bundled.paths[*index];
                let path = format!("{DOCDB_SCHEMA_PREFIX}{name}");
                let bytes = bundled.package.read(&path, 0, MAX_BYTES + 1)?;
                Ok((name.clone(), decode_for_inspection(&bytes)?))
            }
        }
    }
}

fn load_document(
    schema: crate::docdb_schema::Schema,
    profile: &Path,
    target: Target,
    gate: &Gate,
    read: &Cancellation,
) -> crate::engine::Result<Document> {
    read.check(gate, target.epoch)?;
    let exchange = |request| read.exchange(profile, request, gate, target.epoch);
    let mut context = DataContext::open_browser(target.address.volume, target.session, &exchange)?;
    let document = document::replay(schema, |cursor| {
        let result = context.execute(DataCall {
            volume: *target.address.volume.as_bytes(),
            operation: DataOperation::InspectBloblog {
                log: *target.address.entry.as_bytes(),
                cursor,
            },
        })?;
        match result {
            DataResult::BloblogPage(page) => Ok(Some(page)),
            DataResult::BloblogCachedEnd => Ok(None),
            _ => {
                Err("Playbit received an unexpected response while reading the append log.".into())
            }
        }
    });
    let document = context.finish(document)?;
    read.check(gate, target.epoch)?;
    Ok(document)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert fixture decoding and the rendered inspector.")]
mod tests {
    use super::*;
    use crate::store::bloblog::{self, Cursor, Page};
    use playbit_api::docdb::{Doc, RNG, SyncHelper};

    const LIST_SCHEMA: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../guests/little-list/src/schema.pbdoc-schema"
    ));

    #[test]
    fn downloaded_docdb_schema_decodes_session_records_without_project_source() {
        let profile = tempfile::tempdir().unwrap();
        let publisher = Id::from_bytes([5; 16]);
        let app = AppIdentity { publisher, app_id: "little-list".into() };
        let project = tempfile::tempdir().unwrap();
        let manifest = crate::package::Manifest::from_source(
            "app_id='little-list'\nname='Little List'\nbuild_cmd='cargo build'\n",
        )
        .unwrap();
        std::fs::write(project.path().join(crate::package::VOLUME_INITIALIZERS_FILE), b"{}")
            .unwrap();
        std::fs::create_dir(project.path().join("src")).unwrap();
        std::fs::write(project.path().join("src/schema.pbdoc-schema"), LIST_SCHEMA).unwrap();
        let package = manifest.bundle(project.path(), b"\0asm\x01\0\0\0".to_vec()).unwrap();
        let package =
            crate::package::signature::testing::authenticate(&package, publisher, 100).unwrap();
        let build = package.id().unwrap();
        let builds = profile.path().join(crate::paths::BUILDS);
        std::fs::create_dir(&builds).unwrap();
        std::fs::write(builds.join(&build), package.to_bytes().unwrap()).unwrap();
        drop(project);
        assert!(project_schema(profile.path(), &app).is_none());
        let association = DocdbSchema { app: app.clone(), build: Some(build.clone()) };
        let SchemaSelection::Source(source @ SchemaSource::Bundled(_, _)) =
            find_schema(profile.path(), &association).unwrap()
        else {
            panic!("expected the cached app's schema")
        };
        let (name, schema) = source.read().unwrap();
        assert_eq!(name, "src/schema.pbdoc-schema");
        let doc = fixture_from_schema(schema);
        assert_eq!(doc.schema[1].name, "Item");
        assert_eq!(doc.record_count(1), ROWS + 1);
        assert_eq!(doc.field_data(1, Some([0x20; 16]), 0), b"Write release notes");

        let wrong_build = crate::identifier::encode(&[6; 32]);
        let association = DocdbSchema { app, build: Some(wrong_build.clone()) };
        assert!(matches!(
            find_schema(profile.path(), &association).unwrap(),
            SchemaSelection::Picker
        ));
        std::fs::rename(builds.join(build), builds.join(wrong_build)).unwrap();
        assert!(
            find_schema(profile.path(), &association)
                .err()
                .unwrap()
                .to_string()
                .contains("hash mismatch")
        );
    }

    #[test]
    fn docdb_finds_only_the_schema_in_the_associated_app_source() {
        let profile = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let app = AppIdentity { publisher: Id::from_bytes([5; 16]), app_id: "little-list".into() };
        let other = AppIdentity { app_id: "other-app".into(), ..app.clone() };
        std::fs::write(project.path().join(crate::package::MANIFEST_FILE), b"").unwrap();
        crate::paths::app_source::remember(profile.path(), &app, project.path()).unwrap();
        assert!(project_schema(profile.path(), &app).is_none());
        let src = project.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let schema = src.join("schema.pbdoc-schema");
        std::fs::write(&schema, b"[]").unwrap();
        assert_eq!(project_schema(profile.path(), &app), Some(schema.canonicalize().unwrap()));
        assert!(project_schema(profile.path(), &other).is_none());
    }

    struct TestRng(u8);

    impl RNG for TestRng {
        #[allow(unsafe_code, reason = "DocDB supplies a writable buffer of exactly len bytes.")]
        fn secure_random_bytes(&mut self, bytes: *mut u8, len: usize) {
            self.0 += 1;
            unsafe { std::slice::from_raw_parts_mut(bytes, len) }.fill(self.0);
        }
    }

    fn fixture() -> Document {
        fixture_with_schema(|_| {})
    }

    fn fixture_with_schema(edit: impl FnOnce(&mut crate::docdb_schema::Schema)) -> Document {
        let mut schema = crate::docdb_schema::decode(LIST_SCHEMA).unwrap();
        edit(&mut schema);
        fixture_from_schema(schema)
    }

    fn fixture_from_schema(schema: crate::docdb_schema::Schema) -> Document {
        // Generate real SyncHelper packets from the Little List document keys.
        let volume = Id::from_bytes([2; 16]);
        let log = EntryId::from_bytes([3; 15]).unwrap();
        let account = Id::from_bytes([4; 16]);
        let mut doc = Doc::new();
        let mut rng = TestRng(1);
        let mut sync = SyncHelper::default();
        let item_id = [0x20; 16];
        let mut links = [[0x10; 16]; ROWS + 1];
        links[ROWS] = item_id;
        // A hidden first row must not move the visible link onto another page.
        doc.mod_insert(b"StateRoot/0", 0, &[0x30; 16]);
        doc.mod_insert(b"StateRoot/0", 16, links.as_flattened());
        doc.mod_remove(b"StateRoot/0", 0, 16);
        let first = sync.query(&mut doc, &mut rng).unwrap();
        sync.confirm(true);
        // The linked item sorts onto the second tree page of anonymous records.
        for byte in 1..=ROWS as u8 {
            let mut key = b"Anon:Item/".to_vec();
            key.extend_from_slice(&[byte; 16]);
            key.push(b'/');
            doc.mod_set(&key, 0, &[1]);
        }
        let mut item_key = b"Anon:Item/".to_vec();
        item_key.extend_from_slice(&item_id);
        item_key.push(b'/');
        doc.mod_set(&item_key, 0, &[1]);
        item_key.push(b'0');
        doc.mod_replace_all(&item_key, b"Write release notes");
        let second = sync.query(&mut doc, &mut rng).unwrap();
        let mut pages = [Some(first), Some(second), None].into_iter().enumerate();
        document::replay(schema, |after| {
            let (index, packet) = pages.next().unwrap();
            if index != 0 {
                assert_eq!(
                    after.as_ref().unwrap().as_str(),
                    cursor(volume, log, index - 1).as_str()
                );
            }
            // Even the first page advertises only the then-visible cache.
            let entries = if let Some(packet) = packet {
                bloblog::append_entries(
                    account,
                    volume,
                    log,
                    Id::from_bytes([index as u8; 16]),
                    &[packet],
                )
                .unwrap()
            } else {
                Vec::new()
            };
            Ok(Some(Page { cursor: cursor(volume, log, index), entries, more: false }))
        })
        .unwrap()
    }

    fn cursor(volume: Id, entry: EntryId, position: usize) -> Cursor {
        Cursor::parse(&format!(
            "1/{volume}/{entry}/{}/{position}/{}",
            crate::identifier::encode(&[1; 8]),
            Id::from_bytes([1; 16]),
        ))
        .unwrap()
    }

    #[test]
    fn docdb_cached_import_requires_a_successful_last_page() {
        // One authorized page is enough offline only if the cache has no more pages.
        use crate::engine::tool_client::DataError;
        use playbit_api::abi::syscall::Error;
        let volume = Id::from_bytes([2; 16]);
        let log = EntryId::from_bytes([3; 15]).unwrap();
        let mut doc = Doc::new();
        doc.mod_set(b"root", 0, &[1]);
        let packet = SyncHelper::default().query(&mut doc, &mut TestRng(0)).unwrap();
        let entries = bloblog::append_entries(volume, volume, log, volume, &[packet]).unwrap();
        let page = Page { cursor: cursor(volume, log, 0), entries, more: false };
        for failure in [Error::AccessDenied, Error::Unavailable] {
            let result = document::replay(Vec::new(), |after| match after {
                None => Ok(Some(page.clone())),
                Some(_) => Err(DataError(failure).into()),
            });
            assert_eq!(result.err().unwrap().downcast_ref::<DataError>().unwrap().0, failure);
        }
        let cached =
            document::replay(Vec::new(), |after| Ok(after.is_none().then(|| page.clone())))
                .unwrap();
        assert!(cached.cached);
        assert_eq!(cached.entries, 1);
    }

    fn open_viewer(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::WindowHandle<Browser>, gpui::WindowHandle<Viewer>) {
        let (send, _requests, _) = worker_queue::channel();
        let window = cx.add_window(|_, cx| Browser::new(super::super::tests::volume(1), send, cx));
        // Keep the native file picker out of the synthetic UI. Import fixtures through the
        // same completion path as the worker once the launcher has opened the window.
        let busy = Arc::new(Cancellation::default());
        cx.update(|cx| cx.set_global(ImportSlot(Arc::downgrade(&busy))));
        window
            .update(cx, |browser, _, cx| {
                let mut details = super::super::tests::details(1, EntryAcl::Inherit);
                details.entry.info.protocol = Some(DatabaseProtocol::BlobLog);
                browser.selected = Some(details.entry.id);
                browser.details = Some(Arc::new(details));
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let launch = |cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |browser, window, cx| {
                    browser.controls["docdb-open"].read(cx).focus(window)
                })
                .unwrap();
            cx.simulate_keystrokes(window.into(), "space");
            cx.dispatch_key_up(window.into(), gpui::Keystroke::parse("space").unwrap());
            cx.run_until_parked();
            window.update(cx, |browser, _, _| browser.docdb_window.unwrap()).unwrap()
        };
        let viewer = launch(cx);
        assert_eq!(launch(cx), viewer);
        (window, viewer)
    }

    #[gpui::test]
    fn docdb_retry_and_catalog_changes_preserve_schema_choice(cx: &mut gpui::TestAppContext) {
        let (browser, viewer) = open_viewer(cx);
        let association = DocdbSchema {
            app: AppIdentity { publisher: Id::from_bytes([5; 16]), app_id: "example".into() },
            build: Some(crate::identifier::encode(&[3; 32])),
        };
        browser
            .update(cx, |browser, _, cx| browser.set_docdb_schema(Some(association.clone()), cx))
            .unwrap();
        viewer
            .update(cx, |viewer, _, cx| {
                assert!(viewer.active.is_none());
                assert!(viewer.error.as_ref().unwrap().contains("already in progress"));
                viewer.finish_docdb_import(Ok(Some(("manual.json".into(), fixture()))), cx);
            })
            .unwrap();
        browser.update(cx, |browser, _, cx| browser.set_docdb_schema(None, cx)).unwrap();
        viewer.update(cx, |viewer, _, _| assert!(viewer.document.is_some())).unwrap();
        browser
            .update(cx, |browser, _, cx| browser.set_docdb_schema(Some(association.clone()), cx))
            .unwrap();
        viewer
            .update(cx, |viewer, _, _| viewer.associated_schema = Some(association.clone()))
            .unwrap();
        browser
            .update(cx, |browser, _, cx| browser.set_docdb_schema(Some(association.clone()), cx))
            .unwrap();
        viewer.update(cx, |viewer, _, _| assert!(viewer.document.is_some())).unwrap();
        let updated =
            DocdbSchema { build: Some(crate::identifier::encode(&[4; 32])), ..association };
        browser.update(cx, |browser, _, cx| browser.set_docdb_schema(Some(updated), cx)).unwrap();
        cx.run_until_parked();
        assert!(viewer.update(cx, |_, _, _| ()).is_err());
    }

    #[gpui::test]
    fn docdb_build_changes_preserve_open_file_picker(cx: &mut gpui::TestAppContext) {
        let project = tempfile::tempdir().unwrap();
        let manifest = crate::package::Manifest::from_source(
            "app_id='example'\nname='Example'\nbuild_cmd='cargo build'\n",
        )
        .unwrap();
        std::fs::write(project.path().join(crate::package::VOLUME_INITIALIZERS_FILE), b"{}")
            .unwrap();
        std::fs::write(project.path().join("example.pbdoc-schema"), LIST_SCHEMA).unwrap();
        let package = manifest.bundle(project.path(), b"\0asm\x01\0\0\0".to_vec()).unwrap();
        let bundled =
            Arc::new(BundledSchemas { package, paths: vec!["example.pbdoc-schema".into()] });
        let association = DocdbSchema {
            app: AppIdentity { publisher: Id::from_bytes([5; 16]), app_id: "example".into() },
            build: Some(crate::identifier::encode(&[3; 32])),
        };
        let updated =
            DocdbSchema { build: Some(crate::identifier::encode(&[4; 32])), ..association.clone() };

        for from_bundled_list in [false, true] {
            let (browser, window) = open_viewer(cx);
            let active = Arc::new(Cancellation::default());
            browser
                .update(cx, |browser, _, cx| {
                    browser.set_docdb_schema(Some(association.clone()), cx)
                })
                .unwrap();
            window
                .update(cx, |viewer, _, cx| {
                    viewer.finish_docdb_import(
                        Ok(Some(("previous.pbdoc-schema".into(), fixture()))),
                        cx,
                    );
                    if from_bundled_list {
                        viewer.schema_page =
                            Some(SchemaPage { bundled: bundled.clone(), start: 0 });
                    } else {
                        viewer.associated_schema = Some(association.clone());
                    }
                    viewer.picking_schema_file = true;
                    viewer.active = Some(active.clone());
                })
                .unwrap();
            browser
                .update(cx, |browser, _, cx| {
                    browser.set_docdb_schema(Some(updated.clone()), cx);
                    assert_eq!(browser.docdb_window, Some(window));
                    cx.notify();
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |viewer, _, cx| {
                    assert!(viewer.is_current(cx));
                    assert!(viewer.picking_schema_file);
                    assert!(Arc::ptr_eq(viewer.active.as_ref().unwrap(), &active));
                    assert!(viewer.associated_schema.is_none());
                    assert!(viewer.schema_page.is_none());
                    assert_eq!(viewer.document.is_some(), from_bundled_list);
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn survey_filter_and_accessible_report_share_the_displayed_records(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::accesskit::{Role, SortDirection};

        cx.update(text_editor::install_keybindings);
        let (_browser, window) = open_viewer(cx);
        window
            .update(cx, |viewer, _, cx| {
                let survey = document::sample_survey(|_| {});
                viewer.finish_docdb_import(Ok(Some(("survey.pbdoc-schema".into(), survey))), cx);
                viewer.open_docdb_view(View::Records(1), cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();

        // Choose Search on the visible name-column control, then commit from the editor.
        let choose = window
            .update(cx, |v, _, cx| v.controls["report-filter-1"].read(cx).popup_for_test().2)
            .unwrap();
        cx.update(|cx| choose(1, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes(window.into(), "r i d g e enter");
        cx.run_until_parked();
        window.update(cx, |v, win, cx| v.controls["report-header-1"].read(cx).focus(win)).unwrap();
        cx.simulate_keystrokes(window.into(), "space");
        cx.dispatch_key_up(window.into(), gpui::Keystroke::parse("space").unwrap());
        cx.run_until_parked();
        window
            .update(cx, |_, win, _| {
                assert!(win.accessibility_error().is_none());
                let nodes: BTreeMap<_, _> = win.accessibility_nodes_for_test().collect();
                for node in nodes.values() {
                    assert!(node.children().iter().all(|id| nodes.contains_key(id)));
                }
                let table = nodes.values().find(|n| n.role() == Role::Table).unwrap();
                assert_eq!(table.children().len(), 3); // Headers and two matching stations.
                let headers = nodes[&table.children()[0]];
                let name_header = nodes[&headers.children()[1]];
                assert_eq!(name_header.sort_direction(), Some(SortDirection::Ascending));
                let row = nodes[&table.children()[2]];
                assert!(row.label().unwrap().contains("Ridge weather station"));
                let altitude = nodes[&row.children()[3]];
                assert_eq!(altitude.role(), Role::Cell);
                assert_eq!(altitude.value(), Some("-120"));
                assert_eq!(altitude.labelled_by(), &[headers.children()[3]]);
                let outline = nodes.values().find(|n| n.role() == Role::Tree).unwrap();
                let instrument = outline
                    .children()
                    .iter()
                    .map(|id| nodes[id])
                    .find(|n| n.label() == Some("Instrument"))
                    .unwrap();
                assert_eq!(instrument.role(), Role::TreeItem);
                assert_eq!(instrument.level(), Some(2));
                assert_eq!(instrument.row_index(), Some(2));
                assert_eq!(instrument.is_selected(), Some(true));
                assert_eq!(instrument.is_expanded(), Some(true));
            })
            .unwrap();
    }

    #[gpui::test]
    fn breadcrumbs_collapse_on_resize_without_losing_navigation(cx: &mut gpui::TestAppContext) {
        use crate::runtime::MenuEntry;
        use gpui::accesskit::Role;

        let (_browser, window) = open_viewer(cx);
        let visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let field = View::Value(1, Some(ROWS), 0);
        window
            .update(cx, |viewer, _, cx| {
                viewer.finish_docdb_import(Ok(Some(("schema.json".into(), fixture()))), cx);
                viewer.open_docdb_view(field, cx);
                cx.notify();
            })
            .unwrap();
        let has_control = |win: &Window, role, label| {
            win.accessibility_nodes_for_test()
                .any(|(_, node)| node.role() == role && node.label() == Some(label))
        };

        visual.simulate_resize(size(px(1440.), px(620.)));
        cx.run_until_parked();
        window
            .update(cx, |viewer, win, cx| {
                assert!(has_control(win, Role::Button, "Types"));
                assert!(!has_control(win, Role::ComboBox, "More breadcrumbs"));
                viewer.controls["docdb-crumb-0"].read(cx).focus(win);
            })
            .unwrap();

        visual.simulate_resize(size(px(480.), px(320.)));
        cx.run_until_parked();
        let (choose, root) = window
            .update(cx, |viewer, win, cx| {
                assert!(!has_control(win, Role::Button, "Types"));
                assert!(has_control(win, Role::ComboBox, "More breadcrumbs"));
                assert!(has_control(win, Role::Button, "text"));
                let overflow = viewer.controls["docdb-crumb-overflow"].read(cx);
                assert!(overflow.keyboard_focus_visible(win));
                let (items, _, choose) = overflow.popup_for_test();
                let Some(MenuEntry::Action { id, label, disabled: false, .. }) = items.first()
                else {
                    panic!("the overflow menu should start with an enabled root breadcrumb");
                };
                assert_eq!(label, "Types");
                (choose, *id)
            })
            .unwrap();

        visual.simulate_resize(size(px(1440.), px(620.)));
        cx.run_until_parked();
        window
            .update(cx, |viewer, win, cx| {
                assert!(has_control(win, Role::Button, "Types"));
                assert!(!has_control(win, Role::ComboBox, "More breadcrumbs"));
                assert!(viewer.controls["docdb-crumb-3"].read(cx).keyboard_focus_visible(win));
            })
            .unwrap();

        cx.update(|cx| choose(root, cx));
        cx.run_until_parked();
        window
            .update(cx, |viewer, _, cx| {
                assert_eq!(viewer.location.view, View::Types);
                viewer.back_docdb(cx);
                assert_eq!(viewer.location.view, field);
            })
            .unwrap();
        cx.update(|cx| choose(root, cx));
        window.update(cx, |viewer, _, _| assert_eq!(viewer.location.view, field)).unwrap();
    }

    #[gpui::test]
    fn wide_report_pages_keep_records_accessible_when_the_viewport_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::accesskit::Role;
        let (_browser, window) = open_viewer(cx);
        let visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(4800.), px(700.)));
        window
            .update(cx, |viewer, _, cx| {
                let doc = fixture_with_schema(|schema| {
                    for number in 0..26 {
                        schema[1].fields.push(crate::docdb_schema::Field {
                            key: format!("reading{number}"),
                            kind: crate::docdb_schema::FieldKind::U8,
                            extra: BTreeMap::new(),
                        });
                    }
                });
                viewer.finish_docdb_import(Ok(Some(("wide.json".into(), doc))), cx);
                viewer.open_docdb_view(View::Records(1), cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let page_size = window
            .update(cx, |v, win, cx| {
                assert!(win.accessibility_error().is_none());
                let (_, table) = win
                    .accessibility_nodes_for_test()
                    .find(|(_, n)| n.role() == Role::Table)
                    .unwrap();
                let rows = table.children().len() - 1;
                assert!((1..ROWS).contains(&rows));
                v.controls["docdb-next-page"].read(cx).focus(win);
                rows
            })
            .unwrap();
        cx.simulate_keystrokes(window.into(), "space");
        cx.dispatch_key_up(window.into(), gpui::Keystroke::parse("space").unwrap());
        visual.simulate_resize(gpui::size(px(900.), px(700.)));
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| {
                assert_eq!(v.location.list_start, page_size);
                v.report.bars.read(cx).handle().set_offset(gpui::point(px(-450.), px(0.)));
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |v, win, cx| {
                assert!(win.accessibility_error().is_none());
                let nodes: BTreeMap<_, _> = win.accessibility_nodes_for_test().collect();
                let table = nodes.values().find(|n| n.role() == Role::Table).unwrap();
                assert_eq!(nodes[&table.children()[1]].row_index(), Some(page_size + 1));
                let scroll = v.report.bars.read(cx).handle();
                assert!(scroll.offset().x < px(0.));
                assert!(table.clips_children());
                assert!(table.bounds().unwrap().x0 >= scroll.bounds().left().to_f64());
            })
            .unwrap();
    }

    #[gpui::test]
    fn history_restores_a_scrolled_report_after_its_query_is_rebuilt(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_browser, window) = open_viewer(cx);
        let visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(320.)));
        window
            .update(cx, |v, _, cx| {
                v.finish_docdb_import(Ok(Some(("schema.json".into(), fixture()))), cx);
                v.open_docdb_view(View::Records(1), cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let sort = |button: &str, cx: &mut gpui::TestAppContext| {
            window.update(cx, |v, window, cx| v.controls[button].read(cx).focus(window)).unwrap();
            cx.simulate_keystrokes(window.into(), "space");
            cx.dispatch_key_up(window.into(), gpui::Keystroke::parse("space").unwrap());
            cx.run_until_parked();
        };
        sort("report-header-0", cx);
        let offset = gpui::point(px(0.), px(-70.));
        window
            .update(cx, |v, _, cx| {
                let scroll = v.scroll.read(cx).handle();
                assert!(scroll.max_offset().height >= -offset.y);
                scroll.set_offset(offset);
                v.open_docdb_view(View::Types, cx);
                v.open_docdb_view(View::Records(1), cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        sort("report-header-1", cx);
        window
            .update(cx, |v, _, cx| {
                v.jump_history(true, 2, cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |v, _, cx| assert_eq!(v.scroll.read(cx).handle().offset(), offset))
            .unwrap();
    }

    #[gpui::test]
    fn docdb_window_browses_records_and_closes_on_access_loss(cx: &mut gpui::TestAppContext) {
        let document = fixture();
        assert_eq!(document.entries, 2);
        assert!(!document.cached);
        assert_eq!(document.record_count(1), ROWS + 1);
        let id = document.record_id(1, ROWS);
        assert_eq!(id, Some([0x20; 16]));
        assert_eq!(document.scalar(1, id, 1).as_deref(), Some("1"));
        assert_eq!(document.links(0, None, 0).unwrap()[ROWS], [0x20; 16]);

        let (browser_window, window) = open_viewer(cx);
        window
            .update(cx, |viewer, _, cx| {
                viewer.finish_docdb_import(Ok(Some(("schema.json".into(), document))), cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let root_row = visual.update(|window, _| {
            let bounds = window
                .accessibility_nodes_for_test()
                .find(|(_, node)| {
                    node.label() == Some("StateRoot") && node.is_selected() == Some(false)
                })
                .unwrap()
                .1
                .bounds()
                .unwrap();
            gpui::point(
                px(((bounds.x0 + bounds.x1) / 2.) as f32),
                px(((bounds.y0 + bounds.y1) / 2.) as f32),
            )
        });
        visual.simulate_click(root_row, Default::default());
        window
            .update(cx, |viewer, window, cx| {
                assert_eq!(viewer.location.view, View::Fields(0, None));
                assert!(
                    window
                        .accessibility_nodes_for_test()
                        .any(|(_, n)| n.label() == Some("Expand StateRoot"))
                );
                viewer.open_docdb_view(View::Value(0, None, 0), cx);
                cx.notify();
            })
            .unwrap();
        for (width, height) in [(480., 320.), (900., 620.)] {
            cx.simulate_window_resize(window.into(), gpui::size(px(width), px(height)));
            cx.run_until_parked();
            window
                .update(cx, |viewer, window, cx| {
                    let viewport = viewer.scroll.read(cx).handle().bounds();
                    // The native vertical scrollbar can reserve a trailing gutter.
                    assert!(
                        viewport.left() >= px(145.)
                            && viewport.size.width >= px(width * 0.6)
                            && viewport.right() <= px(width)
                    );
                    assert!(viewport.top() > px(0.) && viewport.bottom() <= px(height));
                    assert!(
                        window
                            .accessibility_nodes_for_test()
                            .any(|(_, node)| node.value() == Some("Record unavailable"))
                    );
                })
                .unwrap();
        }
        let at = |x| gpui::point(px(x), px(180.));
        let left = gpui::MouseButton::Left;
        visual.simulate_mouse_down(at(270.), left, Default::default());
        visual.simulate_mouse_move(at(350.), left, Default::default());
        visual.simulate_mouse_move(at(430.), left, Default::default());
        visual.simulate_mouse_up(at(430.), left, Default::default());
        visual.simulate_mouse_move(at(550.), None, Default::default());
        for (width, expected) in [(900., 430.), (480., 250.), (900., 430.)] {
            visual.simulate_resize(gpui::size(px(width), px(620.)));
            visual.run_until_parked();
            window
                .update(cx, |viewer, _, cx| {
                    assert_eq!(viewer.scroll.read(cx).handle().bounds().left(), px(expected));
                    assert_eq!(viewer.location.view, View::Value(0, None, 0));
                })
                .unwrap();
        }
        let press = |key: &str, cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |viewer, window, cx| viewer.controls[key].read(cx).focus(window))
                .unwrap();
            cx.simulate_keystrokes(window.into(), "space");
            cx.dispatch_key_up(window.into(), gpui::Keystroke::parse("space").unwrap());
            cx.run_until_parked();
        };
        press("docdb-next-page", cx);
        press("docdb-link-0", cx);
        window
            .update(cx, |viewer, window, _| {
                assert_eq!(viewer.location.view, View::Fields(1, Some(ROWS)));
                assert!(viewer.tree.has_previous_page(View::Records(1)));
                for label in ["Collapse StateRoot", "Collapse Item"] {
                    assert!(
                        window
                            .accessibility_nodes_for_test()
                            .any(|(_, n)| n.label() == Some(label))
                    );
                }
                assert!(
                    window
                        .accessibility_nodes_for_test()
                        .any(|(_, n)| n.value() == Some("Write release notes"))
                );
            })
            .unwrap();
        press("docdb-back", cx);
        window
            .update(cx, |viewer, _, _| {
                assert!(viewer.location.view == View::Value(0, None, 0));
                assert_eq!(viewer.location.list_start, ROWS);
            })
            .unwrap();
        press("docdb-forward", cx);
        window
            .update(cx, |viewer, _, cx| {
                viewer.jump_history(true, 2, cx);
                assert_eq!(viewer.location.view, View::Fields(0, None));
                assert_eq!(viewer.forward.last().unwrap().list_start, ROWS);
                viewer.jump_history(false, 2, cx);
                assert_eq!(viewer.location.view, View::Fields(1, Some(ROWS)));
                assert_eq!(viewer.back.last().unwrap().list_start, ROWS);
            })
            .unwrap();
        let arrows = |keys, cx: &mut gpui::TestAppContext| {
            window.update(cx, |viewer, window, _| viewer.tree.focus.focus(window)).unwrap();
            cx.simulate_keystrokes(window.into(), keys);
            cx.run_until_parked();
        };
        arrows("right", cx);
        window
            .update(cx, |viewer, _, _| {
                assert_eq!(viewer.location.view, View::Value(1, Some(ROWS), 0))
            })
            .unwrap();
        arrows("left", cx);
        window
            .update(cx, |viewer, window, _| {
                assert_eq!(viewer.location.view, View::Fields(1, Some(ROWS)));
                assert!(
                    window
                        .accessibility_nodes_for_test()
                        .any(|(_, node)| node.value() == Some("1"))
                );
            })
            .unwrap();
        browser_window
            .update(cx, |browser, _, cx| {
                let mut denied = (**browser.details.as_ref().unwrap()).clone();
                denied.readable = false;
                browser.receive_details(denied, cx);
                assert!(browser.docdb_window.is_none());
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        assert!(window.update(cx, |_, _, _| ()).is_err());
        browser_window
            .update(cx, |browser, _, _| {
                assert!(!browser.rendered_controls.contains("docdb-open"));
            })
            .unwrap();
    }
}
