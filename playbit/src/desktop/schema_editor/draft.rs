//! A saveable schema and its binding names and compact JSON size.
//! File admission builds the indexes off the UI thread. An edit checks only the
//! names and byte costs it changes, and leaves the last accepted draft on failure.
//! In-memory identities survive edits and map to positions in the saved schema.

use crate::docdb_schema::{self, Declaration, Field, FieldKind, MAX_NAME_BYTES, Mode, Schema};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const TOO_LARGE: &str = "The schema is limited to 1 MiB.";
const TYPE_CONFLICT: &str = "That type name conflicts with a generated Rust name.";
const FIELD_CONFLICT: &str = "That field key conflicts with another field or generated method.";

pub(super) struct Draft {
    pub schema: Arc<Schema>,
    bytes: usize,
    types: BTreeSet<String>,
    members: Vec<Members>,
    next_id: usize,
    pub saved_positions: BTreeMap<usize, usize>,
}

#[derive(Default)]
pub(super) struct Members {
    bytes: usize,
    id: usize,
    fields: Vec<FieldMember>,
    keys: BTreeSet<String>,
    methods: BTreeSet<String>,
}

pub(super) struct FieldMember {
    bytes: usize,
    id: usize,
}

// Each edit carries what is needed to reverse it. In particular, removing a
// declaration moves its fields and validation indexes into history.
pub(super) enum Edit {
    TypePresence(usize, usize, Option<Box<(Declaration, Members)>>),
    FieldPresence(usize, usize, usize, Option<(Field, FieldMember)>),
    TypeProperties(usize, String, Mode),
    FieldProperties(usize, usize, String, FieldKind),
    MoveField(usize, usize, usize),
    MoveType(usize, usize),
}

impl Default for Draft {
    fn default() -> Self {
        Self {
            schema: Arc::default(),
            bytes: 2,
            types: reserved_types(),
            members: Vec::new(),
            next_id: 0,
            saved_positions: BTreeMap::new(),
        }
    }
}

impl Draft {
    #[cfg(test)]
    pub fn from_saved_schema(schema: &Schema) -> Self {
        Self::from_schema(schema.clone()).expect("the saved schema passed draft validation")
    }

