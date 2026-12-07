//! Private value codec and accounting for legacy object replica validation.
use super::{Error, Id, Result, record};
use record::{BYTES, Mode, View};
use serde::{
    Deserialize, Serialize,
    de::{SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{collections::BTreeMap, fmt, mem::size_of};

// Released v0.1.6 object limits. Ordinary KV and guest ABI limits are separate.
pub(super) const MAX_FIELDS: usize = 256;
const MAX_VALUES: usize = 4096;
const MAX_DATA_BYTES: usize = 1024 * 1024;
const MAX_SCRATCH_BYTES: usize = 16 * 1024 * 1024;
// Charge BTree growth and the host's historical field-vector overlap.
const FIELD_SCRATCH_BYTES: usize = 4096;

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case", deny_unknown_fields)]
enum Value {
    Text(String),
    Boolean(bool),
    Integer(i64),
    Float(f64),
    Bytes(Vec<u8>),
    File { volume_id: Id, entry_id: crate::store::EntryId },
    Reference { volume_id: Id, database_id: crate::store::EntryId, object_id: Id },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditStamp {
    pub(super) clock: u64,
    pub(super) device_id: Id,
}
impl EditStamp {
    pub(super) fn read(value: View<'_>) -> Result<Self> {
        let fields = value.fields(Mode::Write, &[1, 2])?;
        Ok(Self {
            clock: fields.required(1, Mode::Write)?,
            device_id: fields.required(2, Mode::Write)?,
        })
    }
}

#[derive(Serialize)]
pub(super) struct FieldCell {
    pub(super) stamp: EditStamp,
    values: Option<Vec<Value>>,
}
impl FieldCell {
    pub(super) fn same_values(&self, other: &Self) -> bool {
        self.values == other.values
    }
}

pub(super) struct ObjectFields {
    pub(super) object_id: Id,
    // Require the released type field even though local raw inspection does not use it.
    pub(super) _type_id: Id,
    pub(super) fields: BTreeMap<Id, FieldCell>,
}

pub(super) struct Scratch {
    used: usize,
}
impl Scratch {
    pub(super) fn new(fields: usize) -> Result<Self> {
        let mut scratch = Scratch { used: 0 };
        let fields = fields.checked_mul(2 * size_of::<Id>()).ok_or(Error::LimitExceeded)?;
        scratch.charge(2 * size_of::<ObjectFields>() + 32 + 2 * MAX_DATA_BYTES)?;
        scratch.charge(fields)?;
        Ok(scratch)
    }

    fn check(&self, bytes: usize) -> Result<usize> {
        self.used.checked_add(bytes).filter(|n| *n <= MAX_SCRATCH_BYTES).ok_or(Error::LimitExceeded)
    }
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.used = self.check(bytes)?;
        Ok(())
    }
    pub(super) fn raw(&self, length: usize, overhead: usize) -> Result<usize> {
        let charge = length
            .checked_mul(3)
            .and_then(|n| n.checked_add(overhead))
            .ok_or(Error::LimitExceeded)?;
        self.check(charge)?;
        Ok(charge)
    }
}

impl Value {
    fn read(value: View<'_>) -> Result<Self> {
        let (tag, body) = value.variant()?;
        let fields = body.fields(
            Mode::Write,
            match tag {
                6 => &[1, 2],
                7 => &[1, 2, 3],
                _ => &[1],
            },
        )?;
        match tag {
            1 => Ok(Self::Text(fields.required(1, Mode::Write)?)),
            2 => Ok(Self::Boolean(fields.required(1, Mode::Write)?)),
            3 => Ok(Self::Integer(fields.required(1, Mode::Write)?)),
            4 => Ok(Self::Float(fields.required(1, Mode::Write)?)),
            5 => Ok(Self::Bytes(fields.get(1)?.body(BYTES)?.to_vec())),
            6 => Ok(Self::File {
                volume_id: fields.required(1, Mode::Write)?,
                entry_id: fields.required(2, Mode::Write)?,
            }),
            7 => Ok(Self::Reference {
                volume_id: fields.required(1, Mode::Write)?,
                database_id: fields.required(2, Mode::Write)?,
                object_id: fields.required(3, Mode::Write)?,
            }),
            _ => Err(Error::InvalidInput("unsupported client record variant")),
        }
    }
}

/// Retain the released aggregate output and decoding ceilings for a whole object.
/// The JSON accounting is part of legacy admission even though the backing is PBR.
pub(super) fn validate_record(record: &ObjectFields) -> Result<()> {
    if record.fields.len() > MAX_FIELDS {
        return Err(Error::LimitExceeded);
    }
    let mut packed = PackedBudget::new();
    for cell in record.fields.values() {
        packed.add(cell)?;
    }
    let mut scratch = Scratch::new(record.fields.len())?;
    let mut values = 0;
    for cell in record.fields.values() {
        let mut count = EncodedLength { bytes: 0, limit: MAX_SCRATCH_BYTES / 3 };
        serde_json::to_writer(&mut count, cell).map_err(|_| Error::LimitExceeded)?;
        scratch.raw(count.bytes, FIELD_SCRATCH_BYTES)?;
        let mut raw = Vec::with_capacity(count.bytes);
        serde_json::to_writer(&mut raw, cell)
            .map_err(|_| Error::Internal("could not encode an object field cell"))?;
        assert_eq!(raw.len(), count.bytes, "immutable cell encoding has its admitted length");
        decode_cell(&raw, &mut scratch, &mut values)?;
    }
    Ok(())
}
struct EncodedLength {
    bytes: usize,
    limit: usize,
}
impl std::io::Write for EncodedLength {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes = encoded_length(self.bytes, bytes.len(), self.limit)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn encoded_length(before: usize, added: usize, limit: usize) -> Option<usize> {
    before.checked_add(added).filter(|length| *length <= limit)
}

/// Released packed output sizes. An overlay can charge its own distinct
/// fields before retaining them, since every one contributes to the final object.
pub(super) struct PackedBudget {
    bytes: usize,
    values: usize,
}
impl PackedBudget {
    pub(super) fn new() -> Self {
        Self { bytes: 36 + 5, values: 0 }
    }

    pub(super) fn add(&mut self, cell: &FieldCell) -> Result<()> {
        self.bytes = encoded_length(self.bytes, 17, MAX_DATA_BYTES).ok_or(Error::LimitExceeded)?;
        let Some(items) = &cell.values else {
            return Ok(());
        };
        self.values =
            encoded_length(self.values, items.len(), MAX_VALUES).ok_or(Error::LimitExceeded)?;
        self.bytes = encoded_length(self.bytes, 4, MAX_DATA_BYTES).ok_or(Error::LimitExceeded)?;
        for value in items {
            let length = match value {
                Value::Text(value) => value.len(),
                Value::Bytes(value) => value.len(),
                Value::Boolean(_) => 1,
                Value::Integer(_) => 8,
                Value::Float(value) if value.is_finite() => 8,
                Value::Float(_) => {
                    return Err(Error::corrupt(
                        "object field contains a nonfinite floating point number",
                    ));
                }
                Value::Reference { .. } => 47,
                Value::File { .. } => 31,
            };
            self.bytes = encoded_length(self.bytes, 5 + length, MAX_DATA_BYTES)
                .ok_or(Error::LimitExceeded)?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCell<'a> {
    stamp: EditStamp,
    #[serde(borrow)]
    values: Option<&'a RawValue>,
}

struct CountValues<'a>(&'a mut bool);
impl<'de> Visitor<'de> for CountValues<'_> {
    type Value = usize;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("field values")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> std::result::Result<usize, A::Error> {
        let mut count = 0;
        while sequence.next_element::<&RawValue>()?.is_some() {
            count += 1;
            if count > MAX_VALUES {
                *self.0 = true;
                return Err(serde::de::Error::custom("query value limit"));
            }
        }
        Ok(count)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredValueKind {
    Text,
    Boolean,
    Integer,
    Float,
    Bytes,
    File,
    Reference,
}

#[derive(Deserialize)]
struct RawStoredValue<'a> {
    kind: StoredValueKind,
    #[serde(borrow)]
    value: &'a RawValue,
}

fn decode_value(raw: &RawValue) -> std::result::Result<Value, serde_json::Error> {
    // Decode the envelope without buffering serde Content: JSON member order
    // must not turn a byte array into a large intermediate vector of enums.
    let value: RawStoredValue<'_> = serde_json::from_str(raw.get())?;
    let body = value.value.get();
    Ok(match value.kind {
        StoredValueKind::Text => Value::Text(serde_json::from_str(body)?),
        StoredValueKind::Boolean => Value::Boolean(serde_json::from_str(body)?),
        StoredValueKind::Integer => Value::Integer(serde_json::from_str(body)?),
        StoredValueKind::Float => Value::Float(serde_json::from_str(body)?),
        StoredValueKind::Bytes => Value::Bytes(serde_json::from_str(body)?),
        StoredValueKind::File => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct File {
                volume_id: Id,
                entry_id: crate::store::EntryId,
            }
            let file: File = serde_json::from_str(body)?;
            Value::File { volume_id: file.volume_id, entry_id: file.entry_id }
        }
        StoredValueKind::Reference => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Reference {
                volume_id: Id,
                database_id: crate::store::EntryId,
                object_id: Id,
            }
            let reference: Reference = serde_json::from_str(body)?;
            Value::Reference {
                volume_id: reference.volume_id,
                database_id: reference.database_id,
                object_id: reference.object_id,
            }
        }
    })
}

struct DecodeValues(usize);
impl<'de> Visitor<'de> for DecodeValues {
    type Value = Vec<Value>;
    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("field values")
    }
    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut sequence: A,
    ) -> std::result::Result<Vec<Value>, A::Error> {
        let mut values = Vec::with_capacity(self.0);
        while let Some(raw) = sequence.next_element::<&RawValue>()? {
            // The immutable raw sequence was counted before reserving storage.
            if values.len() == self.0 {
                return Err(serde::de::Error::custom("changed field values"));
            }
            values.push(decode_value(raw).map_err(serde::de::Error::custom)?);
        }
        Ok(values)
    }
}

