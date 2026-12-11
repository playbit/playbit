//! Bloblog completions encode directly into admitted caller storage.
use super::DataResult;
use super::{DataCall, DataOperation};
use crate::runtime::host::{HostError, HostResult};
use playbit_api::abi::bloblog as abi;

impl DataCall {
    pub(super) fn validate_bloblog_result(&self, result: &DataResult) -> HostResult<()> {
        let log = self.operation.entry_id().ok_or(HostError::Internal)?;
        let entry = crate::store::EntryId::from_bytes(log).map_err(|_| HostError::Internal)?;
        let volume = crate::store::Id::from_bytes(self.volume);
        match (&self.operation, result) {
            (DataOperation::BloblogAppend { .. }, DataResult::BloblogAppended(cursor))
                if cursor.matches_log(volume, entry) =>
            {
                Ok(())
            }
            (
                DataOperation::BloblogReadChunk { cursor, offset, .. },
                DataResult::BloblogFrame(frame),
            ) => {
                let page = abi::decode_page(frame).map_err(|_| HostError::Internal)?;
                use crate::store::bloblog::Cursor;
                let (v, l, replica, _, id) =
                    Cursor::fields(page.cursor).map_err(|_| HostError::Internal)?;
                if (v, l) != (volume, entry) || page.entries.clone().any(|e| e.log != log) {
                    return Err(HostError::Internal);
                }
                let expected = if let Some(cursor) = cursor {
                    let (_, _, previous_replica, ..) =
                        Cursor::fields(cursor.as_str()).map_err(|_| HostError::Internal)?;
                    if replica == previous_replica { *offset } else { 0 }
                } else {
                    0
                };
                if let Some(last) = page.entries.last() {
                    if last.id != *id.as_bytes()
                        || last.offset != expected
                        || (expected != 0
                            && !cursor.as_ref().is_some_and(|c| c.as_str() == page.cursor))
                    {
                        return Err(HostError::Internal);
                    }
                } else if expected != 0 {
                    return Err(HostError::Internal);
                }
                Ok(())
            }
            (DataOperation::InspectBloblog { .. }, DataResult::BloblogCachedEnd) => Ok(()),
            (
                DataOperation::BloblogRead { .. } | DataOperation::InspectBloblog { .. },
                DataResult::BloblogPage(page),
            ) => {
                if page.entries.len() > crate::store::bloblog::PAGE_ENTRIES
                    || page.entries.iter().any(|value| value.log != entry)
                    || (page.more && page.entries.is_empty())
                    || !page.cursor.matches_log(volume, entry)
                {
                    return Err(HostError::Internal);
                }
                let bytes = crate::store::bloblog::encoded_len(&page.entries)
                    .map_err(|_| HostError::Internal)?;
                if page.entries.len() > 1 && bytes > crate::store::bloblog::PAGE_BYTES {
                    return Err(HostError::Internal);
                }
                Ok(())
            }
            _ => Err(HostError::Internal),
        }
    }
}

impl DataResult {
    pub(crate) fn bloblog_bytes(&self) -> HostResult<&[u8]> {
        match self {
            Self::BloblogAppended(cursor) => Ok(cursor.as_str().as_bytes()),
            Self::BloblogFrame(frame) => Ok(frame),
            _ => Err(HostError::Internal),
        }
    }
}
