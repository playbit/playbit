//! One atomically replaced File in the device-local session volume.
use crate::abi::files::{
    FILE_PUBLISHED, FILE_READ, FILE_WRITE, MAX_FILE_EXTENT, MAX_FILE_READ, MAX_FILE_WRITE,
};
use crate::abi::syscall::Error;
use crate::context::{Completion, Context, File, FileOperation, OperationHandle};
use crate::docdb::{Doc, SyncHelper};
use std::collections::VecDeque;
use std::io::{self, Read};

use super::{TransactionId, describe};

#[derive(Default)]
pub(super) struct Replica {
    pub(super) doc: Doc,
    pub(super) sync: SyncHelper,
    pub(super) cursor: Option<String>,
    pub(super) pending: VecDeque<([u8; 16], Vec<u8>)>,
    pub(super) queue_error: Option<String>,
    // All groups after this point were imported from the log.
    queued_through: usize,
}

impl Replica {
    const PACKET_BYTES: usize = 32 * 1024;

    pub(super) fn queue_edit(
        &mut self,
        context: &mut Context<'_>,
        transaction_id: [u8; 16],
    ) -> io::Result<()> {
        let mut rng = TransactionId(Some(transaction_id));
        while let Some(bytes) =
            self.sync.query_bounded(&mut self.doc, &mut rng, Self::PACKET_BYTES)?
        {
            let mut append_id = [0; 16];
            context
                .random_fill(&mut append_id)
                .map_err(|error| io::Error::other(describe(error)))?;
            self.pending.push_back((append_id, bytes));
            self.sync.confirm(true);
        }
        self.queued_through = self.doc.get_history_len();
        Ok(())
    }

    fn encode(&mut self) -> io::Result<Vec<u8>> {
        if let Some(error) = &self.queue_error {
            // An open-for-write completion can arrive after an oversized edit.
            return Err(io::Error::other(error.clone()));
        }
        let mut bytes = Vec::new();
        self.doc.serialize_all(&mut bytes, &mut TransactionId(None))?;
        // Keep the read cursor and unsent packets in the same publication as the document.
        let cursor = self.cursor.as_deref().unwrap_or_default().as_bytes();
        bytes.push(cursor.len() as u8);
        bytes.extend_from_slice(cursor);
        bytes.extend_from_slice(&(self.queued_through as u32).to_le_bytes());
        for (id, packet) in &self.pending {
            bytes.extend_from_slice(id);
            bytes.extend_from_slice(&(packet.len() as u32).to_le_bytes());
            bytes.extend_from_slice(packet);
        }
        Ok(bytes)
    }

    fn decode(mut bytes: &[u8]) -> io::Result<Self> {
        let mut doc = Doc::new();
        doc.import(&mut bytes, &mut TransactionId(None))?;
        let mut size = [0];
        bytes.read_exact(&mut size)?;
        let (cursor, rest) = bytes
            .split_at_checked(usize::from(size[0]))
            .ok_or_else(|| io::Error::other("Truncated offline cursor"))?;
        bytes = rest;
        let cursor = if cursor.is_empty() {
            None
        } else {
            Some(
                crate::abi::bloblog::cursor(cursor)
                    .map_err(|_| io::Error::other("Invalid offline cursor"))?
                    .to_owned(),
            )
        };
        let mut word = [0; 4];
        bytes.read_exact(&mut word)?;
        let queued_through = u32::from_le_bytes(word) as usize;
        let sync = SyncHelper::resume_with_peer_tail(&doc, queued_through)?;
        let mut pending = VecDeque::new();
        while !bytes.is_empty() {
            let mut id = [0; 16];
            bytes.read_exact(&mut id)?;
            bytes.read_exact(&mut word)?;
            let len = u32::from_le_bytes(word) as usize;
            if len == 0 || len > Self::PACKET_BYTES || len > bytes.len() {
                return Err(io::Error::other("Invalid offline sync packet"));
            }
            let (packet, rest) = bytes.split_at(len);
            pending.push_back((id, packet.to_vec()));
            bytes = rest;
        }
        Ok(Self { doc, sync, pending, queued_through, cursor, queue_error: None })
    }
}

enum Transfer {
    OpenRead,
    Read { file: File, bytes: Vec<u8> },
    OpenWrite,
    Write { file: File, bytes: Vec<u8>, end: usize },
    Close,
}

#[derive(Default)]
pub(super) struct Cache {
    root: Option<File>,
    active: Option<(FileOperation, Transfer)>,
    pub(super) loading: bool,
    pub(super) dirty: bool,
}

impl Cache {
    pub(super) fn load(
        &mut self,
        context: &mut Context<'_>,
        root: File,
        path: &[u8],
    ) -> Result<(), String> {
        let op = root.open(context, path, FILE_READ).map_err(describe)?;
        self.loading = true;
        self.root = Some(root);
        self.active = Some((op, Transfer::OpenRead));
        Ok(())
    }

    pub(super) fn writable(&self) -> bool {
        self.root.is_some() && !self.loading
    }

    pub(super) fn failed(&mut self) {
        if self.loading {
            // Preserve an unreadable copy and allow recovery from the shared log.
            self.root = None;
            self.loading = false;
        } else {
            self.dirty = true;
        }
    }

    pub(super) fn save_if_idle(
        &mut self,
        context: &mut Context<'_>,
        path: &[u8],
    ) -> Result<(), String> {
        if self.dirty
            && !self.loading
            && self.active.is_none()
            && let Some(root) = &self.root
        {
            let op = root.open(context, path, FILE_WRITE).map_err(describe)?;
            self.active = Some((op, Transfer::OpenWrite));
        }
        Ok(())
    }

