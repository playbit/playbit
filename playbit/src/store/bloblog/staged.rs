//! A verified canonical singleton backed by a private file or an immutable AP object.
use super::{ENTRY_HEADER_BYTES, EntryHeader, EntryId, Error, Result, entry_hasher};
use crate::store::local::io;
use kvdb::ValueRead;
use std::{fs::File, io::Write, os::unix::fs::FileExt};

pub struct StagedEntry {
    header: EntryHeader,
    record: File,
}

impl StagedEntry {
    pub(crate) fn receive(
        scratch: &std::path::Path,
        header: EntryHeader,
        chunks: impl Iterator<Item = Vec<u8>>,
    ) -> Result<Self> {
        (4 + ENTRY_HEADER_BYTES).checked_add(header.length as usize).ok_or(Error::LimitExceeded)?;
        let mut record = crate::store::local::sync_file(scratch)?;
        record.write_all(&1u32.to_le_bytes()).map_err(io)?;
        record.write_all(&header.encode()).map_err(io)?;
        let mut hash = entry_hasher(header.log, header.clock, header.nonce);
        let mut left = header.length as usize;
        for chunk in chunks {
            left = left.checked_sub(chunk.len()).ok_or(Error::LimitExceeded)?;
            record.write_all(&chunk).map_err(io)?;
            hash.update(&chunk);
        }
        if left != 0 || hash.finalize().as_bytes()[..16] != *header.id.as_bytes() {
            return Err(Error::corrupt("incomplete or corrupt staged bloblog entry"));
        }
        Ok(Self { header, record })
    }

    /// Verify an immutable singleton file and return the digest of its complete canonical encoding.
    pub fn open(record: File, log: EntryId) -> Result<(Self, blake3::Hash)> {
        let mut prefix = [0; 4 + ENTRY_HEADER_BYTES];
        record.read_exact_at(&mut prefix, 0).map_err(io)?;
        let header = EntryHeader::decode(prefix[4..].try_into().expect("entry header width"))?;
        let length = prefix.len() as u64 + u64::from(header.length);
        if prefix[..4] != 1u32.to_le_bytes()
            || header.log != log
            || record.metadata().map_err(io)?.len() != length
        {
            return Err(Error::corrupt("invalid singleton bloblog object"));
        }
        usize::try_from(length).map_err(|_| Error::LimitExceeded)?;

        let mut object = blake3::Hasher::new();
        object.update(&prefix);
        let mut entry = entry_hasher(log, header.clock, header.nonce);
        let staged = Self { header, record };
        staged.visit_payload(|bytes| {
            object.update(bytes);
            entry.update(bytes);
        })?;
        if entry.finalize().as_bytes()[..16] != *header.id.as_bytes() {
            return Err(Error::corrupt("invalid bloblog object entry digest"));
        }
        Ok((staged, object.finalize()))
    }

    pub fn header(&self) -> EntryHeader {
        self.header
    }

    pub fn visit_payload(&self, mut visit: impl FnMut(&[u8])) -> Result<()> {
        let mut buffer = vec![0; (self.header.length as usize).min(128 * 1024)];
        let mut offset = (4 + ENTRY_HEADER_BYTES) as u64;
        let end = offset + u64::from(self.header.length);
        while offset < end {
            let n = (end - offset).min(buffer.len() as u64) as usize;
            self.record.read_exact_at(&mut buffer[..n], offset).map_err(io)?;
            visit(&buffer[..n]);
            offset += n as u64;
        }
        Ok(())
    }

    pub fn apply_committed<S: kvdb::Storage>(&self, log: &super::Log<'_, S>) -> Result<bool> {
        self.apply_with(log, |_| Ok(false))
    }

    #[cfg(any(test, feature = "connected-engine"))]
    pub(crate) fn apply<S: kvdb::Storage>(
        &self,
        log: &super::Log<'_, S>,
        receipt: super::ApReceipt<'_>,
    ) -> Result<bool> {
        self.apply_with(log, |tx| {
            log.record_receipt(tx, std::iter::once((self.header.id, self.header.nonce)), receipt)
        })
    }

    fn apply_with<S: kvdb::Storage>(
        &self,
        log: &super::Log<'_, S>,
        evidence: impl FnOnce(&mut kvdb::WriteTxn<'_, S>) -> Result<bool>,
    ) -> Result<bool> {
        if self.header.log != log.entry || log.encryption_key.is_some() {
            return Err(Error::InvalidInput(
                "staged entry requires its unencrypted log projection",
            ));
        }
        let mut tx = log.database.begin_write(log.now)?;
        let mut arrival = tx.clock();
        let inserted = log.apply_record(&mut tx, self.header, self, &mut arrival, false)?;
        let changed = evidence(&mut tx)?;
        if inserted || changed {
            tx.commit()?;
        }
        Ok(inserted)
    }
}

impl ValueRead for StagedEntry {
    fn len(&self) -> usize {
        4 + ENTRY_HEADER_BYTES + self.header.length as usize
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> kvdb::error::Result<usize> {
        let left = self.len().checked_sub(offset).ok_or(kvdb::Error::InvalidArgument)?;
        let n = out.len().min(left);
        self.record.read_at(&mut out[..n], offset as u64).map_err(|_| kvdb::Error::Storage(8))
    }
}
