//! Event-driven storage for a guest's shared DocDB document.
mod snapshot;

use crate::abi::{
    bloblog, data,
    syscall::{Error, EventKind, MAX_VOLUMES},
};
use crate::context::{Completion, Context, EntryHandle, OperationHandle, ReadError, VolumeRole};
use crate::docdb::{Doc, RNG};
use snapshot::{Cache, Replica};

/// A document backed by a shared bloblog and an atomic snapshot in Local-session.
///
/// Keep one instance per document. Call [`update`](Self::update) at the start of
/// each turn, read through [`doc`](Self::doc), and make changes through
/// [`edit`](Self::edit). Edits become visible immediately. The snapshot stores
/// the document, read cursor, and pending packets with their original append IDs.
pub struct SharedDoc {
    role: VolumeRole,
    log_name: String,
    snapshot_path: Vec<u8>,
    replica: Replica,
    cache: Cache,
    started: bool,
    volume: Option<data::VolumeHandle>,
    resolving: Option<OperationHandle>,
    log: Option<EntryHandle>,
    reading: Option<OperationHandle>,
    read_buffer: Vec<u8>,
    read_requested: bool,
    appending: Option<OperationHandle>,
    retry_append: bool,
    read_error: Option<Error>,
    append_error: Option<Error>,
    snapshot_error: Option<String>,
}

impl SharedDoc {
    /// Open the session's shared document. Declare `log_name` as a bloblog under
    /// `session` in `playbit-volumes.json`. Each session has its own log, shared
    /// with its participants. Require `session-volume.v1` and `automatic-volumes.v1`
    /// in the package manifest so the host exposes Shared and Local-session.
    /// Give each document its own Local-session snapshot path.
    pub fn session(log_name: &str, snapshot_path: &[u8]) -> Self {
        Self::new(VolumeRole::Session, log_name, snapshot_path)
    }

    /// Use a bloblog already declared in `role` and a file relative to the
    /// Local-session root. Give each document in a session its own snapshot path.
    pub fn new(role: VolumeRole, log_name: &str, snapshot_path: &[u8]) -> Self {
        Self {
            role,
            log_name: log_name.into(),
            snapshot_path: snapshot_path.into(),
            replica: Replica::default(),
            cache: Cache::default(),
            started: false,
            volume: None,
            resolving: None,
            log: None,
            reading: None,
            read_buffer: Vec::new(),
            read_requested: false,
            appending: None,
            retry_append: false,
            read_error: None,
            append_error: None,
            snapshot_error: None,
        }
    }

    /// The current in-memory document, including unacknowledged local edits.
    pub fn doc(&self) -> &Doc {
        &self.replica.doc
    }

    /// Editing is available once the initial local snapshot read has finished.
    pub fn can_edit(&self) -> bool {
        self.started && !self.cache.loading && self.replica.queue_error.is_none()
    }

    /// Last error resolving or reading the log. A completed read clears it.
    pub fn read_error(&self) -> Option<Error> {
        self.read_error
    }

    /// Last append failure. A successful append clears it.
    pub fn append_error(&self) -> Option<Error> {
        self.append_error
    }

    /// A problem restoring or saving the device-local snapshot.
    pub fn snapshot_error(&self) -> Option<&str> {
        self.snapshot_error.as_deref()
    }

    /// Apply a local edit and queue it for both stores. Each DocDB transaction
    /// must fit in one bloblog packet (including metadata). A packet encoding
    /// failure leaves the edit in memory and suspends editing and snapshot
    /// replacement, preserving the last recoverable copy.
    pub fn edit<T>(
        &mut self,
        context: &mut Context<'_>,
        edit: impl FnOnce(&mut Doc) -> T,
    ) -> Result<T, String> {
        if !self.can_edit() {
            return Err(self
                .replica
                .queue_error
                .clone()
                .unwrap_or_else(|| "The document is loading.".into()));
        }
        let mut transaction_id = [0; 16];
        context.random_fill(&mut transaction_id).map_err(describe)?;
        let value = edit(&mut self.replica.doc);
        if let Err(error) = self.replica.queue_edit(context, transaction_id) {
            let error = error.to_string();
            self.replica.queue_error = Some(error.clone());
            return Err(error);
        }
        self.cache.dirty = true;
        if self.cache.writable() {
            self.snapshot_error = None;
        }
        self.try_append(context);
        self.save_if_idle(context);
        Ok(value)
    }

    /// Drive restoration, catch-up reads, append receipts, and local file
    /// operations from this turn's events. Unrelated operation handles are ignored.
    pub fn update(&mut self, context: &mut Context<'_>) {
        if !self.started {
            self.started = true;
            if let Err(error) = self.open(context) {
                self.read_error = Some(error);
            }
        }
        for event in context.raw_events() {
            match event.kind {
                EventKind::DataChanged => {
                    self.read_requested = true;
                    if self.log.is_none() && self.resolving.is_none() {
                        self.resolve(context);
                    }
                }
                EventKind::DataReady => match event.operation() {
                    Ok(op) => self.complete(context, op),
                    Err(error) => self.read_error = Some(error),
                },
                _ => {}
            }
        }
        if self.read_requested
            && !self.cache.loading
            && self.reading.is_none()
            && let Some(log) = self.log
        {
            self.read_requested = false;
            match context.begin_bloblog_read(log, self.replica.cursor.as_deref()) {
                Ok(op) => self.reading = Some(op),
                Err(error) => self.read_error = Some(error),
            }
        }
        self.save_if_idle(context);
    }

