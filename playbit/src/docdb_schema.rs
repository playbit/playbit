//! The ordered JSON declarations and Rust generator shared by the desktop editor and schema-gen.

mod generator;
pub use generator::generate_rust;

use serde::{Deserialize, Serialize, de};
use serde_json::value::RawValue;
use std::{collections::BTreeMap, fmt, fs, io, io::Read, path::Path};

pub const MAX_BYTES: usize = crate::package::DOCDB_SCHEMA_MAX_BYTES;
pub const EXTENSION: &str = crate::package::DOCDB_SCHEMA_EXTENSION;
#[cfg(feature = "desktop")]
pub(crate) const MAX_NAME_BYTES: usize = 255;

#[cfg(feature = "desktop")]
pub(crate) fn project_schema(source: &Path) -> Option<std::path::PathBuf> {
    let path = source.join("src/schema.pbdoc-schema");
    path.is_file().then_some(path)
}

pub type Schema = Vec<Declaration>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "Properties")]
pub struct Declaration {
    pub name: String,
    pub mode: Mode,
    pub fields: Vec<Field>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Box<RawValue>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "Properties")]
pub struct Field {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: FieldKind,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Box<RawValue>>,
}

// Read each object member directly from the JSON decoder. Serde's flatten
// deserializer buffers into generic values, which loses raw numeric tokens.
struct Properties(BTreeMap<String, Box<RawValue>>);

impl<'de> Deserialize<'de> for Properties {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> de::Visitor<'de> for Visitor {
            type Value = Properties;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a schema object")
            }

            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Properties, A::Error> {
                let mut properties = BTreeMap::new();
                while let Some((key, value)) = entries.next_entry::<String, Box<RawValue>>()? {
                    if properties.insert(key.clone(), value).is_some() {
                        return Err(de::Error::custom(format!("duplicate property {key}")));
                    }
                }
                Ok(Properties(properties))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

impl Properties {
    fn take<T: de::DeserializeOwned>(&mut self, key: &str) -> Result<T, String> {
        let raw = self.0.remove(key).ok_or_else(|| format!("missing property {key}"))?;
        serde_json::from_str(raw.get()).map_err(|error| format!("invalid {key}: {error}"))
    }
}

impl TryFrom<Properties> for Declaration {
    type Error = String;

    fn try_from(mut properties: Properties) -> Result<Self, String> {
        Ok(Self {
            name: properties.take("name")?,
            mode: properties.take("mode")?,
            fields: properties.take("fields")?,
            extra: properties.0,
        })
    }
}

impl TryFrom<Properties> for Field {
    type Error = String;

    fn try_from(mut properties: Properties) -> Result<Self, String> {
        Ok(Self {
            key: properties.take("key")?,
            kind: properties.take("type")?,
            extra: properties.0,
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    Root,
    Anon,
    Table,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FieldKind {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    Bytes,
    Utf8String,
    RichTextDocument,
    ListOfLinks,
    ListOfI8,
    ListOfI16,
    ListOfI32,
    ListOfI64,
    ListOfU8,
    ListOfU16,
    ListOfU32,
    ListOfU64,
}

impl FieldKind {
    pub fn is_scalar(self) -> bool {
        matches!(
            self,
            Self::I8
                | Self::I16
                | Self::I32
                | Self::I64
                | Self::U8
                | Self::U16
                | Self::U32
                | Self::U64
        )
    }
}

pub fn decode(bytes: &[u8]) -> io::Result<Schema> {
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::other("The schema exceeds the 1 MiB limit."));
    }
    Ok(serde_json::from_slice(bytes)?)
}

pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    check_path(path)?;
    read_json(path)
}

fn read_json(path: &Path) -> io::Result<Vec<u8>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Select a regular JSON file."));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::other("The schema exceeds the 1 MiB limit."));
    }
    Ok(bytes)
}

#[cfg(feature = "desktop")]
pub(crate) fn read_for_inspection(path: &Path) -> io::Result<Schema> {
    if path.extension().is_none_or(|extension| {
        !extension.eq_ignore_ascii_case("json") && !extension.eq_ignore_ascii_case(EXTENSION)
    }) {
        return Err(io::Error::other("Choose a .json or .pbdoc-schema file."));
    }
    decode_for_inspection(&read_json(path)?)
}

#[cfg(feature = "desktop")]
pub(crate) fn decode_for_inspection(bytes: &[u8]) -> io::Result<Schema> {
    let schema = decode(bytes)?;
    if schema.iter().any(|declaration| {
        declaration.name.len() > MAX_NAME_BYTES
            || declaration.fields.iter().any(|field| field.key.len() > MAX_NAME_BYTES)
    }) {
        return Err(io::Error::other("Schema type and field names are limited to 255 bytes."));
    }
    Ok(schema)
}

pub fn check_path(path: &Path) -> io::Result<()> {
    if path.extension().is_none_or(|extension| !extension.eq_ignore_ascii_case(EXTENSION)) {
        return Err(io::Error::other(format!("Schema files must end in .{EXTENSION}.")));
    }
    Ok(())
}
