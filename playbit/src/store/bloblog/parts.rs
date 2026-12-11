//! Large log records span ordinary kvdb values within the original transaction.
use crate::store::{Error, Result};
use kvdb::ValueRead;
use std::{borrow::Cow, cell::RefCell};

const PART_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn length(value: &[u8]) -> Option<u64> {
    let bytes: [u8; 8] = value.strip_prefix(b"BLP1")?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

pub(super) fn part_key(key: &str, index: usize) -> String {
    format!("c/{key}/{index:08x}")
}

#[cfg(all(
    not(target_arch = "wasm32"),
    feature = "connected-engine",
    any(feature = "native-runtime", feature = "wasm-runtime")
))]
pub(crate) fn prepare<'a, S: kvdb::Storage>(
    tx: &mut kvdb::WriteTxn<'_, S>,
    key: &str,
    value: &'a [u8],
) -> Result<Cow<'a, [u8]>> {
    if value.len() <= kvdb::VALUE_SIZE_MAX {
        return Ok(Cow::Borrowed(value));
    }
    for (index, bytes) in value.chunks(PART_BYTES).enumerate() {
        tx.put(part_key(key, index).as_bytes(), bytes)?;
    }
    Ok(Cow::Owned(manifest(value.len())))
}

pub(super) fn put_record<S: kvdb::Storage>(
    tx: &mut kvdb::WriteTxn<'_, S>,
    key: &str,
    stored: &dyn kvdb::ValueRead,
    arrival: kvdb::Clock,
) -> Result<()> {
    if stored.len() <= kvdb::VALUE_SIZE_MAX {
        tx.put_from_with_clock(key.as_bytes(), stored, arrival)?;
    } else {
        let mut part = vec![0; PART_BYTES];
        for (index, start) in (0..stored.len()).step_by(PART_BYTES).enumerate() {
            let len = part.len().min(stored.len() - start);
            stored.read_exact_at(start, &mut part[..len])?;
            tx.put(part_key(key, index).as_bytes(), &part[..len])?;
        }
        tx.put_with_clock(key.as_bytes(), &manifest(stored.len()), arrival)?;
    }
    Ok(())
}

fn manifest(length: usize) -> Vec<u8> {
    let mut root = b"BLP1".to_vec();
    root.extend_from_slice(&(length as u64).to_le_bytes());
    root
}

pub(super) struct Record<'a> {
    prefix: [u8; 4 + super::ENTRY_HEADER_BYTES],
    data: &'a [u8],
}

impl<'a> Record<'a> {
    pub(super) fn new(entry: &'a super::Entry, header: super::EntryHeader) -> Result<Self> {
        super::encoded_len(std::slice::from_ref(entry))?;
        let mut prefix = [0; 4 + super::ENTRY_HEADER_BYTES];
        prefix[..4].copy_from_slice(&1u32.to_le_bytes());
        prefix[4..].copy_from_slice(&header.encode());
        Ok(Self { prefix, data: &entry.data })
    }
}

impl kvdb::ValueRead for Record<'_> {
    fn len(&self) -> usize {
        self.prefix.len() + self.data.len()
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> std::result::Result<usize, kvdb::Error> {
        let bytes = if offset < self.prefix.len() {
            &self.prefix[offset..]
        } else {
            self.data.get(offset - self.prefix.len()..).ok_or(kvdb::Error::InvalidArgument)?
        };
        let n = bytes.len().min(out.len());
        out[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    }
}

/// Compare retries against pending transaction state, including earlier entries in the same batch.
pub(super) fn matches<S: kvdb::Storage>(
    tx: &kvdb::WriteTxn<'_, S>,
    key: &str,
    expected: &dyn kvdb::ValueRead,
) -> Result<bool> {
    let compare = |stored: &dyn kvdb::ValueRead, start: usize, len: usize| -> Result<()> {
        if stored.len() != len {
            return Err(Error::InvalidInput("bloblog entry identity collision"));
        }
        let mut previous = [0; 4096];
        let mut incoming = [0; 4096];
        for offset in (0..len).step_by(previous.len()) {
            let n = previous.len().min(len - offset);
            stored.read_exact_at(offset, &mut previous[..n])?;
            expected.read_exact_at(start + offset, &mut incoming[..n])?;
            if previous[..n] != incoming[..n] {
                return Err(Error::InvalidInput("bloblog entry identity collision"));
            }
        }
        Ok(())
    };

    if expected.len() <= kvdb::VALUE_SIZE_MAX {
        return tx.visit_value(key.as_bytes(), |_, stored| compare(stored, 0, expected.len()));
    }
    let found = tx.visit_value(key.as_bytes(), |_, stored| {
        let mut root = [0; 12];
        if stored.len() != root.len() {
            return Err(Error::InvalidInput("bloblog entry identity collision"));
        }
        stored.read_exact_at(0, &mut root)?;
        if length(&root) != Some(expected.len() as u64) {
            return Err(Error::corrupt("invalid bloblog part manifest"));
        }
        Ok(())
    })?;
    if found {
        for (index, start) in (0..expected.len()).step_by(PART_BYTES).enumerate() {
            let len = PART_BYTES.min(expected.len() - start);
            if !tx.visit_value(part_key(key, index).as_bytes(), |_, stored| {
                compare(stored, start, len)
            })? {
                return Err(Error::corrupt("missing bloblog part"));
            }
        }
    }
    Ok(found)
}

pub(crate) fn read<'a>(
    key: &str,
    root: &'a [u8],
    mut fetch: impl FnMut(&str, &mut Vec<u8>) -> Result<()>,
) -> Result<Cow<'a, [u8]>> {
    let Some(length) = length(root) else {
        return Ok(Cow::Borrowed(root));
    };
    let length = usize::try_from(length).map_err(|_| Error::LimitExceeded)?;
    if length <= kvdb::VALUE_SIZE_MAX {
        return Err(Error::corrupt("invalid bloblog part manifest"));
    }
    let mut bytes = Vec::new();
    for index in 0..length.div_ceil(PART_BYTES) {
        let size = (length - bytes.len()).min(PART_BYTES);
        bytes.try_reserve(size).map_err(|_| Error::LimitExceeded)?;
        let end = bytes.len() + size;
        fetch(&part_key(key, index), &mut bytes)?;
        if bytes.len() != end {
            return Err(Error::corrupt("invalid bloblog part length"));
        }
    }
    Ok(Cow::Owned(bytes))
}

