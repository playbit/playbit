//! Query original record ordinals, independent of pagination and display truncation.
use super::*;
use crate::{docdb_schema::FieldKind, ui::collation};
use std::{borrow::Cow, cmp::Ordering, collections::HashMap};

pub(super) enum Cell<'a> {
    Text(Cow<'a, str>),
    Number(i128),
    Bytes(&'a [u8]),
    Links(&'a [RecordId]),
    Integers(FieldKind, &'a [u8]),
}

impl<'a> Cell<'a> {
    pub(super) fn read(doc: &'a Document, i: usize, id: RecordId, col: Col, preview: bool) -> Self {
        let Col::Field(f) = col else { return Self::Text(crate::identifier::encode(&id).into()) };
        let kind = doc.schema[i].fields[f].kind;
        if kind.is_scalar() {
            return Self::Number(doc.scalar_number(i, Some(id), f).expect("scalar field"));
        }
        let data = doc.field_data(i, Some(id), f);
        match kind {
            FieldKind::Utf8String if preview => {
                Self::Text(doc.text_preview(i, Some(id), f, 512).into())
            }
            FieldKind::Utf8String => Self::Text(String::from_utf8_lossy(data)),
            FieldKind::RichTextDocument if preview => {
                let text = match doc.value(i, Some(id), f, ValueCursor::default()) {
                    Ok((parts, more)) => {
                        let mut text = String::new();
                        for part in parts {
                            if let ValuePart::Text(s) = part {
                                text.push_str(&s);
                            }
                        }
                        if more.is_some() {
                            text.push('…');
                        }
                        text
                    }
                    Err(e) => e.to_string(),
                };
                Self::Text(text.into())
            }
            FieldKind::RichTextDocument => {
                Self::Text(doc.field_text(i, Some(id), f).unwrap_or_else(|e| e.to_string()).into())
            }
            FieldKind::Bytes => Self::Bytes(data),
            FieldKind::ListOfLinks => match doc.links(i, Some(id), f) {
                Ok(links) => Self::Links(links),
                Err(e) => Self::Text(e.to_string().into()),
            },
            _ if data.len().is_multiple_of(document::width(kind)) => Self::Integers(kind, data),
            _ => Self::Text("Invalid integer list".into()),
        }
    }

    pub(super) fn display(&self, limit: usize) -> String {
        fn joined(values: impl Iterator<Item = String>, separator: &str, limit: usize) -> String {
            let mut text = String::new();
            for value in values {
                if text.len() >= limit {
                    text.push('…');
                    break;
                }
                if !text.is_empty() {
                    text.push_str(separator);
                }
                text.push_str(&value);
            }
            text
        }
        match self {
            Self::Text(text) => text.to_string(),
            Self::Number(n) => n.to_string(),
            Self::Bytes(bytes) => joined(bytes.iter().map(|b| format!("{b:02x}")), " ", limit),
            Self::Links(ids) => {
                joined(ids.iter().map(|id| crate::identifier::encode(id)), ", ", limit)
            }
            Self::Integers(kind, bytes) => joined(
                bytes.chunks_exact(document::width(*kind)).map(|b| document::integer(*kind, b, 0)),
                ", ",
                limit,
            ),
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => collation::compare(a, b),
            (Self::Number(a), Self::Number(b)) => a.cmp(b),
            (Self::Bytes(a), Self::Bytes(b)) => a.cmp(b),
            (Self::Links(a), Self::Links(b)) => a.cmp(b),
            (Self::Integers(kind, a), Self::Integers(_, b)) => {
                let width = document::width(*kind);
                let number = |bytes: &[u8]| document::number(*kind, bytes, 0);
                a.chunks_exact(width).map(number).cmp(b.chunks_exact(width).map(number))
            }
            // Malformed values have a text diagnostic and sort after well-formed values.
            (Self::Text(_), _) => Ordering::Greater,
            (_, Self::Text(_)) => Ordering::Less,
            _ => unreachable!("all rows share one field declaration"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Criterion {
    pub mode: Mode,
    pub term: String,
}
impl Criterion {
    fn accepts(&self, col: Col, cell: &Cell<'_>) -> bool {
        let term = self.term.as_str();
        if self.mode == Mode::Filter
            && let Cell::Number(n) = cell
        {
            let (op, value) = ["<=", ">=", "<", ">", "="]
                .into_iter()
                .find_map(|op| term.strip_prefix(op).map(|v| (op, v)))
                .unwrap_or(("=", term));
            return value.trim().parse::<i128>().is_ok_and(|rhs| match op {
                "<=" => *n <= rhs,
                ">=" => *n >= rhs,
                "<" => *n < rhs,
                ">" => *n > rhs,
                _ => *n == rhs,
            });
        }
        let value = cell.display(usize::MAX);
        if self.mode == Mode::Filter && (col == Col::Id || matches!(cell, Cell::Links(_))) {
            return value == term;
        }
        let value = value.to_lowercase();
        match self.mode {
            Mode::Search => value.contains(&term.to_lowercase()),
            Mode::Filter => value == term.to_lowercase(),
        }
    }
}

impl Query {
    pub(super) fn evaluate(&self, doc: &Document, i: usize) -> Vec<usize> {
        // A table may contain the same record more than once. Evaluate its fields
        // once and retain one sort key, while preserving every matching row.
        let mut records = HashMap::new();
        let mut keys = Vec::new();
        let mut matches = Vec::new();
        for row in 0..doc.record_count(i) {
            let id = doc.record_id(i, row).expect("existing record");
            let slot = records.entry(id).or_insert_with(|| {
                let accepted = self.criteria.iter().all(|(col, criterion)| {
                    criterion.accepts(*col, &Cell::read(doc, i, id, *col, false))
                });
                accepted.then(|| {
                    let slot = keys.len();
                    keys.push(self.sort.map(|(col, _)| Cell::read(doc, i, id, col, false)));
                    slot
                })
            });
            if let Some(slot) = *slot {
                matches.push((row, slot));
            }
        }
        if let Some((_, descending)) = self.sort {
            matches.sort_by(|(_, a), (_, b)| {
                let order = keys[*a]
                    .as_ref()
                    .expect("sort key")
                    .compare(keys[*b].as_ref().expect("sort key"));
                if descending { order.reverse() } else { order }
            });
        }
        matches.into_iter().map(|(row, _)| row).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorting_repeated_table_records_preserves_each_source_row() {
        let doc = document::sample_survey(|doc| {
            let ids = [[0x41; 16], [0x42; 16], [0x41; 16], [0x43; 16]];
            doc.mod_replace_all(b"Table:Observation/", ids.as_flattened());
        });
        let query = Query { sort: Some((Col::Field(0), false)), ..Default::default() };
        assert_eq!(query.evaluate(&doc, 2), [1, 0, 2, 3]);
    }

    #[test]
    fn exact_id_filters_preserve_base58_case() {
        let mut id = [0; 16];
        id[15] = 10;
        let encoded = crate::identifier::encode(&id);
        let filter = Criterion { mode: Mode::Filter, term: encoded.clone() };
        assert!(filter.accepts(Col::Id, &Cell::Text(encoded.clone().into())));
        assert!(!filter.accepts(Col::Id, &Cell::Text(encoded.to_lowercase().into())));
        assert!(filter.accepts(Col::Field(0), &Cell::Links(&[id])));
        let other = Criterion { mode: Mode::Filter, term: encoded.to_lowercase() };
        assert!(!other.accepts(Col::Field(0), &Cell::Links(&[id])));
    }

    #[test]
    fn reports_sort_and_filter_original_records_by_typed_values() {
        let doc = document::sample_survey(|_| {});
        for i in [1, 2] {
            let mut query = Query { sort: Some((Col::Field(0), false)), ..Default::default() };
            assert_eq!(query.evaluate(&doc, i), [1, 0, 2]);
            query.sort = Some((Col::Field(1), false));
            assert_eq!(query.evaluate(&doc, i), [0, 2, 1]);
            query.sort = Some((Col::Field(1), true));
            assert_eq!(query.evaluate(&doc, i), [1, 2, 0]);
        }
        let mut query = Query::default();
        query
            .criteria
            .insert(Col::Field(0), Criterion { mode: Mode::Search, term: "STATION".into() });
        query.criteria.insert(Col::Field(1), Criterion { mode: Mode::Filter, term: ">= 2".into() });
        assert_eq!(query.evaluate(&doc, 1), [1]);
        query.criteria.remove(&Col::Field(1));
        query.criteria.insert(
            Col::Field(0),
            Criterion { mode: Mode::Filter, term: "valley soil probe".into() },
        );
        assert_eq!(query.evaluate(&doc, 1), [2]);
    }
}
