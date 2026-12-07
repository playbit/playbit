//! Admission and explicit recovery of immutable schemas in retired database indexes.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Schema {
    pub types: BTreeMap<Id, TypeDeclaration>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TypeDeclaration {
    pub name: String,
    pub deprecated: bool,
    pub fields: BTreeMap<Id, FieldDeclaration>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FieldDeclaration {
    pub name: String,
    pub value_type: ValueType,
    pub repeated: bool,
    pub deprecated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ValueType {
    Text,
    Boolean,
    Integer,
    Float,
    Bytes,
    File,
    Reference(Id),
}

impl Schema {
    pub fn validate(&self) -> Result<()> {
        let mut identities = BTreeSet::new();
        for (id, declaration) in &self.types {
            require_name(&declaration.name)?;
            if !identities.insert(*id) {
                return Err(Error::InvalidInput("object type identity is reused"));
            }
            for (field_id, field) in &declaration.fields {
                require_name(&field.name)?;
                if !identities.insert(*field_id) {
                    return Err(Error::InvalidInput("object field identity is reused"));
                }
            }
        }
        Ok(())
    }
}

fn require_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > 255 || name.contains('\0') {
        return Err(Error::InvalidInput("schema names must contain 1 to 255 bytes"));
    }
    Ok(())
}

pub(super) const TYPE: u8 = 9;
pub(super) const FIELD: u8 = 10;
pub(super) const DEPRECATED: u8 = 11;
const MAX_FACTS: usize = 1024;
// Three typed schema copies and BTree identity-validation nodes. A new type
// also reserves its three small field-map roots. Names cover growth plus copies.
const FIELD_RESIDENT_BYTES: usize = 768;
const TYPE_RESIDENT_BYTES: usize = 4096;

fn admitted_charge(current: usize, added: usize) -> Result<usize> {
    current
        .checked_add(added)
        .filter(|next| *next <= MetadataPolicy::MAX_MATERIALIZED_BYTES)
        .ok_or(Error::LimitExceeded)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Declaration {
    Type { name: String },
    Field { name: String, value_type: ValueType, repeated: bool },
    Deprecated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Fact {
    creation: [u8; 32],
    declaration: Declaration,
}
record::fields!(Fact { 1 => creation, 2 => declaration });
impl record::Codec for Declaration {
    fn write(&self, out: &mut Vec<u8>) -> Result<()> {
        match self {
            Self::Type { name } => {
                record::variant(out, 1);
                record::put(out, 1, name)
            }
            Self::Field { name, value_type, repeated } => {
                record::variant(out, 2);
                record::put(out, 1, name)?;
                record::put(out, 2, value_type)?;
                record::put(out, 3, repeated)
            }
            Self::Deprecated => {
                record::variant(out, 3);
                Ok(())
            }
        }
    }
    fn read(value: record::View<'_>, mode: record::Mode) -> Result<Self> {
        let (tag, body) = value.variant()?;
        match tag {
            1 => Ok(Self::Type { name: body.fields(mode, &[1])?.required(1, mode)? }),
            2 => {
                let fields = body.fields(mode, &[1, 2, 3])?;
                Ok(Self::Field {
                    name: fields.required(1, mode)?,
                    value_type: fields.required(2, mode)?,
                    repeated: fields.required(3, mode)?,
                })
            }
            3 => {
                body.fields(mode, &[])?;
                Ok(Self::Deprecated)
            }
            _ => Err(Error::InvalidInput("unsupported schema declaration")),
        }
    }
}

pub(super) fn is_key(key: &[u8]) -> bool {
    key.len() >= 2 && key[0] == META_BYTE && [TYPE, FIELD, DEPRECATED].contains(&key[1])
}

pub(super) fn key_entry(key: &[u8]) -> Result<EntryId> {
    match (key.get(1), key.len()) {
        (Some(&TYPE), 33) | (Some(&FIELD), 49) | (Some(&DEPRECATED), 33 | 49) => {
            id_bytes(&key[2..17])
        }
        _ => Err(Error::AccessDenied("invalid schema fact key")),
    }
}

fn fact(key: &[u8], bytes: &[u8]) -> Result<Fact> {
    key_entry(key)?;
    if bytes.len() > MAX_ENTRY_RECORD_BYTES {
        return Err(Error::LimitExceeded);
    }
    crate::store::catalog::preflight_index_record(bytes)?;
    let fact: Fact = decode(bytes)?;
    match (&fact.declaration, key[1]) {
        (Declaration::Type { name }, TYPE) | (Declaration::Field { name, .. }, FIELD)
            if !name.trim().is_empty() && name.len() <= 255 && !name.contains('\0') => {}
        (Declaration::Deprecated, DEPRECATED) => {}
        _ => return Err(Error::InvalidInput("schema fact disagrees with its key")),
    }
    Ok(fact)
}

pub(super) fn validate_value(key: &[u8], bytes: &[u8]) -> Result<()> {
    fact(key, bytes).map(|_| ())
}

pub(super) fn validate_delta(delta: &Delta<'_>) -> Result<()> {
    let EntState::Present { value, clock } = delta.remote else {
        return if matches!(delta.remote, EntState::Missing) {
            Ok(())
        } else {
            Err(Error::AccessDenied("schema facts cannot be erased"))
        };
    };
    if clock.is_zero() {
        return Err(Error::AccessDenied("schema fact origin clock is zero"));
    }
    fact(delta.key, value)?;
    // Independent replicas may establish identical IDs/meanings concurrently.
    // Clock differences do not permit changing a declaration's meaning.
    if let EntState::Present { value: local, .. } = delta.local
        && local != value
    {
        return Err(Error::AccessDenied("schema identity or creation binding changed"));
    }
    Ok(())
}

// Legacy fact keys occupy three consecutive index prefixes. A current-only
// volume pays one seek per repair batch, regardless of how many entries changed.
pub(super) fn present<S: Storage>(local: &LocalIndexes<'_, '_, S>) -> Result<bool> {
    Ok(local
        .source_iter_from(&[META_BYTE, TYPE])
        .next()
        .transpose()?
        .is_some_and(|(key, _)| is_key(&key)))
}

struct Validation {
    schema: Schema,
    creation: [u8; 32],
    clock: kvdb::Clock,
    charge: usize,
    facts: usize,
    pending: bool,
}

impl Validation {
    fn new(entry: EntryId, declaration: SourceValue<'_>) -> Result<Self> {
        let (clock, bytes) = declaration;
        let (kind, body) = stored_kind(bytes)?;
        if kind != LEGACY_DATABASE_TAG {
            return Err(Error::AccessDenied("schema facts require a legacy database birth"));
        }
        let charge =
            admitted_charge(16 * 1024, crate::store::catalog::index_record_charge(bytes)?)?;
        let schema = body.fields(record::Mode::Write, &[1])?.required(1, record::Mode::Write)?;
        Ok(Self {
            schema,
            clock,
            creation: creation_digest(entry, clock, bytes),
            charge,
            facts: 0,
            pending: false,
        })
    }

    fn observe(&mut self, key: &[u8], clock: kvdb::Clock, bytes: &[u8]) -> Result<()> {
        self.facts += 1;
        if self.facts > MAX_FACTS {
            return Err(Error::LimitExceeded);
        }
        // This complete decoder charge coexists with prior retained schema.
        // It is released before parsing the next fact, never retained per row.
        admitted_charge(self.charge, crate::store::catalog::index_record_charge(bytes)?)?;
        let fact = fact(key, bytes)?;
        let (resident, name_bytes) = match &fact.declaration {
            Declaration::Type { name } => (TYPE_RESIDENT_BYTES, name.len()),
            Declaration::Field { name, .. } => (FIELD_RESIDENT_BYTES, name.len()),
            Declaration::Deprecated => (FIELD_RESIDENT_BYTES, 0),
        };
        self.charge = admitted_charge(self.charge, resident + 4 * name_bytes)?;
        if fact.creation != self.creation || clock <= self.clock {
            return Err(Error::AccessDenied("schema fact does not follow its entry creation"));
        }
        let type_id = Id::from_bytes(key[17..33].try_into().expect("validated schema type width"));
        match fact.declaration {
            Declaration::Type { name } => self.add_type(type_id, name)?,
            Declaration::Field { name, value_type, repeated } => {
                let field = Id::from_bytes(key[33..49].try_into().expect("validated field width"));
                self.add_field(
                    type_id,
                    field,
                    FieldDeclaration { name, value_type, repeated, deprecated: false },
                )?;
            }
            Declaration::Deprecated => match self.schema.types.get_mut(&type_id) {
                Some(declaration) if key.len() == 33 => declaration.deprecated = true,
                Some(declaration) => {
                    let field =
                        Id::from_bytes(key[33..49].try_into().expect("validated field width"));
                    if let Some(field) = declaration.fields.get_mut(&field) {
                        field.deprecated = true;
                    } else {
                        self.pending = true;
                    }
                }
                None => self.pending = true,
            },
        }
        Ok(())
    }

    fn add_type(&mut self, id: Id, name: String) -> Result<()> {
        if let Some(current) = self.schema.types.get(&id) {
            if current.name != name {
                return Err(Error::AccessDenied("established type meaning changed"));
            }
        } else {
            self.schema
                .types
                .insert(id, TypeDeclaration { name, deprecated: false, fields: BTreeMap::new() });
        }
        Ok(())
    }

    fn add_field(&mut self, type_id: Id, field: Id, declaration: FieldDeclaration) -> Result<()> {
        let Some(current) = self.schema.types.get_mut(&type_id) else {
            self.pending = true;
            return Ok(());
        };
        if let Some(previous) = current.fields.get(&field) {
            if previous.name != declaration.name
                || previous.value_type != declaration.value_type
                || previous.repeated != declaration.repeated
            {
                return Err(Error::AccessDenied("established field meaning changed"));
            }
        } else {
            current.fields.insert(field, declaration);
        }
        Ok(())
    }
}

#[cfg(any(target_arch = "wasm32", feature = "local-store"))]
impl<S: Storage> IndexSnapshot<'_, S> {
    #[cfg(all(not(target_arch = "wasm32"), feature = "local-store"))]
    pub(crate) fn legacy_object_schema(&self, entry: EntryId) -> Result<Option<Schema>> {
        use namespace::source::cut::current::Record;
        let selected = Record::read(&self.tx, entry)?.ok_or(Error::NotFound("qualified entry"))?;
        let (clock, birth) = selected.birth.read(&self.tx)?;
        self.read_legacy_object_schema(entry, (clock, &birth))
    }

    pub(crate) fn source_legacy_object_schema(&self, entry: EntryId) -> Result<Option<Schema>> {
        use namespace::source::cut::Sources;
        let (clock, birth) = self
            .tx
            .source(&entry_key(entry), MAX_ENTRY_RECORD_BYTES)?
            .ok_or(Error::NotFound("entry source"))?;
        self.read_legacy_object_schema(entry, (clock, &birth))
    }

    fn read_legacy_object_schema(
        &self,
        entry: EntryId,
        birth: SourceValue<'_>,
    ) -> Result<Option<Schema>> {
        if stored_kind(birth.1)?.0 != LEGACY_DATABASE_TAG {
            return Ok(None);
        }
        let mut validation = Validation::new(entry, birth)?;
        for kind in [TYPE, FIELD, DEPRECATED] {
            let prefix = meta_key(kind, entry);
            for item in self.tx.iter_from(&prefix) {
                let (key, _) = item?;
                if !key.starts_with(&prefix) {
                    break;
                }
                let (clock, bytes) = self
                    .tx
                    .get_with_clock(&key)?
                    .ok_or(Error::corrupt("schema fact is missing"))?;
                validation.observe(&key, clock, &bytes)?;
            }
        }
        if validation.pending {
            return Err(Error::NotFound("retained object schema is incomplete"));
        }
        validation.schema.validate()?;
        Ok(Some(validation.schema))
    }
}

pub(super) fn encode_copy(entry: &EntryInfo, schema: &Schema) -> Result<Vec<u8>> {
    entry.validate()?;
    if !matches!(entry.kind, EntryKind::KvDb {}) || entry.protocol != Some(DatabaseProtocol::Kvdb) {
        return Err(Error::InvalidInput("legacy database requires the KV protocol"));
    }
    schema.validate()?;
    let mut kind = Vec::new();
    record::variant(&mut kind, LEGACY_DATABASE_TAG);
    record::put(&mut kind, 1, schema)?;
    let mut bytes = record::MAGIC.to_vec();
    bytes.push(record::STRUCT);
    record::put(&mut bytes, 1, &entry.namespace)?;
    record::put(&mut bytes, 2, &entry.origin)?;
    record::put(&mut bytes, 3, &entry.initial_permissions)?;
    record::put(&mut bytes, 4, &entry.created_revision)?;
    record::put(&mut bytes, 5, &entry.name)?;
    record::put_raw(&mut bytes, 6, &kind)?;
    record::put(&mut bytes, 7, &entry.protocol)?;
    if bytes.len() > MAX_ENTRY_RECORD_BYTES {
        return Err(Error::LimitExceeded);
    }
    Ok(bytes)
}

pub(super) fn validate_bindings<S: Storage>(
    local: &LocalIndexes<'_, '_, S>,
    entry: EntryId,
    birth: SourceValue<'_>,
) -> Result<()> {
    // Facts can arrive before their birth or type. Check immutable meanings
    // when those dependencies become available, without exposing a schema API.
    let mut state = None;
    for kind in [TYPE, FIELD, DEPRECATED] {
        let prefix = meta_key(kind, entry);
        for item in local.source_iter_from(&prefix) {
            let (key, _) = item?;
            if !key.starts_with(&prefix) {
                break;
            }
            let validation = match &mut state {
                Some(validation) => validation,
                None => state.insert(Validation::new(entry, birth)?),
            };
            let (clock, bytes) = local
                .source_get_with_clock(&key)?
                .ok_or(Error::corrupt("schema fact is missing"))?;
            validation.observe(&key, clock, &bytes)?;
        }
    }
    if let Some(validation) = state {
        validation.schema.validate()?;
    }
    Ok(())
}