type Reader<'db, S> =
    kvdb::db::ValueReader<<<S as kvdb::Storage>::Txn<'db> as kvdb::StorageTxn>::ValueReader>;

enum Source<R> {
    Value(R),
    Parts(RefCell<Option<(usize, R)>>),
}

/// A canonical record in one immutable database snapshot, optionally spread across parts.
pub(super) struct Stored<'a, 'db, S: kvdb::Storage> {
    pub(super) tx: &'a kvdb::ReadTxn<'db, S>,
    pub(super) key: &'a str,
    pub(super) len: u64,
    pub(super) arrival: Option<kvdb::Clock>,
    source: Source<Reader<'db, S>>,
}

impl<'a, 'db, S: kvdb::Storage> Stored<'a, 'db, S> {
    pub(super) fn open(tx: &'a kvdb::ReadTxn<'db, S>, key: &'a str) -> Result<Self> {
        let root = tx
            .value_reader(key.as_bytes())?
            .ok_or(Error::corrupt("referenced bloblog entry is missing"))?;
        let arrival = root.clock();
        let (len, source) = if root.len() == 12 {
            let mut manifest = [0; 12];
            root.read_exact_at(0, &mut manifest)?;
            let len = length(&manifest)
                .filter(|&n| n > kvdb::VALUE_SIZE_MAX as u64)
                .ok_or(Error::corrupt("invalid bloblog manifest"))?;
            (len, Source::Parts(RefCell::new(None)))
        } else {
            (root.len() as u64, Source::Value(root))
        };
        #[cfg(not(target_arch = "wasm32"))]
        usize::try_from(len).map_err(|_| Error::LimitExceeded)?;
        Ok(Self { tx, key, len, arrival, source })
    }

    pub(super) fn entry_bytes(&self, encrypted: bool) -> Result<u64> {
        let overhead = if encrypted { 32 } else { 4 };
        let bytes =
            self.len.checked_sub(overhead).ok_or(Error::corrupt("truncated bloblog entry"))?;
        if bytes > u64::from(u32::MAX) + super::ENTRY_HEADER_BYTES as u64 {
            return Err(Error::corrupt("invalid stored bloblog length"));
        }
        Ok(bytes)
    }

    pub(super) fn header(&self, log: super::EntryId) -> Result<super::EntryHeader> {
        let mut prefix = [0; 4 + super::ENTRY_HEADER_BYTES];
        self.read_range(0, &mut prefix)?;
        let header =
            super::EntryHeader::decode(prefix[4..].try_into().expect("entry header width"))?;
        if prefix[..4] != 1u32.to_le_bytes()
            || self.len != prefix.len() as u64 + u64::from(header.length)
            || header.log != log
            || self.key != format!("e/{log}/{}", header.id)
        {
            return Err(Error::corrupt("bloblog entry does not match its record"));
        }
        Ok(header)
    }

