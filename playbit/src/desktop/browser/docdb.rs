//! Read-only DocDB inspection for the selected append log.
mod document;

use super::{read::Cancellation, *};
use crate::{
    desktop::worker_queue::Gate,
    engine::tool_client::DataContext,
    package::AppIdentity,
    runtime::host::{DataCall, DataOperation, DataResult},
    store::volume_index::EntryAddress,
    ui::desktop::zoom::length as ui,
};
use document::{Document, ROWS, RecordId, RecordLink, ValueCursor, ValuePart};
use std::{
    path::{Path, PathBuf},
    sync::Weak,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    address: EntryAddress,
    session: Option<[u8; 32]>,
    epoch: u64,
}

const BACK_DEPTH: usize = 32;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum View {
    #[default]
    Types,
    Records(usize),
    Fields(usize, Option<RecordId>),
    Value(usize, Option<RecordId>, usize),
}

#[derive(Default)]
struct Location {
    view: View,
    page: usize,
    value_pages: Vec<ValueCursor>,
    scroll: gpui::Point<gpui::Pixels>,
}

#[derive(Default)]
pub(super) struct Inspector {
    active: Option<Arc<Cancellation>>,
    target: Option<Target>,
    document: Option<Arc<Document>>,
    schema_name: String,
    importing: bool,
    project_schema: bool,
    error: Option<String>,
    location: Location,
    back: Vec<Location>,
}

impl Drop for Inspector {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.cancel();
        }
    }
}

#[derive(Default)]
struct ImportSlot(Weak<Cancellation>);
impl gpui::Global for ImportSlot {}

impl Inspector {
    pub(super) fn new(cx: &mut Context<Browser>) -> Self {
        cx.on_release(|browser, cx| browser.docdb.discard_document(cx)).detach();
        Self::default()
    }

    fn discard_document(&mut self, cx: &App) {
        if let Some(document) = self.document.take() {
            cx.background_executor().spawn(async move { drop(document) }).detach();
        }
    }
}

impl Browser {
    pub(super) fn clear_docdb(&mut self, cx: &App) {
        self.docdb.discard_document(cx);
        self.docdb = Inspector::default();
    }

