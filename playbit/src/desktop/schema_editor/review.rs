//! Compare the saved schema with its draft using the editor's in-memory identities.

use super::{Draft, KINDS, MODES, label};
use crate::docdb_schema::{Declaration, Field};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Changes {
    pub rows: Vec<Change>,
    pub breaking: usize,
}

pub(super) struct Change {
    pub declaration: Arc<str>,
    pub description: String,
    pub breaking: bool,
}

impl Changes {
    pub fn compare(saved: &[Declaration], draft: &Draft) -> Self {
        let mut changes = Self::default();
        if matches_saved(saved, draft, None, None) {
            return changes;
        }

        let mut positions = vec![None; saved.len()];
        for (index, declaration) in draft.schema.iter().enumerate() {
            if let Some(original) = draft.original_type(index) {
                positions[original] = Some(index);
            } else {
                let name = Arc::from(declaration.name.as_str());
                changes.push(
                    &name,
                    format!("Added {} type", label(MODES, declaration.mode)),
                    false,
                );
                changes.fields(&name, &[], declaration, draft, index);
            }
        }
        if !positions.iter().flatten().is_sorted() {
            changes.push(&Arc::from("Schema"), "Reordered types".into(), false);
        }
        for (before, position) in saved.iter().zip(positions) {
            let Some(index) = position else {
                changes.push(&Arc::from(before.name.as_str()), "Removed type".into(), true);
                continue;
            };
            let after = &draft.schema[index];
            if same(before, after) {
                continue;
            }
            let name = Arc::from(after.name.as_str());
            if before.name != after.name {
                changes.push(&name, format!("Renamed type from “{}”", before.name), true);
            }
            if before.mode != after.mode {
                changes.push(
                    &name,
                    format!(
                        "Changed mode from {} to {}",
                        label(MODES, before.mode),
                        label(MODES, after.mode),
                    ),
                    true,
                );
            }
            changes.fields(&name, &before.fields, after, draft, index);
        }
        changes
    }

    fn fields(
        &mut self,
        name: &Arc<str>,
        before: &[Field],
        after: &Declaration,
        draft: &Draft,
        index: usize,
    ) {
        let mut retained = vec![false; before.len()];
        let mut append_start = before.len();
        for position in 0..after.fields.len() {
            if let Some(original) = draft.original_field(index, position) {
                retained[original] = true;
                append_start = append_start.max(position + 1);
            }
        }
        for (field, retained) in before.iter().zip(&retained) {
            if !retained {
                self.push(name, format!("Removed field “{}”", field.key), true);
            }
        }
        let mut saved_order = retained
            .into_iter()
            .enumerate()
            .filter_map(|(position, keep)| keep.then_some(position));
        for (position, field) in after.fields.iter().enumerate() {
            let Some(original) = draft.original_field(index, position) else {
                let kind = label(KINDS, field.kind);
                if position < append_start {
                    self.push(
                        name,
                        format!(
                            "Inserted field “{}” ({kind}) at position {}",
                            field.key,
                            position + 1
                        ),
                        true,
                    );
                } else {
                    self.push(name, format!("Appended field “{}” ({kind})", field.key), false);
                }
                continue;
            };
            let previous = &before[original];
            if previous.key != field.key {
                self.push(
                    name,
                    format!("Renamed field “{}” to “{}”", previous.key, field.key),
                    false,
                );
            }
            if previous.kind != field.kind {
                self.push(
                    name,
                    format!(
                        "Changed field “{}” from {} to {}",
                        field.key,
                        label(KINDS, previous.kind),
                        label(KINDS, field.kind),
                    ),
                    true,
                );
            }
            if saved_order.next() != Some(original) {
                self.push(
                    name,
                    format!("Reordered field “{}” to position {}", field.key, position + 1),
                    true,
                );
            }
        }
    }

    fn push(&mut self, declaration: &Arc<str>, description: String, breaking: bool) {
        self.rows.push(Change { declaration: declaration.clone(), description, breaking });
        self.breaking += usize::from(breaking);
    }
}