    pub(super) fn verify(&self, header: super::EntryHeader, scratch: &mut Vec<u8>) -> Result<()> {
        let mut hash = super::entry_hasher(header.log, header.clock, header.nonce);
        let mut offset = (4 + super::ENTRY_HEADER_BYTES) as u64;
        scratch.resize((header.length as usize).min(super::PAGE_BYTES), 0);
        while offset < self.len {
            let n = (self.len - offset).min(scratch.len() as u64) as usize;
            self.read_range(offset, &mut scratch[..n])?;
            hash.update(&scratch[..n]);
            offset += n as u64;
        }
        if hash.finalize().as_bytes()[..16] != *header.id.as_bytes() {
            return Err(Error::corrupt("invalid stored bloblog entry"));
        }
        Ok(())
    }

    pub(super) fn read_range(
        &self,
        mut offset: u64,
        mut out: &mut [u8],
    ) -> kvdb::error::Result<()> {
        if offset.checked_add(out.len() as u64).is_none_or(|end| end > self.len) {
            return Err(kvdb::Error::Corrupt);
        }
        let parts = match &self.source {
            Source::Value(value) => return value.read_exact_at(offset as usize, out),
            Source::Parts(parts) => parts,
        };
        // Repeated range reads must reuse the physical page, especially during a detached merge.
        let mut current = parts.borrow_mut();
        while !out.is_empty() {
            let index = (offset / PART_BYTES as u64) as usize;
            let base = index as u64 * PART_BYTES as u64;
            let size = (self.len - base).min(PART_BYTES as u64) as usize;
            if current.as_ref().is_none_or(|(part, _)| *part != index) {
                let key = part_key(self.key, index);
                let reader = self.tx.value_reader(key.as_bytes())?.ok_or(kvdb::Error::Corrupt)?;
                if reader.len() != size {
                    return Err(kvdb::Error::Corrupt);
                }
                *current = Some((index, reader));
            }
            let start = (offset - base) as usize;
            let n = out.len().min(size - start);
            let (chunk, rest) = out.split_at_mut(n);
            current.as_ref().expect("current part is pinned").1.read_exact_at(start, chunk)?;
            offset += n as u64;
            out = rest;
        }
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<S: kvdb::Storage> kvdb::ValueRead for Stored<'_, '_, S> {
    fn len(&self) -> usize {
        usize::try_from(self.len).expect("native record length checked at open")
    }
    fn read_at(&self, offset: usize, out: &mut [u8]) -> kvdb::error::Result<usize> {
        let remaining = self.len.checked_sub(offset as u64).ok_or(kvdb::Error::InvalidArgument)?;
        let n = remaining.min(out.len() as u64) as usize;
        self.read_range(offset as u64, &mut out[..n])?;
        Ok(n)
    }
}

pub(crate) fn remove<S: kvdb::Storage>(tx: &mut kvdb::WriteTxn<'_, S>, key: &str) -> Result<bool> {
    let Some(root) = tx.get(key.as_bytes())? else {
        return Ok(false);
    };
    let bytes = length(root.as_ref());
    drop(root);
    if let Some(bytes) = bytes {
        let size = usize::try_from(bytes).map_err(|_| Error::LimitExceeded)?;
        if size <= kvdb::VALUE_SIZE_MAX {
            return Err(Error::corrupt("invalid bloblog part manifest"));
        }
        for index in 0..size.div_ceil(PART_BYTES) {
            if !tx.del(part_key(key, index).as_bytes())? {
                return Err(Error::corrupt("missing bloblog part"));
            }
        }
    }
    Ok(tx.del(key.as_bytes())?)
}

pub(super) fn validate<S: kvdb::Storage>(
    tx: &kvdb::ReadTxn<'_, S>,
    key: &str,
    value_len: usize,
    log: super::EntryId,
) -> Result<()> {
    let (owner, number) = key
        .strip_prefix("c/")
        .and_then(|rest| rest.rsplit_once('/'))
        .ok_or(Error::corrupt("invalid bloblog part key"))?;
    let index = usize::from_str_radix(number, 16)
        .map_err(|_| Error::corrupt("invalid bloblog part index"))?;
    if tx.value_len(owner.as_bytes())? != Some(12) {
        return Err(Error::corrupt("invalid bloblog part owner"));
    }
    let root = tx.get(owner.as_bytes())?.ok_or(Error::corrupt("missing bloblog part owner"))?;
    let size = length(root.as_ref()).ok_or(Error::corrupt("invalid bloblog part owner"))?;
    let start = (index as u64).checked_mul(PART_BYTES as u64).ok_or(Error::LimitExceeded)?;
    if !owner.starts_with(&format!("e/{log}/"))
        || key != part_key(owner, index)
        || start >= size
        || value_len as u64 != (size - start).min(PART_BYTES as u64)
    {
        return Err(Error::corrupt("invalid bloblog part"));
    }
    Ok(())
}