    pub fn from_schema(schema: Schema) -> Result<Self, &'static str> {
        let mut draft = Self::default();
        for declaration in &schema {
            check_type(&declaration.name)?;
            let names = type_names(&declaration.name, declaration.mode);
            if names.iter().flatten().any(|name| draft.types.contains(name)) {
                return Err(TYPE_CONFLICT);
            }
            draft.types.extend(names.into_iter().flatten());
            let bytes = json_len(declaration);
            draft.bytes += bytes + usize::from(!draft.members.is_empty());
            if draft.bytes > docdb_schema::MAX_BYTES {
                return Err(TOO_LARGE);
            }
            let mut members = Members { bytes, id: draft.allocate_id(), ..Default::default() };
            for field in &declaration.fields {
                members.check_field(&field.key, field.kind, declaration.mode)?;
                members.insert_field(&field.key, field.kind);
                members
                    .fields
                    .push(FieldMember { bytes: json_len(field), id: draft.allocate_id() });
            }
            draft.members.push(members);
        }
        draft.schema = Arc::new(schema);
        draft.saved_positions = draft.positions();
        Ok(draft)
    }

    fn allocate_id(&mut self) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn positions(&self) -> BTreeMap<usize, usize> {
        let mut positions = BTreeMap::new();
        for (index, members) in self.members.iter().enumerate() {
            positions.insert(members.id, index);
            positions
                .extend(members.fields.iter().enumerate().map(|(index, field)| (field.id, index)));
        }
        positions
    }

    pub fn member_id(&self, declaration: usize, field: Option<usize>) -> usize {
        let members = &self.members[declaration];
        field.map_or(members.id, |index| members.fields[index].id)
    }

    pub fn original_type(&self, index: usize) -> Option<usize> {
        self.saved_positions.get(&self.members[index].id).copied()
    }

    pub fn original_field(&self, index: usize, position: usize) -> Option<usize> {
        self.saved_positions.get(&self.members[index].fields[position].id).copied()
    }

    pub fn add_type(&mut self) -> Result<(usize, Edit), &'static str> {
        let name = unique_name("Type", |name| {
            type_names(name, Mode::Root).iter().flatten().any(|name| self.types.contains(name))
        });
        let declaration =
            Declaration { name, mode: Mode::Root, fields: Vec::new(), extra: Default::default() };
        let bytes = json_len(&declaration);
        let index = self.schema.len();
        replace_bytes(self.bytes, 0, bytes + usize::from(index != 0))?;
        let members = Members { bytes, id: self.allocate_id(), ..Default::default() };
        self.insert_type(index, declaration, members);
        Ok((index, Edit::TypePresence(index, bytes, None)))
    }

    pub fn add_field(&mut self, index: usize) -> Result<(usize, Edit), &'static str> {
        let declaration = &self.schema[index];
        let members = &self.members[index];
        let kind = FieldKind::Utf8String;
        let key =
            unique_name("field", |key| members.check_field(key, kind, declaration.mode).is_err());
        let field = Field { key, kind, extra: Default::default() };
        let position = declaration.fields.len();
        let bytes = json_len(&field);
        replace_bytes(self.bytes, 0, bytes + usize::from(position != 0))?;
        let member = FieldMember { bytes, id: self.allocate_id() };
        self.insert_field(index, position, field, member);
        Ok((position, Edit::FieldPresence(index, position, bytes, None)))
    }

    pub fn edit_type(
        &mut self,
        index: usize,
        name: &str,
        mode: Mode,
    ) -> Result<Option<Edit>, &'static str> {
        let old = &self.schema[index];
        if old.name == name && old.mode == mode {
            return Ok(None);
        }
        check_type(name)?;
        let members = &mut self.members[index];
        if members.methods.contains(constructor(mode)) {
            return Err("A field conflicts with the constructor for that mode.");
        }

        let previous = type_names(&old.name, old.mode);
        let names = type_names(name, mode);
        if names.iter().flatten().any(|name| {
            self.types.contains(name) && !previous.iter().flatten().any(|old| old == name)
        }) {
            return Err(TYPE_CONFLICT);
        }
        let old_bytes = old.name.len() + json_len(&old.mode);
        let new_bytes = name.len() + json_len(&mode);
        self.bytes = replace_bytes(self.bytes, old_bytes, new_bytes)?;
        members.bytes = members.bytes - old_bytes + new_bytes;
        for name in previous.into_iter().flatten() {
            self.types.remove(&name);
        }
        self.types.extend(names.into_iter().flatten());
        let declaration = &mut Arc::make_mut(&mut self.schema)[index];
        let previous = std::mem::replace(&mut declaration.name, name.to_owned());
        let mode = std::mem::replace(&mut declaration.mode, mode);
        Ok(Some(Edit::TypeProperties(index, previous, mode)))
    }

    pub fn edit_field(
        &mut self,
        index: usize,
        position: usize,
        key: &str,
        kind: FieldKind,
    ) -> Result<Option<Edit>, &'static str> {
        let declaration = &self.schema[index];
        let old = &declaration.fields[position];
        if old.key == key && old.kind == kind {
            return Ok(None);
        }
        let old_bytes = old.key.len() + json_len(&old.kind);
        let new_bytes = key.len() + json_len(&kind);
        let bytes = replace_bytes(self.bytes, old_bytes, new_bytes)?;
        let members = &mut self.members[index];
        members.remove_field(&old.key, old.kind);
        if let Err(error) = members.check_field(key, kind, declaration.mode) {
            members.insert_field(&old.key, old.kind);
            return Err(error);
        }
        members.insert_field(key, kind);
        self.bytes = bytes;
        members.bytes = members.bytes - old_bytes + new_bytes;
        let member = &mut members.fields[position];
        member.bytes = member.bytes - old_bytes + new_bytes;
        let field = &mut Arc::make_mut(&mut self.schema)[index].fields[position];
        let previous = std::mem::replace(&mut field.key, key.to_owned());
        let kind = std::mem::replace(&mut field.kind, kind);
        Ok(Some(Edit::FieldProperties(index, position, previous, kind)))
    }

    fn insert_type(&mut self, index: usize, declaration: Declaration, members: Members) {
        self.bytes += members.bytes + usize::from(!self.schema.is_empty());
        self.types.extend(type_names(&declaration.name, declaration.mode).into_iter().flatten());
        self.members.insert(index, members);
        Arc::make_mut(&mut self.schema).insert(index, declaration);
    }

    pub fn remove_type(&mut self, index: usize) -> Edit {
        let declaration = Arc::make_mut(&mut self.schema).remove(index);
        for name in type_names(&declaration.name, declaration.mode).into_iter().flatten() {
            self.types.remove(&name);
        }
        let members = self.members.remove(index);
        self.bytes -= members.bytes + usize::from(!self.schema.is_empty());
        Edit::TypePresence(index, members.bytes, Some(Box::new((declaration, members))))
    }

    fn insert_field(&mut self, index: usize, position: usize, field: Field, member: FieldMember) {
        let fields = &mut Arc::make_mut(&mut self.schema)[index].fields;
        let members = &mut self.members[index];
        let bytes = member.bytes + usize::from(!fields.is_empty());
        members.insert_field(&field.key, field.kind);
        members.fields.insert(position, member);
        fields.insert(position, field);
        members.bytes += bytes;
        self.bytes += bytes;
    }

    pub fn remove_field(&mut self, index: usize, position: usize) -> Edit {
        let fields = &mut Arc::make_mut(&mut self.schema)[index].fields;
        let field = fields.remove(position);
        let members = &mut self.members[index];
        let member = members.fields.remove(position);
        let bytes = member.bytes + usize::from(!fields.is_empty());
        members.remove_field(&field.key, field.kind);
        members.bytes -= bytes;
        self.bytes -= bytes;
        Edit::FieldPresence(index, position, member.bytes, Some((field, member)))
    }

    pub fn move_field(&mut self, index: usize, from: usize, to: usize) -> Edit {
        move_item(&mut Arc::make_mut(&mut self.schema)[index].fields, from, to);
        move_item(&mut self.members[index].fields, from, to);
        Edit::MoveField(index, to, from)
    }

    pub fn move_type(&mut self, from: usize, to: usize) -> Edit {
        move_item(Arc::make_mut(&mut self.schema).as_mut_slice(), from, to);
        move_item(&mut self.members, from, to);
        Edit::MoveType(to, from)
    }
}

