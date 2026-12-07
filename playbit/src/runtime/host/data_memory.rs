//! Owned capacity accounting, independent of codec and transport scratch.
use super::{DataCall, DataOperation, DataResult};
use std::mem::size_of;

fn vector<T>(values: &Vec<T>) -> Option<usize> {
    values.capacity().checked_mul(size_of::<T>())
}

impl DataCall {
    /// Includes fixed records and allocated capacity, not only used lengths.
    /// Arc control blocks and allocator metadata are executor overhead.
    pub fn retained_bytes(&self) -> Option<usize> {
        size_of::<Self>().checked_add(match &self.operation {
            DataOperation::KvKeys { after, .. } => after.as_ref().map_or(0, Vec::capacity),
            DataOperation::KvRead { key, .. } | DataOperation::KvDelete { key, .. } => {
                key.capacity()
            }
            DataOperation::KvPut { key, value, .. } => {
                key.capacity().checked_add(value.capacity())?
            }
            DataOperation::ResolveEntry { name } => name.capacity(),
            DataOperation::FileWrite { bytes, .. }
            | DataOperation::FileTransferChunk { bytes, .. } => vector(bytes)?,
            DataOperation::ChannelCommand { name, data, .. } => {
                name.capacity().checked_add(vector(data)?)?
            }
            DataOperation::BloblogAppend { blobs, .. } => blobs
                .iter()
                .try_fold(vector(blobs)?, |bytes, blob| bytes.checked_add(vector(blob)?))?,
            DataOperation::BloblogRead { cursor, .. }
            | DataOperation::InspectBloblog { cursor, .. } => {
                cursor.as_ref().map_or(0, crate::store::bloblog::Cursor::retained_bytes)
            }
            _ => 0,
        })
    }
}

impl DataResult {
    pub fn retained_bytes(&self) -> Option<usize> {
        size_of::<Self>().checked_add(match self {
            Self::KvKeys(page) => page.keys.iter().try_fold(
                vector(&page.keys)?.checked_add(page.next.as_ref().map_or(0, Vec::capacity))?,
                |bytes, key| {
                    bytes.checked_add(key.bytes.capacity())?.checked_add(key.preview.capacity())
                },
            )?,
            Self::KvRead(chunk) => vector(&chunk.bytes)?,
            Self::File(file) => vector(&file.bytes)?,
            Self::ChannelCompleted => 0,
            Self::ChannelEvents(events) => {
                events.iter().try_fold(vector(events)?, |bytes, event| {
                    use crate::session_channel::Event;
                    bytes.checked_add(match event {
                        Event::Presence { participants } => {
                            participants.iter().try_fold(vector(participants)?, |bytes, p| {
                                bytes.checked_add(
                                    p.participant.account_id.capacity()
                                        + p.participant.device_id.capacity()
                                        + p.participant.instance_id.capacity()
                                        + p.participant.build_id.capacity()
                                        + p.display_name.capacity(),
                                )
                            })?
                        }
                        Event::Message { channel, sender, message_id, data } => channel
                            .capacity()
                            .checked_add(
                                sender.account_id.capacity()
                                    + sender.device_id.capacity()
                                    + sender.instance_id.capacity()
                                    + sender.build_id.capacity(),
                            )?
                            .checked_add(message_id.capacity())?
                            .checked_add(vector(data)?)?,
                    })
                })?
            }
            Self::BloblogAppended(cursor) => cursor.retained_bytes(),
            Self::BloblogPage(page) => page.entries.iter().try_fold(
                vector(&page.entries)?.checked_add(page.cursor.retained_bytes())?,
                |bytes, entry| bytes.checked_add(vector(&entry.data)?),
            )?,
            _ => 0,
        })
    }
}

impl DataCall {
    pub fn completion_bytes(&self) -> usize {
        let call = self;
        size_of::<DataResult>()
            + match &call.operation {
                DataOperation::KvKeys { limit, .. } => {
                    *limit as usize
                        * (size_of::<crate::store::key_value::Key>()
                            + kvdb::KEY_SIZE_MAX
                            + crate::store::key_value::PREVIEW_BYTES)
                        + kvdb::KEY_SIZE_MAX
                }
                DataOperation::KvRead { limit, .. } => *limit as usize,
                DataOperation::FileRead { limit, .. } => *limit as usize,
                DataOperation::ChannelCommand { .. } => 0,
                DataOperation::ChannelEvents { .. } => {
                    use crate::session_channel as channel;
                    channel::SESSION_QUEUE_BYTES + 64 * size_of::<channel::Event>()
                }
                DataOperation::BloblogAppend { .. } => 512,
                DataOperation::BloblogRead { .. } | DataOperation::InspectBloblog { .. } => {
                    2 * crate::store::bloblog::MAX_BYTES
                        + crate::store::bloblog::MAX_BLOBS
                            * size_of::<crate::store::bloblog::Entry>()
                        + 512
                }
                _ => 0,
            }
    }
}
