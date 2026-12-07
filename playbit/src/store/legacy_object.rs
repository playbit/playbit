//! Replication-only validation for the released kind-3 backing format.
use super::{
    Error, Id, Result,
    catalog::record::{self, Mode, View},
};
use kvdb::{Clock, Storage, WriteTxn};
use std::collections::{BTreeMap, BTreeSet};

mod values;
use values::{EditStamp, FieldCell, MAX_FIELDS, ObjectFields, Scratch};

const MAX_STORED_RECORD_BYTES: usize = 4 * 1024 * 1024;
const MAX_CHANGED_OBJECTS: usize = 64;

struct Creation {
    creator: Id,
    stamp: EditStamp,
    record: ObjectFields,
}

struct Field {
    creation: [u8; 32],
    cell: FieldCell,
}

/// Collect only the objects touched by one admitted live delta.
pub fn track_legacy_object(objects: &mut BTreeSet<Id>, object: Id) -> Result<()> {
    if objects.len() == MAX_CHANGED_OBJECTS && !objects.contains(&object) {
        return Err(Error::LimitExceeded);
    }
    objects.insert(object);
    Ok(())
}

fn creation_key(object: Id) -> [u8; 23] {
    let mut key = [0; 23];
    key[..7].copy_from_slice(b"object/");
    key[7..].copy_from_slice(object.as_bytes());
    key
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Key {
    Creation(Id),
    Field(Id, Id),
    Retired(Id),
}
impl Key {
    fn object(self) -> Id {
        match self {
            Self::Creation(id) | Self::Field(id, _) | Self::Retired(id) => id,
        }
    }
    fn parse(key: &[u8]) -> Result<Self> {
        if let Some(id) = key.strip_prefix(b"object/") {
            return Ok(Self::Creation(Id::from_bytes(
                id.try_into()
                    .map_err(|_| Error::corrupt("object creation key has the wrong ID width"))?,
            )));
        }
        let key = std::str::from_utf8(key)
            .map_err(|_| Error::corrupt("object database key is not UTF-8"))?;
        if let Some(id) = key.strip_prefix("retired/") {
            return Ok(Self::Retired(Id::parse(id)?));
        }
        if let Some(rest) = key.strip_prefix("field/")
            && let Some((object, field)) = rest.split_once('/')
        {
            return Ok(Self::Field(Id::parse(object)?, Id::parse(field)?));
        }
        Err(Error::corrupt("object database key has an unknown shape"))
    }
}

fn anchor(raw: &[u8], clock: Clock) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"playbit.object.creation\0");
    hash.update(&clock.as_u64().to_le_bytes());
    hash.update(raw);
    *hash.finalize().as_bytes()
}

fn parse_creation(raw: &[u8], scratch: &mut Scratch) -> Result<Creation> {
    if raw.len() > MAX_STORED_RECORD_BYTES {
        return Err(Error::LimitExceeded);
    }
    scratch.raw(raw.len(), 0)?;
    let header = View::record(raw)?.fields(Mode::Write, &[1, 2, 3])?;
    let object = header.get(3)?.fields(Mode::Write, &[1, 2, 3])?;
    let mut fields = BTreeMap::new();
    let mut count = 0;
    let mut values = 0;
    let mut previous = None;
    let mut tail = object.get(3)?.body(record::MAP)?;
    while !tail.is_empty() {
        count += 1;
        if count > MAX_FIELDS {
            return Err(Error::LimitExceeded);
        }
        let id =
            Id::from_bytes(record::take(tail, 0, 16)?.try_into().expect("sixteen-byte field ID"));
        if previous.is_some_and(|old| id <= old) {
            return Err(Error::corrupt("unordered object fields"));
        }
        previous = Some(id);
        let length =
            u32::from_le_bytes(record::take(tail, 16, 4)?.try_into().expect("four-byte length"))
                as usize;
        let cell = View(record::take(tail, 20, length)?);
        fields.insert(id, values::decode_record_cell(cell, scratch, &mut values)?);
        tail = &tail[20 + length..];
    }
    Ok(Creation {
        creator: header.required(1, Mode::Write)?,
        stamp: EditStamp::read(header.get(2)?)?,
        record: ObjectFields {
            object_id: object.required(1, Mode::Write)?,
            _type_id: object.required(2, Mode::Write)?,
            fields,
        },
    })
}

fn validate_creation(raw: &[u8], object: Id, clock: Clock) -> Result<Creation> {
    let mut scratch = Scratch::new(MAX_FIELDS)?;
    let creation = parse_creation(raw, &mut scratch)?;
    if creation.record.object_id != object
        || creation.stamp.clock != clock.as_u64()
        || creation.stamp.clock == 0
        || creation.stamp.device_id != creation.creator
        || creation.record.fields.values().any(|cell| cell.stamp != creation.stamp)
    {
        return Err(Error::AccessDenied("invalid immutable object creation"));
    }
    values::validate_record(&creation.record)?;
    Ok(creation)
}