fn move_item<T>(items: &mut [T], from: usize, to: usize) {
    if from < to {
        items[from..=to].rotate_left(1);
    } else {
        items[to..=from].rotate_right(1);
    }
}

impl Edit {
    pub fn same_name_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::TypeProperties(a, _, _), Self::TypeProperties(b, _, _)) => a == b,
            (Self::FieldProperties(a, x, _, _), Self::FieldProperties(b, y, _, _)) => {
                a == b && x == y
            }
            _ => false,
        }
    }

    pub fn payload_bytes(&self) -> usize {
        match self {
            Self::TypePresence(_, bytes, _) | Self::FieldPresence(_, _, bytes, _) => *bytes,
            _ => 0,
        }
    }

    pub fn is_current_name(&self, draft: &Draft) -> bool {
        match self {
            Self::TypeProperties(index, name, _) => draft.schema[*index].name == *name,
            Self::FieldProperties(index, position, key, _) => {
                draft.schema[*index].fields[*position].key == *key
            }
            _ => false,
        }
    }

    pub fn apply(self, draft: &mut Draft) -> Self {
        match self {
            Self::TypePresence(index, _, None) => draft.remove_type(index),
            Self::TypePresence(index, bytes, Some(removed)) => {
                let (declaration, members) = *removed;
                draft.insert_type(index, declaration, members);
                Self::TypePresence(index, bytes, None)
            }
            Self::FieldPresence(index, position, _, None) => draft.remove_field(index, position),
            Self::FieldPresence(index, position, bytes, Some((field, member))) => {
                draft.insert_field(index, position, field, member);
                Self::FieldPresence(index, position, bytes, None)
            }
            Self::TypeProperties(index, name, mode) => draft
                .edit_type(index, &name, mode)
                .expect("history restores a validated type")
                .expect("history contains a type change"),
            Self::FieldProperties(index, position, key, kind) => draft
                .edit_field(index, position, &key, kind)
                .expect("history restores a validated field")
                .expect("history contains a field change"),
            Self::MoveField(index, from, to) => draft.move_field(index, from, to),
            Self::MoveType(from, to) => draft.move_type(from, to),
        }
    }
}

