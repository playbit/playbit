//! Interpret DocDB keys and field positions using the schema generator's layout.
use crate::{
    docdb_schema::{FieldKind, Mode, Schema},
    engine::Result,
    store::bloblog::{Cursor, Page},
};
use playbit_api::docdb::{self, Doc, HistoryImport};
use std::collections::HashMap;

pub(super) const ROWS: usize = 12;
const TEXT_BYTES: usize = 512;
const BINARY_BYTES: usize = 128;
const MAX_IMPORT_PAGES: usize = 32_768;
const AMBIGUOUS_TYPE: usize = usize::MAX;

pub(super) type RecordId = [u8; 16];

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RecordLink {
    Record { declaration: usize, row: usize },
    Missing,
    Ambiguous,
}

pub(super) enum ValuePart {
    Text(String),
    Link(RecordId),
}

#[derive(Clone, Copy, Default)]
pub(super) struct ValueCursor {
    pub offset: usize,
    continuation: bool,
}

pub(super) struct Document {
    pub schema: Schema,
    doc: Doc,
    types: Vec<RecordType>,
    records_by_id: Vec<(RecordId, usize, usize)>,
    pub entries: usize,
    pub cached: bool,
}

struct RecordType {
    prefix: Vec<u8>,
    fields: Vec<Field>,
    anonymous_ids: Vec<RecordId>,
    first_text: Option<usize>,
    tree_fields: Vec<usize>,
}

struct Field {
    position: usize,
    kind: FieldKind,
}

pub(super) fn replay(
    schema: Schema,
    mut read: impl FnMut(Option<Cursor>) -> Result<Option<Page>>,
) -> Result<Document> {
    let mut import = HistoryImport::default();
    let mut cursor: Option<Cursor> = None;
    let mut entries = 0;
    for _ in 0..MAX_IMPORT_PAGES {
        let Some(page) = read(cursor.clone())? else {
            return Ok(Document::new(schema, import.finish()?, entries, true));
        };
        // A nonempty page with 'more' false can be the end of the *local*
        // cache. Read from its cursor once more to reach the hosted tail.
        if page.entries.is_empty() && !page.more {
            return Ok(Document::new(schema, import.finish()?, entries, false));
        }
        if page.entries.is_empty() || cursor.as_ref() == Some(&page.cursor) {
            return Err("The log cursor did not advance.".into());
        }
        for entry in page.entries {
            entries += 1;
            import.push(&entry.data).map_err(|error| format!("Log entry {}: {error}", entry.id))?;
        }
        cursor = Some(page.cursor);
    }
    Err("DocDB import is too large.".into())
}