    pub(in crate::desktop) fn set_docdb_app(&mut self, app: Option<AppIdentity>, cx: &App) {
        if self.docdb_app != app && self.docdb.project_schema {
            self.clear_docdb(cx);
        }
        self.docdb_app = app;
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

    fn choose_docdb_schema(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.docdb_target() else { return };
        if self.docdb.target != Some(target) {
            self.clear_docdb(cx);
        }
        if cx.default_global::<ImportSlot>().0.upgrade().is_some() {
            cx.emit(Notice("A DocDB import is already in progress.".into()));
            return;
        }

        let active = Arc::new(Cancellation::default());
        cx.global_mut::<ImportSlot>().0 = Arc::downgrade(&active);
        let app = if self.docdb.document.is_none() && self.docdb.error.is_none() {
            self.docdb_app.clone()
        } else {
            None
        };
        self.docdb.active = Some(active.clone());
        self.docdb.target = Some(target);
        self.docdb.error = None;
        let executor = cx.background_executor().clone();
        let gate = self.send.gate();
        let profile = crate::engine::profile_path();
        cx.spawn(async move |owner, cx| {
            let project = match app.clone() {
                Some(app) => {
                    let profile = profile.clone();
                    executor.spawn(async move { project_schema(&profile, &app) }).await
                }
                None => None,
            };
            let from_project = project.is_some();
            let current = |browser: &Browser| {
                browser.docdb_target() == Some(target)
                    && (!from_project || browser.docdb_app == app)
                    && browser.docdb.active.as_ref().is_some_and(|job| Arc::ptr_eq(job, &active))
            };
            let path = if let Some(path) = project {
                Ok(Some(path))
            } else {
                let picker = owner.update(cx, |browser, cx| {
                    current(browser).then(|| {
                        cx.prompt_for_paths(gpui::PathPromptOptions {
                            files: true,
                            directories: false,
                            multiple: false,
                            prompt: Some("Choose DocDB Schema".into()),
                        })
                    })
                });
                match picker {
                    Ok(Some(paths)) => match paths.await {
                        Ok(Ok(paths)) => Ok(paths.and_then(|paths| paths.into_iter().next())),
                        _ => Err("Could not choose a schema file.".into()),
                    },
                    _ => Ok(None),
                }
            };
            let result = match path {
                Ok(Some(path)) => {
                    let started = owner.update(cx, |browser, cx| {
                        if !current(browser) {
                            return false;
                        }
                        browser.docdb.project_schema = from_project;
                        browser.docdb.importing = true;
                        browser.docdb.discard_document(cx);
                        cx.notify();
                        true
                    });
                    if matches!(started, Ok(true)) {
                        let read = active.clone();
                        executor
                            .spawn(async move {
                                let document =
                                    load_document(&path, &profile, target, &gate, &read)?;
                                Ok(Some((path, document)))
                            })
                            .await
                    } else {
                        Ok(None)
                    }
                }
                result => result.map(|_| None),
            };
            let mut result = Some(result);
            let _ = owner.update(cx, |browser, cx| {
                if browser.docdb.active.as_ref().is_some_and(|job| Arc::ptr_eq(job, &active)) {
                    let install = current(browser);
                    browser.docdb.active = None;
                    browser.docdb.importing = false;
                    if install && let Some(result) = result.take() {
                        browser.finish_docdb_import(result, cx);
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
        result: crate::engine::Result<Option<(PathBuf, Document)>>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Some((path, document))) => {
                self.docdb.schema_name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.docdb.document = Some(Arc::new(document));
                self.docdb.back.clear();
                self.docdb.location = Location::default();
                self.docdb_scroll_to_top(cx);
            }
            Ok(None) => {}
            Err(error) => {
                let mut message = error.to_string();
                if message.len() > 320 {
                    message.truncate(message.floor_char_boundary(320));
                    message.push('…');
                }
                self.docdb.error = Some(message);
            }
        }
    }

    fn docdb_scroll_to_top(&self, cx: &Context<Self>) {
        self.scrolling.details.read(cx).handle().set_offset(gpui::point(px(0.), px(0.)));
    }

    fn open_docdb_view(&mut self, view: View, cx: &mut Context<Self>) {
        if self.docdb.document.is_none()
            || self.docdb.target != self.docdb_target()
            || self.docdb.location.view == view
        {
            return;
        }
        if self.docdb.back.len() == BACK_DEPTH {
            // Always leave a route back to the schema's type list.
            self.docdb.back.remove(1);
        }
        let mut previous =
            std::mem::replace(&mut self.docdb.location, Location { view, ..Default::default() });
        previous.scroll = self.scrolling.details.read(cx).handle().offset();
        self.docdb.back.push(previous);
        self.docdb_scroll_to_top(cx);
    }

    fn back_docdb(&mut self, cx: &mut Context<Self>) {
        if let Some(location) = self.docdb.back.pop() {
            self.scrolling.details.read(cx).handle().set_offset(location.scroll);
            self.docdb.location = location;
        }
    }

    pub(super) fn docdb_panel(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let Some(target) = self.docdb_target() else { return div() };
        let current = self.docdb.target == Some(target);
        let document = current.then(|| self.docdb.document.clone()).flatten();
        let button = self.button(
            "docdb-choose-schema",
            if document.is_some() || current && self.docdb.error.is_some() {
                "Choose Schema…"
            } else {
                "Inspect DocDB…"
            },
            self.docdb.active.is_some(),
            Self::choose_docdb_schema,
            cx,
        );
        let mut toolbar = div().flex().items_center().gap(ui(8.)).child(button);
        if document.is_some() {
            toolbar = toolbar.child(
                self.text("docdb-schema-name", self.docdb.schema_name.clone(), cx)
                    .min_w_0()
                    .truncate(),
            );
        }
        let mut panel = div().flex().flex_col().gap(ui(10.)).child(toolbar);
        if current && let Some(error) = self.docdb.error.clone() {
            panel = panel.child(self.text("docdb-import-error", error, cx));
        }
        if current && self.docdb.importing {
            return panel.child(self.text("docdb-importing", "Importing DocDB history…", cx));
        }
        let Some(document) = document else { return panel };
        if document.cached {
            panel = panel.child(self.text(
                "docdb-cached",
                if document.entries == 0 {
                    "No entries cached on this device. Connect to check the log."
                } else {
                    "Showing cached data. Connect to check for more entries."
                },
                cx,
            ));
        }
        let view = self.docdb.location.view;
        if !self.docdb.back.is_empty() {
            let back = self.button("docdb-up", "Back", false, Self::back_docdb, cx);
            panel = panel.child(div().flex().child(back));
        }
        panel.child(self.docdb_content(&document, view, cx))
    }

    fn docdb_content(
        &mut self,
        document: &Document,
        view: View,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        use crate::docdb_schema::Mode;
        let mut body = div().flex().flex_col().gap(ui(8.));
        let heading = match view {
            View::Types => "Types".into(),
            View::Records(index) | View::Fields(index, None) => document.schema[index].name.clone(),
            View::Fields(index, Some(id)) => {
                format!("{} · {}", document.schema[index].name, crate::identifier::encode(&id))
            }
            View::Value(index, _, field) => document.schema[index].fields[field].key.clone(),
        };
        body = body
            .child(self.text("docdb-heading", heading, cx).font_weight(gpui::FontWeight::SEMIBOLD));
        if let View::Value(index, id, field) = view {
            return body.child(self.docdb_value(document, index, id, field, cx));
        }

        let count = match view {
            View::Types => document.schema.len(),
            View::Records(index) => document.record_count(index),
            View::Fields(index, _) => document.schema[index].fields.len(),
            View::Value(..) => 0,
        };
        if matches!(view, View::Types) && document.entries == 0 && !document.cached {
            body = body.child(self.text("docdb-empty-log", "The append log is empty.", cx));
        }
        if count == 0 {
            let message = match view {
                View::Types => "The schema declares no types.",
                View::Records(_) => "No records",
                _ => "No fields",
            };
            return body.child(self.text("docdb-empty", message, cx));
        }

        let start = self.docdb.location.page * ROWS;
        for row in start..(start + ROWS).min(count) {
            let key = format!("docdb-row-{}", row - start);
            let content = match view {
                View::Types => {
                    let declaration = &document.schema[row];
                    let (next, label) = match declaration.mode {
                        Mode::Root => (View::Fields(row, None), "Root".to_string()),
                        Mode::Table => {
                            (View::Records(row), format!("Table · {}", document.record_count(row)))
                        }
                        Mode::Anon => (
                            View::Records(row),
                            format!("Anonymous · {}", document.record_count(row)),
                        ),
                    };
                    self.docdb_row(&key, &declaration.name, label, Some(next), cx)
                }
                View::Records(index) => {
                    let Some(id) = document.record_id(index, row) else { continue };
                    self.docdb_row(
                        &key,
                        &crate::identifier::encode(&id),
                        String::new(),
                        Some(View::Fields(index, Some(id))),
                        cx,
                    )
                }
                View::Fields(index, id) => {
                    let field = &document.schema[index].fields[row];
                    let scalar = document.scalar(index, id, row);
                    let next = scalar.is_none().then_some(View::Value(index, id, row));
                    let value = scalar.unwrap_or_else(|| {
                        use crate::docdb_schema::FieldKind::*;
                        match field.kind {
                            Bytes => "Bytes",
                            Utf8String => "Text",
                            RichTextDocument => "Rich text",
                            ListOfLinks => "Links",
                            _ => "Integer list",
                        }
                        .into()
                    });
                    self.docdb_row(&key, &field.key, value, next, cx)
                }
                View::Value(..) => break,
            };
            body = body.child(content);
        }
        body.child(self.docdb_list_pager(count, cx))
    }

    fn docdb_list_pager(&mut self, count: usize, cx: &mut Context<Self>) -> gpui::Div {
        let page = self.docdb.location.page;
        let start = page * ROWS;
        self.docdb_pager(
            format!("{}–{} of {count}", start + 1, (start + ROWS).min(count)),
            start > 0,
            start + ROWS < count,
            move |browser, _| browser.docdb.location.page = page.saturating_sub(1),
            move |browser, _| browser.docdb.location.page = page + 1,
            cx,
        )
    }

    fn docdb_row(
        &mut self,
        key: &str,
        name: &str,
        detail: String,
        next: Option<View>,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let name = if let Some(next) = next {
            self.button(key, name, false, move |browser, cx| browser.open_docdb_view(next, cx), cx)
                .into_any_element()
        } else {
            self.text(key, name.to_owned(), cx).into_any_element()
        };
        div()
            .flex()
            .items_center()
            .gap(ui(12.))
            .border_b_1()
            .border_color(super::super::theme::column_divider_color())
            .min_h(ui(32.))
            .pb(ui(4.))
            .child(div().flex_1().min_w_0().child(name))
            .child(self.text(&format!("{key}-value"), detail, cx))
    }

    fn docdb_value(
        &mut self,
        document: &Document,
        index: usize,
        id: Option<RecordId>,
        field: usize,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if document.schema[index].fields[field].kind == crate::docdb_schema::FieldKind::ListOfLinks
        {
            return match document.links(index, id, field) {
                Ok(links) => self.docdb_links(document, links, cx),
                Err(error) => self.text("docdb-value-error", error.to_string(), cx),
            };
        }
        let cursor = self.docdb.location.value_pages.last().copied().unwrap_or_default();
        let (value, next) = match document.value(index, id, field, cursor) {
            Ok(value) => value,
            Err(error) => return self.text("docdb-value-error", error.to_string(), cx),
        };
        let mut body = div().flex().flex_col().gap(ui(10.));
        if value.is_empty() {
            body = body.child(self.text("docdb-value", "Empty", cx));
        }
        for (index, part) in value.into_iter().enumerate() {
            let key = format!("docdb-value-{index}");
            let row = match part {
                ValuePart::Text(text) => {
                    self.text(&key, text, cx).font_family("Menlo").text_size(ui(12.))
                }
                ValuePart::Link(id) => self.docdb_link(document, id, &key, cx),
            };
            body = body.child(row);
        }
        let pages = self.docdb.location.value_pages.len();
        let pager = self.docdb_pager(
            format!("Page {}", pages + 1),
            pages > 0,
            next.is_some(),
            |browser, _| {
                browser.docdb.location.value_pages.pop();
            },
            move |browser, _| {
                if let Some(next) = next
                    && browser
                        .docdb
                        .location
                        .value_pages
                        .last()
                        .is_none_or(|page| page.offset < next.offset)
                {
                    browser.docdb.location.value_pages.push(next);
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
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if links.is_empty() {
            return self.text("docdb-value", "Empty", cx);
        }
        let start = self.docdb.location.page * ROWS;
        let mut body = div().flex().flex_col().gap(ui(8.));
        for (row, id) in links.iter().skip(start).take(ROWS).copied().enumerate() {
            body = body.child(self.docdb_link(document, id, &format!("docdb-link-{row}"), cx));
        }
        body.child(self.docdb_list_pager(links.len(), cx))
    }

    fn docdb_link(
        &mut self,
        document: &Document,
        id: RecordId,
        key: &str,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (detail, target) = match document.record_link(id) {
            RecordLink::Record(index) => {
                (document.schema[index].name.as_str(), Some(View::Fields(index, Some(id))))
            }
            RecordLink::Missing => ("Record unavailable", None),
            RecordLink::Ambiguous => ("Multiple matching record types", None),
        };
        self.docdb_row(key, &crate::identifier::encode(&id), detail.into(), target, cx)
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
            move |browser, cx| {
                go_back(browser, cx);
                browser.docdb_scroll_to_top(cx);
            },
            cx,
        );
        let next = self.button(
            "docdb-next-page",
            "Next",
            !next,
            move |browser, cx| {
                go_forward(browser, cx);
                browser.docdb_scroll_to_top(cx);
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

fn load_document(
    path: &Path,
    profile: &Path,
    target: Target,
    gate: &Gate,
    read: &Cancellation,
) -> crate::engine::Result<Document> {
    read.check(gate, target.epoch)?;
    let schema = crate::docdb_schema::read_for_inspection(path)
        .map_err(|error| format!("Could not open schema. {error}"))?;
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
            _ => Err("Unexpected append log reply.".into()),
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
        // Use the same schema as Little List and generate real SyncHelper packets.
        let schema = crate::docdb_schema::decode(include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../guests/little-list/src/schema.pbdoc-schema"
        )))
        .unwrap();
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

    #[gpui::test]
    fn docdb_retry_and_catalog_changes_preserve_schema_choice(cx: &mut gpui::TestAppContext) {
        // Exercise a busy first attempt, then change the catalog after manual and project imports.
        let (send, _requests, _) = worker_queue::channel();
        let window = cx.add_window(|_, cx| Browser::new(super::super::tests::volume(1), send, cx));
        window
            .update(cx, |browser, _, cx| {
                let app =
                    AppIdentity { publisher: Id::from_bytes([5; 16]), app_id: "example".into() };
                let mut details = super::super::tests::details(1, EntryAcl::Inherit);
                details.entry.info.protocol = Some(DatabaseProtocol::BlobLog);
                browser.selected = Some(details.entry.id);
                browser.details = Some(Arc::new(details));
                browser.set_docdb_app(Some(app.clone()), cx);
                let busy = Arc::new(Cancellation::default());
                cx.set_global(ImportSlot(Arc::downgrade(&busy)));
                browser.choose_docdb_schema(cx);
                assert!(browser.docdb.error.is_none());
                assert!(browser.docdb.active.is_none());
                assert_eq!(browser.docdb_app.as_ref(), Some(&app));

                browser.finish_docdb_import(Ok(Some(("manual.json".into(), fixture()))), cx);
                browser.set_docdb_app(None, cx);
                assert!(browser.docdb.document.is_some());
                browser.set_docdb_app(Some(app.clone()), cx);
                browser.docdb.project_schema = true;
                browser.set_docdb_app(Some(app), cx);
                assert!(browser.docdb.document.is_some());
                browser.set_docdb_app(None, cx);
                assert!(browser.docdb.document.is_none());
            })
            .unwrap();
    }

    #[gpui::test]
    fn docdb_browser_renders_imported_fields_and_clears_them_on_access_loss(
        cx: &mut gpui::TestAppContext,
    ) {
        let document = fixture();
        assert_eq!(document.entries, 2);
        assert!(!document.cached);
        assert_eq!(document.record_count(1), 1);
        let id = document.record_id(1, 0);
        assert_eq!(id, Some([0x20; 16]));
        assert_eq!(document.scalar(1, id, 1).as_deref(), Some("1"));
        assert_eq!(document.links(0, None, 0).unwrap()[ROWS], [0x20; 16]);

        let (send, _requests, _) = worker_queue::channel();
        let window = cx.add_window(|window, cx| {
            window.activate_window();
            Browser::new(super::super::tests::volume(1), send, cx)
        });
        cx.simulate_window_resize(window.into(), gpui::size(px(940.), px(680.)));
        window
            .update(cx, |browser, _, cx| {
                let mut current = super::super::tests::details(1, EntryAcl::Inherit);
                current.entry.info.protocol = Some(DatabaseProtocol::BlobLog);
                browser.selected = Some(current.entry.id);
                browser.details = Some(Arc::new(current));
                browser.docdb.target = browser.docdb_target();
                browser.finish_docdb_import(Ok(Some(("schema.json".into(), document))), cx);
                browser.open_docdb_view(View::Fields(0, None), cx);
                browser.open_docdb_view(View::Value(0, None, 0), cx);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |browser, window, _| {
                assert!(!browser.rendered_controls.contains("docdb-link-0"));
                assert!(
                    window
                        .accessibility_nodes_for_test()
                        .any(|(_, node)| { node.value() == Some("Record unavailable") })
                );
            })
            .unwrap();
        let press = |key, cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |browser, window, cx| browser.controls[key].read(cx).focus(window))
                .unwrap();
            cx.simulate_keystrokes(window.into(), "space");
            cx.dispatch_key_up(window.into(), gpui::Keystroke::parse("space").unwrap());
            cx.run_until_parked();
        };
        press("docdb-next-page", cx);
        press("docdb-link-0", cx);
        window
            .update(cx, |browser, _, _| {
                assert!(browser.docdb.location.view == View::Fields(1, id));
            })
            .unwrap();
        press("docdb-up", cx);
        window
            .update(cx, |browser, _, _| {
                assert!(browser.docdb.location.view == View::Value(0, None, 0));
                assert_eq!(browser.docdb.location.page, 1);
            })
            .unwrap();
        press("docdb-link-0", cx);
        press("docdb-row-0", cx);
        window
            .update(cx, |browser, window, cx| {
                assert!(
                    window
                        .accessibility_nodes_for_test()
                        .any(|(_, node)| node.value() == Some("Write release notes"))
                );
                let mut denied = (**browser.details.as_ref().unwrap()).clone();
                denied.readable = false;
                browser.receive_details(denied, cx);
                assert!(browser.docdb.document.is_none());
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |browser, window, _| {
                assert!(
                    !window
                        .accessibility_nodes_for_test()
                        .any(|(_, node)| node.value() == Some("Write release notes"))
                );
                assert!(!browser.rendered_controls.contains("docdb-choose-schema"));
            })
            .unwrap();
    }
}