    pub(super) fn matches(&self, handle: OperationHandle) -> bool {
        self.active.as_ref().is_some_and(|(op, _)| op.handle() == handle)
    }

    pub(super) fn complete(
        &mut self,
        context: &mut Context<'_>,
        state: &mut Replica,
    ) -> Result<(), String> {
        let (mut op, step) = self.active.take().expect("matching snapshot operation");
        self.active = Some(match step {
            Transfer::OpenRead => match op.take_open(context) {
                Ok(Completion::Pending) => (op, step),
                Err(Error::NotFound) => {
                    self.loading = false;
                    return Ok(());
                }
                Err(error) => return Err(describe(error)),
                Ok(Completion::Ready(file)) => (
                    file.read(context, 0, MAX_FILE_READ).map_err(describe)?,
                    Transfer::Read { file, bytes: Vec::new() },
                ),
            },
            Transfer::Read { file, bytes } => {
                self.active = self.read_chunk(context, op, file, bytes, state)?;
                return Ok(());
            }
            Transfer::OpenWrite => match op.take_open(context).map_err(describe)? {
                Completion::Pending => (op, step),
                Completion::Ready(file) => {
                    let bytes = state.encode().map_err(describe)?;
                    if bytes.len() > MAX_FILE_EXTENT as usize {
                        return Err("The offline copy is too large.".into());
                    }
                    let end = bytes.len().min(MAX_FILE_WRITE as usize);
                    let op = file.write(context, 0, &bytes[..end]).map_err(describe)?;
                    self.dirty = false;
                    (op, Transfer::Write { file, bytes, end })
                }
            },
            Transfer::Write { file, bytes, end } => {
                Self::write_chunk(context, op, file, bytes, end)?
            }
            Transfer::Close => match op.take_close(context).map_err(describe)? {
                Completion::Pending => (op, step),
                Completion::Ready(receipt) => {
                    if let Some(error) = receipt.error {
                        return Err(describe(error));
                    }
                    if receipt.publication != FILE_PUBLISHED {
                        return Err("The offline copy could not be saved.".into());
                    }
                    return Ok(());
                }
            },
        });
        Ok(())
    }

    fn read_chunk(
        &mut self,
        context: &mut Context<'_>,
        mut op: FileOperation,
        file: File,
        mut bytes: Vec<u8>,
        state: &mut Replica,
    ) -> Result<Option<(FileOperation, Transfer)>, String> {
        let mut buffer = vec![0; MAX_FILE_READ as usize];
        Ok(Some(match op.take_read(context, &mut buffer).map_err(describe)? {
            Completion::Pending => (op, Transfer::Read { file, bytes }),
            Completion::Ready([]) => {
                *state = Replica::decode(&bytes).map_err(describe)?;
                self.loading = false;
                return Ok(None);
            }
            Completion::Ready(part) => {
                if bytes.len() + part.len() > MAX_FILE_EXTENT as usize {
                    return Err("The offline copy is too large.".into());
                }
                bytes.extend_from_slice(part);
                let op = file.read(context, bytes.len() as u64, MAX_FILE_READ).map_err(describe)?;
                (op, Transfer::Read { file, bytes })
            }
        }))
    }

    fn write_chunk(
        context: &mut Context<'_>,
        mut op: FileOperation,
        mut file: File,
        bytes: Vec<u8>,
        end: usize,
    ) -> Result<(FileOperation, Transfer), String> {
        Ok(match op.take_write(context).map_err(describe)? {
            Completion::Pending => (op, Transfer::Write { file, bytes, end }),
            Completion::Ready(()) if end == bytes.len() => {
                (file.close(context, 0).map_err(describe)?, Transfer::Close)
            }
            Completion::Ready(()) => {
                let next = bytes.len().min(end + MAX_FILE_WRITE as usize);
                let op = file.write(context, end as u64, &bytes[end..next]).map_err(describe)?;
                (op, Transfer::Write { file, bytes, end: next })
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_a_little_list_snapshot_with_an_unacknowledged_append() {
        let mut doc = Doc::new();
        doc.mod_replace_all(b"title", b"offline edit");
        let packet = SyncHelper::default()
            .query(&mut doc, &mut TransactionId(Some([7; 16])))
            .expect("one local transaction");

        // Little List originally appended this trailer to Doc::serialize_all.
        let mut bytes = Vec::new();
        doc.serialize_all(&mut bytes, &mut TransactionId(None)).expect("committed document");
        let id = [9; 16];
        let mut trailer = vec![3, b'a', b'b', b'c'];
        trailer.extend_from_slice(&1u32.to_le_bytes());
        trailer.extend_from_slice(&id);
        trailer.extend_from_slice(&(packet.len() as u32).to_le_bytes());
        trailer.extend_from_slice(&packet);
        bytes.extend_from_slice(&trailer);

        let mut replica = Replica::decode(&bytes).expect("old snapshot");
        assert_eq!(replica.doc.get_data(b"title"), b"offline edit");
        assert_eq!(replica.cursor.as_deref(), Some("abc"));
        assert_eq!(replica.pending.front(), Some(&(id, packet)));
        assert!(replica.sync.query(&mut replica.doc, &mut TransactionId(None)).is_none());
        assert!(replica.encode().expect("resaved snapshot").ends_with(&trailer));
    }
}