impl Members {
    fn check_field(&self, key: &str, kind: FieldKind, mode: Mode) -> Result<(), &'static str> {
        if key.is_empty() {
            return Err("Enter a field key.");
        }
        if key.len() > MAX_NAME_BYTES || !field_identifier(key) || !kind.is_scalar() && keyword(key)
        {
            return Err("Enter a valid Rust field key.");
        }
        let key = normalized_key(key);
        let key = key.as_ref();
        if self.keys.contains(key)
            || field_methods(key, kind).iter().flatten().any(|name| {
                name == "object_key" || name == constructor(mode) || self.methods.contains(name)
            })
        {
            return Err(FIELD_CONFLICT);
        }
        Ok(())
    }

    fn insert_field(&mut self, key: &str, kind: FieldKind) {
        let key = normalized_key(key);
        self.methods.extend(field_methods(&key, kind).into_iter().flatten());
        self.keys.insert(key.into_owned());
    }

    fn remove_field(&mut self, key: &str, kind: FieldKind) {
        let key = normalized_key(key);
        self.keys.remove(key.as_ref());
        for name in field_methods(&key, kind).into_iter().flatten() {
            self.methods.remove(&name);
        }
    }
}

fn check_type(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("Enter a type name.");
    }
    if name.len() > MAX_NAME_BYTES || !identifier(name) || keyword(name) {
        Err("Enter a valid Rust type name.")
    } else {
        Ok(())
    }
}

fn type_names(name: &str, mode: Mode) -> [Option<String>; 4] {
    [
        Some(name.to_owned()),
        Some(format!("ChangeTo{name}")),
        (mode == Mode::Table).then(|| format!("{name}Table")),
        (mode == Mode::Table).then(|| format!("ChangeTo{name}Table")),
    ]
}

fn field_methods(key: &str, kind: FieldKind) -> [Option<String>; 2] {
    if kind.is_scalar() {
        [Some(format!("get_{key}")), Some(format!("set_{key}"))]
    } else {
        [Some(key.to_owned()), None]
    }
}

fn constructor(mode: Mode) -> &'static str {
    match mode {
        Mode::Root => "root",
        Mode::Anon => "from_link",
        Mode::Table => "from_row",
    }
}

fn unique_name(base: &str, conflicts: impl Fn(&str) -> bool) -> String {
    if !conflicts(base) {
        return base.to_owned();
    }
    for index in 2..=docdb_schema::MAX_BYTES {
        let candidate = format!("{base}{index}");
        if !conflicts(&candidate) {
            return candidate;
        }
    }
    unreachable!("a 1 MiB schema cannot occupy every default name")
}

fn json_len(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).expect("docdb declarations contain only JSON values").len()
}

fn replace_bytes(bytes: usize, old: usize, new: usize) -> Result<usize, &'static str> {
    let bytes = bytes - old + new;
    if bytes <= docdb_schema::MAX_BYTES { Ok(bytes) } else { Err(TOO_LARGE) }
}

fn reserved_types() -> BTreeSet<String> {
    [
        "Change",
        "ModIterated",
        "ModKind",
        "UUID",
        "RNG",
        "Doc",
        "Bytes",
        "ChangeToBytes",
        "UTF8String",
        "ChangeToUTF8String",
        "RichTextDocument",
        "ChangeToRichTextDocument",
        "ListOfLinks",
        "ChangeToListOfLinks",
        "ListOfInteger",
        "ChangeToListOfInteger",
        "Option",
        "Vec",
        "Some",
        "None",
        "bool",
        "char",
        "str",
        "f32",
        "f64",
        "isize",
        "usize",
        "i8",
        "i16",
        "i32",
        "i64",
        "i128",
        "u8",
        "u16",
        "u32",
        "u64",
        "u128",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    name != "_"
        && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn field_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    name != "_"
        && characters.next().is_some_and(|ch| ch == '_' || unicode_ident::is_xid_start(ch))
        && characters.all(unicode_ident::is_xid_continue)
}

fn normalized_key(key: &str) -> std::borrow::Cow<'_, str> {
    const NFC: icu_normalizer::ComposingNormalizerBorrowed<'static> =
        icu_normalizer::ComposingNormalizerBorrowed::new_nfc();
    NFC.normalize(key)
}