impl Document {
    fn new(schema: Schema, doc: Doc, entries: usize, cached: bool) -> Self {
        let types = schema
            .iter()
            .map(|declaration| {
                let namespace = match declaration.mode {
                    Mode::Root => "",
                    Mode::Table => "Table:",
                    Mode::Anon => "Anon:",
                };
                let mut offset = 0;
                let mut secondary = 0;
                let mut tree_fields = Vec::new();
                let fields = declaration
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(index, field)| {
                        let kind = field.kind;
                        let position = if kind.is_scalar() {
                            let current = offset;
                            offset += width(kind);
                            current
                        } else {
                            tree_fields.push(index);
                            let current = secondary;
                            secondary += 1;
                            current
                        };
                        Field { position, kind }
                    })
                    .collect();
                RecordType {
                    prefix: format!("{namespace}{}/", declaration.name).into_bytes(),
                    first_text: declaration
                        .fields
                        .iter()
                        .position(|f| f.kind == FieldKind::Utf8String),
                    fields,
                    anonymous_ids: Vec::new(),
                    tree_fields,
                }
            })
            .collect::<Vec<_>>();
        let mut document = Self { schema, doc, types, records_by_id: Vec::new(), entries, cached };
        document.index_anonymous_records();
        document.index_record_links();
        document
    }

    fn index_record_links(&mut self) {
        // Each backing list and anonymous namespace contributes at most once,
        // even if the supplied schema repeats a declaration.
        let mut prefixes = HashMap::new();
        for (index, record_type) in self.types.iter().enumerate() {
            if self.schema[index].mode != Mode::Root {
                prefixes
                    .entry(record_type.prefix.as_slice())
                    .and_modify(|entry| *entry = (index, AMBIGUOUS_TYPE))
                    .or_insert((index, index));
            }
        }
        for (prefix, (index, target)) in prefixes {
            let ids = if self.schema[index].mode == Mode::Table {
                self.doc.get_data(prefix).as_chunks::<16>().0
            } else {
                &self.types[index].anonymous_ids
            };
            self.records_by_id.extend(ids.iter().enumerate().map(|(row, id)| (*id, target, row)));
        }
        self.records_by_id.sort_unstable();
        // A repeated table member links to its first row.
        self.records_by_id.dedup_by_key(|(id, declaration, _)| (*id, *declaration));
    }

    pub fn record_link(&self, id: RecordId) -> RecordLink {
        let offset = self.records_by_id.partition_point(|(candidate, _, _)| *candidate < id);
        match self.records_by_id.get(offset..) {
            Some([(first, _, _), (second, _, _), ..]) if *first == id && *second == id => {
                RecordLink::Ambiguous
            }
            Some([(candidate, AMBIGUOUS_TYPE, _), ..]) if *candidate == id => RecordLink::Ambiguous,
            Some([(candidate, declaration, row), ..]) if *candidate == id => {
                RecordLink::Record { declaration: *declaration, row: *row }
            }
            _ => RecordLink::Missing,
        }
    }

    fn index_anonymous_records(&mut self) {
        let prefixes =
            self.types.iter_mut().zip(&self.schema).filter_map(|(record_type, schema)| {
                (schema.mode == Mode::Anon)
                    .then_some((record_type.prefix.as_slice(), &mut record_type.anonymous_ids))
            });
        let mut prefixes: HashMap<_, _> = prefixes.collect();
        for key in self.doc.object_keys() {
            let Some(slash) = key.iter().position(|byte| *byte == b'/') else { continue };
            let (prefix, rest) = key.split_at(slash + 1);
            if let Some(ids) = prefixes.get_mut(prefix)
                && rest.get(16) == Some(&b'/')
                && let Ok(id) = rest[..16].try_into()
            {
                ids.push(id);
            }
        }
        for ids in prefixes.into_values() {
            ids.sort_unstable();
            ids.dedup();
        }
    }

    pub(super) fn tree_fields(&self, index: usize) -> &[usize] {
        &self.types[index].tree_fields
    }

    pub fn record_count(&self, index: usize) -> usize {
        let record_type = &self.types[index];
        match self.schema[index].mode {
            Mode::Root => 1,
            Mode::Anon => record_type.anonymous_ids.len(),
            Mode::Table => self.doc.get_data(&record_type.prefix).len() / 16,
        }
    }

    pub fn record_id(&self, index: usize, row: usize) -> Option<RecordId> {
        let record_type = &self.types[index];
        match self.schema[index].mode {
            Mode::Root => None,
            Mode::Anon => record_type.anonymous_ids.get(row).copied(),
            Mode::Table => {
                self.doc.get_data(&record_type.prefix).get(row * 16..row * 16 + 16)?.try_into().ok()
            }
        }
    }

    fn field(&self, index: usize, id: Option<RecordId>, field: usize) -> (&Field, &[u8]) {
        let record_type = &self.types[index];
        let field = &record_type.fields[field];
        let mut key = record_type.prefix.clone();
        if let Some(id) = id {
            key.extend_from_slice(&id);
            key.push(b'/');
        }
        if !field.kind.is_scalar() {
            key.extend_from_slice(field.position.to_string().as_bytes());
        }
        (field, self.doc.get_data(&key))
    }

    pub(super) fn field_data(&self, index: usize, id: Option<RecordId>, field: usize) -> &[u8] {
        self.field(index, id, field).1
    }

    /// Read only the prefix being displayed, including for very large fields.
    pub fn text_preview(
        &self,
        index: usize,
        id: Option<RecordId>,
        field: usize,
        chars: usize,
    ) -> String {
        let (_, data) = self.field(index, id, field);
        let end = text_end(data, 0, (chars + 1) * 4);
        let prefix = String::from_utf8_lossy(&data[..end]);
        let mut iter = prefix.chars();
        let mut text: String =
            iter.by_ref().take(chars).map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
        if iter.next().is_some() || end < data.len() {
            text.push('…');
        }
        text
    }

    pub fn record_preview(&self, index: usize, id: RecordId) -> String {
        self.types[index]
            .first_text
            .map(|field| self.text_preview(index, Some(id), field, 24))
            .unwrap_or_default()
    }

    pub fn scalar(&self, index: usize, id: Option<RecordId>, field: usize) -> Option<String> {
        self.scalar_number(index, id, field).map(|n| n.to_string())
    }

    pub(super) fn scalar_number(
        &self,
        index: usize,
        id: Option<RecordId>,
        field: usize,
    ) -> Option<i128> {
        let (field, data) = self.field(index, id, field);
        field.kind.is_scalar().then(|| number(field.kind, data, field.position))
    }

    pub fn links(&self, index: usize, id: Option<RecordId>, field: usize) -> Result<&[RecordId]> {
        let (_, data) = self.field(index, id, field);
        let (links, remainder) = data.as_chunks::<16>();
        if !remainder.is_empty() {
            return Err("The stored list does not match this field type.".into());
        }
        Ok(links)
    }

    pub fn value(
        &self,
        index: usize,
        id: Option<RecordId>,
        field: usize,
        cursor: ValueCursor,
    ) -> Result<(Vec<ValuePart>, Option<ValueCursor>)> {
        use FieldKind::{Bytes, RichTextDocument, Utf8String};
        let (field, data) = self.field(index, id, field);
        let offset = cursor.offset;
        let (text, end) = match field.kind {
            Utf8String => {
                let end = text_end(data, offset, TEXT_BYTES);
                (String::from_utf8_lossy(&data[offset..end]).into_owned(), end)
            }
            RichTextDocument => return rich_text(data, cursor),
            Bytes => {
                let end = (offset + BINARY_BYTES).min(data.len());
                let mut text = String::new();
                for (line, bytes) in data[offset..end].chunks(16).enumerate() {
                    use std::fmt::Write;
                    let _ = write!(text, "{:08x}  ", offset + line * 16);
                    for byte in bytes {
                        let _ = write!(text, "{byte:02x} ");
                    }
                    text.push('\n');
                }
                (text, end)
            }
            kind => {
                let width = width(kind);
                if !data.len().is_multiple_of(width) {
                    return Err("The stored list does not match this field type.".into());
                }
                let end = (offset + ROWS * width).min(data.len());
                let text = (offset..end)
                    .step_by(width)
                    .map(|position| integer(kind, data, position))
                    .collect::<Vec<_>>()
                    .join("\n");
                (text, end)
            }
        };
        let parts = if text.is_empty() { Vec::new() } else { vec![ValuePart::Text(text)] };
        Ok((parts, (end < data.len()).then_some(ValueCursor { offset: end, continuation: false })))
    }
}