    fn open(&mut self, context: &mut Context<'_>) -> Result<(), Error> {
        let mut bytes = vec![0; 16_384];
        let mut volumes = [data::Volume::default(); MAX_VOLUMES];
        let mut tags = [data::Range::default(); 1024];
        let mut available = context
            .available_volumes(&mut volumes, &mut tags, &mut bytes)
            .map_err(|error| match error {
                ReadError::Host(error) => error,
                ReadError::BufferTooSmall { .. } => Error::BufferTooSmall,
            })?;
        self.snapshot_error = match available.take_volume_file(VolumeRole::LocalSession) {
            Some(root) => self.cache.load(context, root, &self.snapshot_path).err(),
            None => Some("Local-session storage is unavailable.".into()),
        };
        self.volume = Some(
            if self.role == VolumeRole::Root {
                // Older hosts expose Root through the flag alone.
                available.iter().find(|volume| volume.is_root)
            } else {
                available.volume(self.role)
            }
            .ok_or(Error::NotFound)?
            .handle,
        );
        self.resolve(context);
        Ok(())
    }

    fn resolve(&mut self, context: &mut Context<'_>) {
        let Some(volume) = self.volume else { return };
        self.read_requested = true;
        match context.begin_resolve_entry(volume, &self.log_name) {
            Ok(op) => self.resolving = Some(op),
            Err(error) => self.read_error = Some(error),
        }
    }

    fn complete(&mut self, context: &mut Context<'_>, op: OperationHandle) {
        if self.cache.matches(op) {
            let loading = self.cache.loading;
            match self.cache.complete(context, &mut self.replica) {
                Ok(()) => {
                    self.snapshot_error = None;
                    if loading && !self.cache.loading {
                        self.try_append(context);
                    }
                }
                Err(error) => {
                    self.cache.failed();
                    self.snapshot_error = Some(error);
                }
            }
        } else if self.resolving == Some(op) {
            match context.take_resolve_entry(op) {
                Ok(Completion::Pending) => return,
                Ok(Completion::Ready(entry)) => {
                    self.log = Some(entry);
                    self.try_append(context);
                }
                Err(error) => self.read_error = Some(error),
            }
            self.resolving = None;
        } else if self.reading == Some(op) {
            self.complete_read(context, op);
        } else if self.appending == Some(op) {
            let mut bytes = [0; bloblog::MAX_CURSOR_BYTES];
            match context.take_bloblog_append(op, &mut bytes) {
                Ok(Completion::Pending) => {}
                Ok(Completion::Ready(_)) => {
                    self.appending = None;
                    self.append_error = None;
                    self.replica.pending.pop_front();
                    self.cache.dirty = true;
                    self.read_requested = true;
                    self.try_append(context);
                }
                Err(error) => self.append_failed(error),
            }
        }
    }

    fn complete_read(&mut self, context: &mut Context<'_>, op: OperationHandle) {
        if let Err(error) = self.take_page(context, op) {
            self.reading = None;
            self.read_requested = false;
            self.read_error = Some(error);
        }
    }

    fn take_page(&mut self, context: &mut Context<'_>, op: OperationHandle) -> Result<(), Error> {
        let Completion::Ready(page) =
            context.take_bloblog_read_growing(op, &mut self.read_buffer)?
        else {
            return Ok(());
        };
        for entry in page.entries {
            // SharedDoc writes whole sync packets of at most 32 KiB.
            if !entry.complete() {
                return Err(Error::LimitExceeded);
            }
            let mut packet = entry.data;
            self.replica.sync.import(&mut self.replica.doc, &mut packet, &mut TransactionId(None));
            // A replay can add a merge route without a visible document change.
            self.cache.dirty = true;
        }
        self.replica.cursor = Some(page.cursor.to_owned());
        self.reading = None;
        if page.more {
            let log = self.log.expect("a pending read owns an open log");
            self.reading = Some(context.begin_bloblog_read(log, Some(page.cursor))?);
        } else {
            self.read_error = None;
            if self.retry_append {
                self.try_append(context);
            }
        }
        Ok(())
    }

    fn try_append(&mut self, context: &mut Context<'_>) {
        if self.appending.is_some() || self.cache.loading {
            return;
        }
        let Some(log) = self.log else { return };
        let Some((id, bytes)) = self.replica.pending.front() else { return };
        match context.begin_bloblog_append(log, id, &[bytes]) {
            Ok(op) => {
                self.appending = Some(op);
                self.retry_append = false;
            }
            Err(error) => self.append_failed(error),
        }
    }

    fn append_failed(&mut self, error: Error) {
        self.appending = None;
        self.append_error = Some(error);
        self.retry_append =
            matches!(error, Error::Unavailable | Error::Busy | Error::LimitExceeded);
    }

    fn save_if_idle(&mut self, context: &mut Context<'_>) {
        if self.snapshot_error.is_none() && self.replica.queue_error.is_none() {
            self.snapshot_error = self.cache.save_if_idle(context, &self.snapshot_path).err();
        }
    }
}

fn describe(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

// DocDB asks for one UUID when committing an open transaction. Reserve that
// UUID before invoking the edit so a host entropy error can be returned.
// Reading and snapshotting always operate on a committed document.
struct TransactionId(Option<[u8; 16]>);

impl RNG for TransactionId {
    #[allow(unsafe_code, reason = "DocDB lends its UUID output as a raw pointer")]
    fn secure_random_bytes(&mut self, buf: *mut u8, len: usize) {
        let id = self.0.take().expect("only an open transaction requests a UUID");
        assert_eq!(len, id.len(), "DocDB UUID width");
        // SAFETY: this private adapter is passed only to DocDB, whose UUID
        // generator supplies a separate writable buffer of exactly this size.
        unsafe { std::ptr::copy_nonoverlapping(id.as_ptr(), buf, len) };
    }
}