// Check the selected member first so typing into a large schema normally needs
// only one property comparison. Callers cache the result between mutations.
pub(super) fn matches_saved(
    saved: &[Declaration],
    draft: &Draft,
    selected_type: Option<usize>,
    selected_field: Option<usize>,
) -> bool {
    if saved.len() != draft.schema.len() {
        return false;
    }
    if let Some(index) = selected_type {
        let before = &saved[index];
        let after = &draft.schema[index];
        if before.name != after.name
            || before.mode != after.mode
            || before.fields.len() != after.fields.len()
        {
            return false;
        }
        if let Some(position) = selected_field {
            let before = &before.fields[position];
            let after = &after.fields[position];
            if before.key != after.key || before.kind != after.kind {
                return false;
            }
        }
    }
    saved.iter().zip(draft.schema.iter()).all(|(before, after)| same(before, after))
}

fn same(before: &Declaration, after: &Declaration) -> bool {
    before.name == after.name
        && before.mode == after.mode
        && same_properties(&before.extra, &after.extra)
        && before.fields.len() == after.fields.len()
        && before.fields.iter().zip(&after.fields).all(|(before, after)| {
            before.key == after.key
                && before.kind == after.kind
                && same_properties(&before.extra, &after.extra)
        })
}

fn same_properties(
    before: &std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
    after: &std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>,
) -> bool {
    before.len() == after.len()
        && before.iter().zip(after).all(|((key_before, value_before), (key_after, value_after))| {
            key_before == key_after && value_before.get() == value_after.get()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docdb_schema::{FieldKind, Mode, decode};

    #[test]
    fn classifies_field_edits_by_identity_and_position() {
        // Rename and move the same field, and insert, append and remove other fields.
        let saved = decode(
            br#"[{"name":"Note","mode":"root","fields":[
            {"key":"title","type":"utf8-string"},{"key":"count","type":"u8"},
            {"key":"details","type":"bytes"},{"key":"metadata","type":"bytes"}
        ]}]"#,
        )
        .expect("schema");
        let mut draft = Draft::from_saved_schema(&saved);
        draft.edit_field(0, 0, "label", FieldKind::Utf8String).expect("rename field");
        draft.move_field(0, 0, 1);
        draft.remove_field(0, 2);
        let (inserted, _) = draft.add_field(0).expect("field to insert");
        draft.move_field(0, inserted, 2);
        let (appended, _) = draft.add_field(0).expect("field to append");
        draft.edit_field(0, appended, "footer", FieldKind::Utf8String).expect("name the append");

        let changes = Changes::compare(&saved, &draft);
        let rows = changes
            .rows
            .iter()
            .map(|row| (row.description.as_str(), row.breaking))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("Removed field “details”", true),
                ("Reordered field “count” to position 1", true),
                ("Renamed field “title” to “label”", false),
                ("Reordered field “label” to position 2", true),
                ("Inserted field “field” (utf8-string) at position 3", true),
                ("Appended field “footer” (utf8-string)", false),
            ],
        );
        assert_eq!(changes.breaking, 4);
    }

    #[test]
    fn type_changes_follow_storage_keys_and_undone_edits_are_omitted() {
        // Restore the original field order and rename a type after removing its predecessor.
        let saved = decode(br#"[{"name":"Note","mode":"root","fields":[]},
            {"name":"Task","mode":"root","fields":[{"key":"title","type":"bytes"},{"key":"count","type":"u8"}]}]"#)
            .expect("schema");
        let mut draft = Draft::from_saved_schema(&saved);
        draft.move_field(1, 0, 1);
        draft.move_field(1, 0, 1);
        assert!(Changes::compare(&saved, &draft).rows.is_empty());
        draft.remove_type(0);
        draft.edit_type(0, "Todo", Mode::Table).expect("rename type and change mode");
        draft.add_type().expect("new type");
        draft.add_field(1).expect("new type's field");
        let changes = Changes::compare(&saved, &draft);
        let rows = changes
            .rows
            .iter()
            .map(|row| (row.declaration.as_ref(), row.description.as_str(), row.breaking))
            .collect::<Vec<_>>();
        assert_eq!(
            rows,
            [
                ("Type", "Added Root type", false),
                ("Type", "Appended field “field” (utf8-string)", false),
                ("Note", "Removed type", true),
                ("Todo", "Renamed type from “Task”", true),
                ("Todo", "Changed mode from Root to Table", true),
            ],
        );
    }
}