pub(super) fn width(kind: FieldKind) -> usize {
    use FieldKind::*;
    match kind {
        I8 | U8 | ListOfI8 | ListOfU8 => 1,
        I16 | U16 | ListOfI16 | ListOfU16 => 2,
        I32 | U32 | ListOfI32 | ListOfU32 => 4,
        I64 | U64 | ListOfI64 | ListOfU64 => 8,
        ListOfLinks => 16,
        Bytes | Utf8String | RichTextDocument => 1,
    }
}

pub(super) fn integer(kind: FieldKind, data: &[u8], offset: usize) -> String {
    number(kind, data, offset).to_string()
}

pub(super) fn number(kind: FieldKind, data: &[u8], offset: usize) -> i128 {
    use FieldKind::*;
    match kind {
        I8 | ListOfI8 => docdb::extract_i8(data, offset).into(),
        I16 | ListOfI16 => docdb::extract_i16(data, offset).into(),
        I32 | ListOfI32 => docdb::extract_i32(data, offset).into(),
        I64 | ListOfI64 => docdb::extract_i64(data, offset).into(),
        U8 | ListOfU8 => docdb::extract_u8(data, offset).into(),
        U16 | ListOfU16 => docdb::extract_u16(data, offset).into(),
        U32 | ListOfU32 => docdb::extract_u32(data, offset).into(),
        U64 | ListOfU64 => docdb::extract_u64(data, offset).into(),
        _ => unreachable!("integer field kind"),
    }
}