fn decode_cell(raw: &[u8], scratch: &mut Scratch, total_values: &mut usize) -> Result<FieldCell> {
    use serde::Deserializer;
    // Native ValueRef borrows redb's read guard. Web already caps/copies one
    // storage value. Charge raw bytes three times before parsing: that web copy,
    // retained strings/byte vectors, and temporary JSON escape/copy space.
    // Native guards borrow their bytes; no new raw copy is made here.
    let raw_charge = scratch.raw(raw.len(), FIELD_SCRATCH_BYTES)?;
    let cell: RawCell<'_> = serde_json::from_slice(raw).map_err(Error::decode::<RawCell>)?;
    let values = if let Some(raw_values) = cell.values {
        let mut exceeded = false;
        let count = serde_json::Deserializer::from_str(raw_values.get())
            .deserialize_seq(CountValues(&mut exceeded))
            .map_err(|_| {
                if exceeded {
                    Error::LimitExceeded
                } else {
                    Error::corrupt("invalid object field value sequence")
                }
            })?;
        *total_values += count;
        if *total_values > MAX_VALUES {
            return Err(Error::LimitExceeded);
        }
        // Reserve both store and host vectors while values move between them;
        // the per-field charge includes map/field bookkeeping and parser state.
        let charge = raw_charge + count * size_of::<Value>() * 2;
        scratch.charge(charge)?;
        Some(
            serde_json::Deserializer::from_str(raw_values.get())
                .deserialize_seq(DecodeValues(count))
                .map_err(|_| Error::corrupt("invalid object field values"))?,
        )
    } else {
        scratch.charge(raw_charge)?;
        None
    };
    Ok(FieldCell { stamp: cell.stamp, values })
}