fn parse_field(raw: &[u8], clock: Clock, scratch: &mut Scratch) -> Result<Field> {
    if raw.len() > MAX_STORED_RECORD_BYTES {
        return Err(Error::LimitExceeded);
    }
    scratch.raw(raw.len(), 0)?;
    let header = View::record(raw)?.fields(Mode::Write, &[1, 2])?;
    let cell = values::decode_record_cell(header.get(2)?, scratch, &mut 0)?;
    let field = Field { creation: header.required(1, Mode::Write)?, cell };
    if field.cell.stamp.clock != clock.as_u64() || clock == Clock::ZERO {
        return Err(Error::AccessDenied("invalid object field origin"));
    }
    Ok(field)
}

/// Validate accepted source records before conflict resolution. Append authorizes
/// a complete birth only; incoming values never grant their own writer authority.
pub(super) fn validate_source(
    delta: &kvdb::sync::Delta<'_>,
    writer: Option<Id>,
    append_only: bool,
) -> Result<Id> {
    use kvdb::sync::EntState;
    let key = Key::parse(delta.key)?;
    let EntState::Present { value, clock } = delta.remote else {
        return Err(Error::AccessDenied("object source deletion"));
    };
    if clock == Clock::ZERO {
        return Err(Error::AccessDenied("zero object source origin"));
    }
    if append_only && !matches!(key, Key::Creation(_)) {
        return Err(Error::AccessDenied("append requires a new complete object"));
    }
    match key {
        Key::Creation(id) => {
            let creation = validate_creation(value, id, clock)?;
            if writer.is_some_and(|writer| writer != creation.creator) {
                return Err(Error::AccessDenied("object creator provenance"));
            }
            if let EntState::Present { value: old, clock: origin } = delta.local
                && (old != value || origin != clock)
            {
                return Err(Error::AccessDenied("object creation is immutable"));
            }
            if matches!(delta.local, EntState::Deleted { .. }) {
                return Err(Error::AccessDenied("object creation cannot replace a tombstone"));
            }
        }
        Key::Field(_, _) => {
            let field = parse_field(value, clock, &mut Scratch::new(1)?)?;
            if writer.is_some_and(|writer| writer != field.cell.stamp.device_id) {
                return Err(Error::AccessDenied("object field provenance"));
            }
            if let EntState::Present { value: old, clock: origin } = delta.local {
                let old = parse_field(old, origin, &mut Scratch::new(1)?)?;
                if old.cell.stamp == field.cell.stamp && !old.cell.same_values(&field.cell) {
                    return Err(Error::AccessDenied("object edit identity has conflicting values"));
                }
            }
        }
        Key::Retired(_) if value != [1] => {
            return Err(Error::AccessDenied("object retirement is permanent"));
        }
        Key::Retired(_) => {}
    }
    Ok(key.object())
}

/// Complete dependency checks against the pending writer after reordered receipt.
/// Missing creation stays pending. Invalid bindings abort every source write.
pub(super) fn validate_pending(
    tx: &WriteTxn<'_, impl Storage>,
    objects: &BTreeSet<Id>,
) -> Result<()> {
    if objects.len() > MAX_CHANGED_OBJECTS {
        return Err(Error::LimitExceeded);
    }
    for &object in objects {
        validate_object(tx, object)?;
    }
    Ok(())
}

fn validate_object(tx: &WriteTxn<'_, impl Storage>, object: Id) -> Result<()> {
    let Some((birth, raw)) = tx.get_with_clock(creation_key(object).as_slice())? else {
        return Ok(());
    };
    let binding = anchor(&raw, birth);
    let mut creation = validate_creation(&raw, object, birth)?;
    let prefix = format!("field/{object}/");
    let mut overlay = values::PackedBudget::new();
    let mut ids: BTreeSet<Id> = creation.record.fields.keys().copied().collect();
    for item in tx.iter_from(prefix.as_bytes()) {
        let (key, _) = item?;
        if !key.starts_with(prefix.as_bytes()) {
            break;
        }
        let Key::Field(_, field_id) = Key::parse(&key)? else {
            return Err(Error::corrupt("expected an object field key"));
        };
        ids.insert(field_id);
        if ids.len() > MAX_FIELDS {
            return Err(Error::LimitExceeded);
        }
        let (clock, raw) =
            tx.get_with_clock(&key)?.ok_or(Error::corrupt("object field record is missing"))?;
        let field = parse_field(&raw, clock, &mut Scratch::new(1)?)?;
        if field.creation != binding || clock <= birth {
            return Err(Error::AccessDenied("object field creation mismatch"));
        }
        overlay.add(&field.cell)?;
        creation.record.fields.insert(field_id, field.cell);
    }
    values::validate_record(&creation.record)?;
    Ok(())
}

/// Full snapshots validate one object at a time. Source size does not multiply
/// the fixed field/materialization allowance or require an in-memory catalog.
pub(crate) fn validate_all(tx: &WriteTxn<'_, impl Storage>) -> Result<()> {
    for item in tx.iter_from(b"object/") {
        let (key, _) = item?;
        if !key.starts_with(b"object/") {
            break;
        }
        let Key::Creation(object) = Key::parse(&key)? else {
            return Err(Error::corrupt("expected an object creation key"));
        };
        validate_object(tx, object)?;
    }
    Ok(())
}