fn keyword(name: &str) -> bool {
    matches!(
        name,
        "as" | "break"
            | "const"
            | "continue"
            | "crate"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "async"
            | "await"
            | "dyn"
            | "abstract"
            | "become"
            | "box"
            | "do"
            | "final"
            | "gen"
            | "macro"
            | "override"
            | "priv"
            | "try"
            | "typeof"
            | "unsized"
            | "virtual"
            | "yield"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_field_keys_preserve_spelling_and_share_rust_symbol_identity() {
        let schema = docdb_schema::decode(
            br#"[{"name":"Note","mode":"root","fields":[{"key":"caf\u00e9","type":"bytes"}]}]"#,
        )
        .expect("schema");
        let mut draft = Draft::from_schema(schema).expect("valid Rust key");
        let (index, _) = draft.add_field(0).expect("add another field");
        assert!(draft.edit_field(0, index, "cafe\u{301}", FieldKind::Bytes).is_err());
        assert!(draft.edit_field(0, index, "\u{200d}field", FieldKind::U8).is_err());
        assert!(matches!(draft.edit_field(0, index, "東京", FieldKind::Bytes), Ok(Some(_))));
        assert_eq!(draft.schema[0].fields[0].key, "café");
        assert_eq!(draft.bytes, json_len(draft.schema.as_ref()));
    }

    #[test]
    fn edits_preserve_saveable_names_and_binding_symbols() {
        let mut draft = Draft::default();
        assert!(matches!(draft.add_type(), Ok((0, _))));
        assert!(matches!(draft.add_type(), Ok((1, _))));
        assert!(matches!(draft.add_field(0), Ok((0, _))));
        assert!(matches!(draft.add_field(0), Ok((1, _))));
        assert_eq!(draft.schema[0].name, "Type");
        assert_eq!(draft.schema[1].name, "Type2");
        assert_eq!(draft.schema[0].fields[0].key, "field");
        assert_eq!(draft.schema[0].fields[1].key, "field2");
        assert!(draft.edit_type(0, "", Mode::Root).is_err());
        assert!(draft.edit_type(0, "Type2", Mode::Root).is_err());
        assert!(draft.edit_type(0, "ChangeToType2", Mode::Root).is_err());
        assert!(draft.edit_field(0, 1, "field", FieldKind::I32).is_err());
        assert!(matches!(draft.edit_field(0, 0, "from_row", FieldKind::Bytes), Ok(Some(_))));
        assert!(draft.edit_type(0, "Type", Mode::Table).is_err());
        assert!(matches!(draft.edit_field(0, 1, "type", FieldKind::I32), Ok(Some(_))));
        assert!(draft.edit_field(0, 1, "type", FieldKind::Bytes).is_err());
        assert_eq!(draft.schema[0].mode, Mode::Root);
        assert_eq!(draft.schema[0].fields[1].kind, FieldKind::I32);
        assert_eq!(draft.bytes, json_len(draft.schema.as_ref()));
        assert!(Draft::from_schema(draft.schema.as_ref().clone()).is_ok());
    }

    #[test]
    fn edits_at_the_json_limit_leave_the_previous_schema_saveable() {
        let source = r#"[{"name":"Type","mode":"root","fields":[{"key":"field","type":"bytes","padding":""}]}]"#;
        let padding = "x".repeat(docdb_schema::MAX_BYTES - source.len());
        let source = source.replace(r#""padding":"""#, &format!(r#""padding":"{padding}""#));
        let schema = docdb_schema::decode(source.as_bytes()).expect("schema at the byte limit");
        let mut draft = Draft::from_schema(schema).expect("admit schema");
        assert_eq!(draft.bytes, docdb_schema::MAX_BYTES);
        assert!(draft.add_type().is_err());
        assert!(draft.add_field(0).is_err());
        assert!(draft.edit_type(0, "Renamed", Mode::Root).is_err());
        assert!(draft.edit_field(0, 0, "field", FieldKind::RichTextDocument).is_err());
        assert_eq!(draft.schema[0].name, "Type");
        assert_eq!(draft.bytes, json_len(draft.schema.as_ref()));
        draft.remove_field(0, 0);
        assert!(matches!(draft.add_field(0), Ok((0, _))));
        draft.move_field(0, 0, 0);
        draft.remove_type(0);
        assert_eq!(draft.bytes, 2);
    }
}