/// Binary storage projection charges raw scratch and value containers before
/// allocating. Unselected cells stay borrowed in their original record.
pub(super) fn decode_record_cell(
    raw: crate::store::catalog::record::View<'_>,
    scratch: &mut Scratch,
    total_values: &mut usize,
) -> Result<FieldCell> {
    let raw_charge = scratch.raw(raw.0.len(), FIELD_SCRATCH_BYTES)?;
    let fields = raw.fields(Mode::Write, &[1, 2])?;
    let values = fields.get(2)?;
    let count = if values.0 == [record::NULL] { 0 } else { values.sequence()?.count()? };
    *total_values = total_values.checked_add(count).ok_or(Error::LimitExceeded)?;
    if *total_values > MAX_VALUES {
        return Err(Error::LimitExceeded);
    }
    scratch.charge(
        raw_charge.checked_add(count * size_of::<Value>() * 2).ok_or(Error::LimitExceeded)?,
    )?;
    let values = if values.0 == [record::NULL] {
        None
    } else {
        let mut result = Vec::with_capacity(count);
        let mut sequence = values.sequence()?;
        while let Some(value) = sequence.next_value()? {
            result.push(Value::read(value)?);
        }
        Some(result)
    };
    Ok(FieldCell { stamp: EditStamp::read(fields.get(1)?)?, values })
}