fn text_end(data: &[u8], start: usize, budget: usize) -> usize {
    let end = (start + budget).min(data.len());
    if end == data.len() {
        return end;
    }
    // Leave a split UTF-8 sequence for the next page. Invalid input still advances.
    match std::str::from_utf8(&data[start..end]) {
        Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => {
            start + error.valid_up_to()
        }
        _ => end,
    }
}

// Rich text stores a 16-byte block-properties ID followed by UTF-8 and a
// newline. Keep the block cursor between pages to avoid rescanning long fields.
fn rich_text(data: &[u8], cursor: ValueCursor) -> Result<(Vec<ValuePart>, Option<ValueCursor>)> {
    let mut parts = Vec::new();
    let mut text = String::new();
    let mut offset = cursor.offset;
    let mut continuation = cursor.continuation;
    let target = (offset + TEXT_BYTES).min(data.len());
    while offset < target {
        if !continuation {
            let properties: RecordId = data
                .get(offset..offset + 16)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or("Invalid rich text block.")?;
            offset += 16;
            if properties != [0; 16] {
                if !text.is_empty() {
                    parts.push(ValuePart::Text(std::mem::take(&mut text)));
                }
                parts.push(ValuePart::Link(properties));
            }
        }
        let end = text_end(data, offset, target.saturating_sub(offset).max(4));
        if let Some(newline) = data[offset..end].iter().position(|byte| *byte == b'\n') {
            text.push_str(&String::from_utf8_lossy(&data[offset..offset + newline]));
            text.push('\n');
            offset += newline + 1;
            continuation = false;
        } else {
            text.push_str(&String::from_utf8_lossy(&data[offset..end]));
            offset = end;
            continuation = true;
        }
    }
    if offset == data.len() && continuation {
        return Err("The rich text block is missing its ending.".into());
    }
    if !text.is_empty() {
        parts.push(ValuePart::Text(text));
    }
    Ok((parts, (offset < data.len()).then_some(ValueCursor { offset, continuation })))
}

#[cfg(test)]
#[path = "../../../../tests/fixtures/field-survey/sample.rs"]
mod sample;

#[cfg(test)]
pub(super) fn sample_survey(edit: impl FnOnce(&mut Doc)) -> Document {
    let schema = crate::docdb_schema::decode(include_bytes!(
        "../../../../tests/fixtures/field-survey/survey.pbdoc-schema"
    ))
    .expect("valid field survey schema");
    let mut doc = sample::document();
    edit(&mut doc);
    Document::new(schema, doc, 1, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_survey_decodes_every_example_and_resolves_its_links() {
        let doc = sample_survey(|_| {});
        let links = doc.links(0, None, 3).expect("survey links");
        assert_eq!(links.len(), 2);
        for (i, id) in links.iter().enumerate() {
            assert_eq!(doc.record_link(*id), RecordLink::Record { declaration: i + 1, row: 0 });
            assert_eq!(doc.record_count(i + 1), 3);
        }
        let mut kinds = Vec::new();
        for (i, decl) in doc.schema.iter().enumerate() {
            let id = doc.record_id(i, 0);
            for (f, field) in decl.fields.iter().enumerate() {
                if !kinds.contains(&field.kind) {
                    kinds.push(field.kind);
                }
                if field.kind.is_scalar() {
                    assert_ne!(doc.scalar(i, id, f).expect("scalar value"), "0");
                } else if field.kind != FieldKind::ListOfLinks {
                    let (parts, next) =
                        doc.value(i, id, f, ValueCursor::default()).expect("valid sample field");
                    assert!(
                        matches!(parts.as_slice(), [ValuePart::Text(text)] if !text.is_empty())
                    );
                    assert!(next.is_none());
                }
            }
        }
        assert_eq!(kinds.len(), 20);
    }

    #[test]
    fn export_preserves_full_fields_record_identity_and_rich_text_blocks() {
        let schema = crate::docdb_schema::decode(include_bytes!(
            "../../../../tests/fixtures/field-survey/survey.pbdoc-schema"
        ))
        .expect("field survey schema");
        let mut doc = sample::document();
        let text = "é\n\"".repeat(512);
        doc.mod_replace_all(b"Survey/0", text.as_bytes());
        let doc = Document::new(schema, doc, 1, true);
        let mut bytes = vec![];
        doc.write_json(&mut bytes).expect("export field survey");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON");
        let root = &value["types"][0]["records"][0]["fields"];
        let instrument = &value["types"][1]["records"][0];
        let observation = &value["types"][2]["records"][0];
        assert_eq!(root["title"], text);
        assert_eq!(doc.field_text(0, None, 0).expect("complete text"), text);
        assert_eq!(root["related"][0], instrument["id"]);
        assert_eq!(root["related"][1], observation["id"]);
        assert_eq!(root["signature"], serde_json::json!([78, 82, 1, 2]));
        assert_eq!(root["notes"][1]["text"], "Clear skies throughout the morning.");
        assert_eq!(instrument["fields"]["epoch"], -4_500_000_000i64);
        assert_eq!(observation["fields"]["ticks"][2], 5_200_000_000u64);
    }

    #[test]
    fn docdb_link_index_uses_live_membership_and_rejects_ambiguous_ids() {
        let schema = crate::docdb_schema::decode(
            br#"[
                {"name":"Row","mode":"table","fields":[]},
                {"name":"Child","mode":"anon","fields":[]},
                {"name":"Duplicate","mode":"table","fields":[]},
                {"name":"Duplicate","mode":"table","fields":[]}
            ]"#,
        )
        .expect("valid schema");
        let mut doc = Doc::new();
        let (row, child, ambiguous, removed) = ([1; 16], [2; 16], [3; 16], [4; 16]);
        doc.mod_insert(b"Table:Row/", 0, [row, row, ambiguous].as_flattened());
        for id in [child, ambiguous] {
            let key = [b"Anon:Child/".as_slice(), &id, b"/"].concat();
            doc.mod_set(&key, 0, &[1]);
        }
        let key = [b"Table:Row/".as_slice(), &removed, b"/"].concat();
        doc.mod_set(&key, 0, &[1]);
        doc.mod_insert(b"Table:Duplicate/", 0, &[5; 16]);
        let document = Document::new(schema, doc, 1, false);
        assert_eq!(document.record_link(row), RecordLink::Record { declaration: 0, row: 0 });
        assert_eq!(document.record_link(child), RecordLink::Record { declaration: 1, row: 0 });
        assert_eq!(document.record_link(ambiguous), RecordLink::Ambiguous);
        assert_eq!(document.record_link(removed), RecordLink::Missing);
        assert_eq!(document.record_link([5; 16]), RecordLink::Ambiguous);
    }
}
