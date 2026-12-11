//! Durable append-log storage, separate from its portable wire types.
use super::*;
use kvdb::{Clock, Db, Storage};

pub(super) fn entry_key(entry: &Entry) -> String {
    format!("e/{}/{}", entry.log, entry.id)
}
fn pending_key(entry: &Entry) -> String {
    format!("p/{}/{}", entry.log, entry.id)
}
#[cfg(all(
    not(target_arch = "wasm32"),
    any(test, feature = "native-runtime", feature = "wasm-runtime")
))]
fn captured_nonce_key(nonce: Id) -> [u8; 32] {
    let mut key = [0; 32];
    key[..16].copy_from_slice(b"incognito-nonce/");
    key[16..].copy_from_slice(nonce.as_bytes());
    key
}
fn committed<S: Storage>(tx: &kvdb::ReadTxn<'_, S>, reference: &[u8]) -> Result<bool> {
    let suffix =
        reference.strip_prefix(b"e/").ok_or(Error::corrupt("invalid bloblog entry reference"))?;
    let mut key = b"p/".to_vec();
    key.extend_from_slice(suffix);
    Ok(tx.get(&key)?.is_none())
}

fn cursor(db: &Db<impl Storage>, volume: Id, log: EntryId, clock: u64, id: Id) -> Cursor {
    Cursor(format!(
        "1/{volume}/{log}/{}/{clock}/{id}",
        crate::identifier::encode(&db.meta().replica_id.to_be_bytes())
    ))
}
fn cursor_position(
    db: &Db<impl Storage>,
    volume: Id,
    log: EntryId,
    after: Option<&Cursor>,
) -> Result<(u64, Id, bool)> {
    let zero = (0, Id::from_bytes([0; 16]), false);
    let Some(after) = after else {
        return Ok(zero);
    };
    let (cursor_volume, cursor_log, replica, clock, id) = Cursor::fields(after.as_str())?;
    if cursor_volume != volume || cursor_log != log {
        return Err(Error::InvalidInput("cursor belongs to another volume or log"));
    }
    if replica != db.meta().replica_id {
        return Ok(zero);
    }
    Ok((clock, id, true))
}

fn indexed_clock(suffix: &[u8], id: Id) -> Result<u64> {
    let suffix =
        std::str::from_utf8(suffix).map_err(|_| Error::corrupt("invalid bloblog arrival index"))?;
    let (arrival, indexed_id) =
        suffix.split_once('/').ok_or(Error::corrupt("invalid bloblog arrival index"))?;
    let clock = u64::from_str_radix(arrival, 16)
        .map_err(|_| Error::corrupt("invalid bloblog arrival clock"))?;
    if arrival.len() != 16 || indexed_id != id.to_string() {
        return Err(Error::corrupt("bloblog arrival index differs from its entry"));
    }
    Ok(clock)
}

macro_rules! load_parts {
    ($tx:expr) => {
        |key: &str, output: &mut Vec<u8>| {
            let part = $tx.get(key.as_bytes())?.ok_or(Error::corrupt("missing bloblog part"))?;
            output.extend_from_slice(part.as_ref());
            Ok(())
        }
    };
}

/// Durable append entries with optional client/peer encryption of stored values.
/// AP always uses `None` and preserves the supplied payload bytes unchanged.
/// Entry wire encoding is independent of this local storage encryption.
pub struct Log<'a, S: Storage> {
    pub database: &'a Db<S>,
    pub volume: Id,
    pub entry: EntryId,
    /// Client/peer storage key. Never supply the volume database key on AP.
    pub encryption_key: Option<[u8; 32]>,
    pub now: u64,
}
impl<S: Storage> Log<'_, S> {
    /// AP keeps append receipts. A local committed entry retains the scoped nonce
    /// for its position and its payload-bound entry ID. Index these on the
    /// detached copy before the guest can see it, including data from older clients.
    #[cfg(all(
        not(target_arch = "wasm32"),
        any(test, all(not(target_os = "ios"), feature = "process"))
    ))]
    pub(crate) fn index_captured_appends(
        &self,
        mut checkpoint: impl FnMut() -> Result<()>,
    ) -> Result<()> {
        let read = self.database.begin_read()?;
        let prefix = format!("e/{}/", self.entry);
        let mut rows = read.iter_from(prefix.as_bytes());
        loop {
            checkpoint()?;
            let mut write = self.database.begin_write(self.now)?;
            let mut count = 0;
            for row in rows.by_ref().take(64) {
                let (key, bytes) = row?;
                if !key.starts_with(prefix.as_bytes()) {
                    break;
                }
                count += 1;
                let key = std::str::from_utf8(&key)
                    .map_err(|_| Error::corrupt("invalid captured bloblog entry key"))?;
                let entry = self.open_stored(key, &bytes, load_parts!(read))?;
                if entry.clock != 1 || read.get(pending_key(&entry).as_bytes())?.is_some() {
                    continue;
                }
                let key = captured_nonce_key(entry.nonce);
                let ambiguous =
                    write.local_get(&key)?.is_some_and(|id| id.as_ref() != entry.id.as_bytes());
                // A legacy log may contain an ambiguous nonce. Preserve the log
                // and refuse that identity if a caller later tries to use it.
                write
                    .local_indexes()
                    .put(&key, if ambiguous { &[] } else { entry.id.as_bytes() })?;
            }
            write.commit()?;
            if count < 64 {
                return Ok(());
            }
        }
    }

    /// Compare all possible positions so shortening, extending or reordering
    /// an already captured batch cannot turn it into a new append.
    #[cfg(all(
        not(target_arch = "wasm32"),
        any(feature = "native-runtime", feature = "wasm-runtime")
    ))]
    pub(crate) fn check_captured_append(
        &self,
        tx: &kvdb::WriteTxn<'_, S>,
        account: Id,
        append_id: Id,
        entries: &[Entry],
    ) -> Result<()> {
        if !tx
            .next_local_key(b"incognito-nonce/", false)?
            .is_some_and(|key| key.starts_with(b"incognito-nonce/"))
        {
            return Ok(());
        }
        let mut matched = 0;
        let mut complete = false;
        let mut nonces =
            append_nonces(account, self.volume, self.entry, append_id).enumerate().peekable();
        while let Some((i, nonce)) = nonces.next() {
            let Some(id) = tx.local_get(&captured_nonce_key(nonce))? else { continue };
            if id.is_empty() {
                return Err(Error::Unavailable("captured bloblog append has an ambiguous nonce"));
            }
            let Some(entry) = entries.get(i) else {
                return Err(Error::AlreadyExists("append identity with a different payload"));
            };
            if id.as_ref() != entry.id.as_bytes() {
                return Err(Error::AlreadyExists("append identity with a different payload"));
            }
            let successor = tx.local_get(&super::receipts::successor_key(entry.id))?;
            if let Some(successor) = successor {
                if !successor.is_empty() && successor.len() != 16 {
                    return Err(Error::corrupt("invalid AP bloblog successor evidence"));
                }
                let end =
                    nonces.peek().is_none_or(|(_, next)| successor.as_ref() != next.as_bytes());
                if end != (i + 1 == entries.len()) {
                    return Err(Error::AlreadyExists("append identity with a different payload"));
                }
                complete |= end;
            }
            matched += 1;
        }
        if matched != 0 && (matched != entries.len() || !(complete || matched == MAX_BLOBS)) {
            return Err(Error::Unavailable(
                "captured bloblog append has no verified batch boundary",
            ));
        }
        Ok(())
    }

    pub fn validate_cursor(&self, after: &Cursor) -> Result<()> {
        cursor_position(self.database, self.volume, self.entry, Some(after))?;
        Ok(())
    }

    /// Caller admits this page against its current policy or detached source cut.
    pub fn apply_page(&self, page: &Page) -> Result<()> {
        self.validate_cursor(&page.cursor)?;
        self.apply(&page.entries, false)?;
        self.save_cursor(&page.cursor)
    }

    pub(crate) fn save_cursor(&self, cursor: &Cursor) -> Result<()> {
        let encoded = crate::store::catalog::encode(cursor)?;
        if self.database.begin_read()?.get(b"remote-cursor")?.as_deref() == Some(encoded.as_slice())
        {
            return Ok(());
        }
        let mut tx = self.database.begin_write(self.now)?;
        tx.put(b"remote-cursor", &encoded)?;
        tx.commit()?;
        Ok(())
    }

    /// Check every live persistent record without a history-sized collection.
    /// Entry identities, arrival indexes and pending pointers must agree.
    pub fn validate(&self) -> Result<()> {
        self.validate_records(None, usize::MAX).map(|_| ())
    }

    /// Continue over one immutable, caller-fenced preparation in bounded pages.
    pub fn validate_page(&self, after: Option<&[u8]>, limit: usize) -> Result<Option<Vec<u8>>> {
        if !(1..=64).contains(&limit) {
            return Err(Error::LimitExceeded);
        }
        self.validate_records(after, limit)
    }

    fn validate_records(&self, after: Option<&[u8]>, limit: usize) -> Result<Option<Vec<u8>>> {
        let tx = self.database.begin_read()?;
        let mut last = None;
        let mut more = false;
        let mut remaining = limit;
        let mut scratch = Vec::new();
        tx.visit(after.unwrap_or_default(), after.is_some(), |key, value| {
            if remaining == 0 {
                more = true;
                return Ok::<_, Error>(false);
            }
            self.validate_record(&tx, key, value.len(), &mut scratch)?;
            remaining -= 1;
            if remaining == 0 {
                last = Some(key.to_vec());
            }
            Ok(true)
        })?;
        Ok(if more { last } else { None })
    }

    fn validate_record(
        &self,
        tx: &kvdb::ReadTxn<'_, S>,
        key: &[u8],
        value_len: usize,
        scratch: &mut Vec<u8>,
    ) -> Result<()> {
        if key == b"ap-bloblog-commit-v1" {
            return if value_len == 8 {
                Ok(())
            } else {
                Err(Error::corrupt("invalid AP log checkpoint"))
            };
        }
        let key = std::str::from_utf8(key)
            .map_err(|_| Error::corrupt("bloblog record key is not UTF-8"))?;
        if key.starts_with("c/") {
            return parts::validate(tx, key, value_len, self.entry);
        }
        let primary = key.starts_with("e/");
        let reference;
        let record = if primary {
            key
        } else {
            if value_len > kvdb::KEY_SIZE_MAX {
                return Err(Error::corrupt("invalid bloblog index value length"));
            }
            reference =
                tx.get(key.as_bytes())?.ok_or(Error::corrupt("missing bloblog index value"))?;
            if key == "remote-cursor" {
                return self.validate_cursor(&crate::store::catalog::decode(&reference)?);
            }
            std::str::from_utf8(&reference)
                .map_err(|_| Error::corrupt("bloblog reference is not UTF-8"))?
        };
        let stored = parts::Stored::open(tx, record)?;
        let arrival =
            stored.arrival.ok_or(Error::corrupt("referenced bloblog entry clock is missing"))?;
        let id = if self.encryption_key.is_some() {
            let value = tx
                .get(record.as_bytes())?
                .ok_or(Error::corrupt("missing encrypted bloblog record"))?;
            self.open_stored(record, &value, load_parts!(tx))?.id
        } else {
            let header = stored.header(self.entry)?;
            // Each primary row verifies its content once. Secondary rows check the same snapshot.
            if primary {
                stored.verify(header, scratch)?;
            }
            header.id
        };
        let index = format!("l/{}/{:016x}/{id}", self.entry, arrival.as_u64());
        if primary {
            if tx.get(index.as_bytes())?.as_deref() != Some(key.as_bytes()) {
                return Err(Error::corrupt("bloblog arrival index does not reference its entry"));
            }
        } else if key != index && key != format!("p/{}/{id}", self.entry) {
            return Err(Error::corrupt("bloblog index key does not match its entry"));
        }
        Ok(())
    }

    pub fn seal(&self, entry: &Entry) -> Result<Vec<u8>> {
        if entry.log != self.entry {
            return Err(Error::InvalidInput("entry belongs to another log"));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let mut bytes = encode(std::slice::from_ref(entry))?;
        #[cfg(target_arch = "wasm32")]
        let bytes = encode(std::slice::from_ref(entry))?;
        if let Some(key) = self.encryption_key {
            #[cfg(target_arch = "wasm32")]
            {
                let _ = key;
                Err(Error::InvalidInput("encrypted log storage is unavailable on Web"))
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let key = blake3::derive_key("app.playbit.bloblog.encryption.v1", &key);
                let mut hash = blake3::Hasher::new_keyed(&blake3::derive_key(
                    "app.playbit.bloblog.nonce.v1",
                    &key,
                ));
                hash.update(self.volume.as_bytes());
                hash.update(&bytes);
                let nonce: [u8; 12] = hash.finalize().as_bytes()[..12]
                    .try_into()
                    .expect("checked fixed-width field has the destination width");
                let key = ring::aead::LessSafeKey::new(
                    ring::aead::UnboundKey::new(&ring::aead::AES_256_GCM, &key).map_err(|_| {
                        Error::Internal("could not construct the bloblog encryption key")
                    })?,
                );
                let aad = format!("playbit/bloblog/1/{}/{}", self.volume, entry_key(entry));
                key.seal_in_place_append_tag(
                    ring::aead::Nonce::assume_unique_for_key(nonce),
                    ring::aead::Aad::from(aad.as_bytes()),
                    &mut bytes,
                )
                .map_err(|_| Error::Internal("bloblog encryption failed"))?;
                let mut sealed = nonce.to_vec();
                sealed.extend_from_slice(&bytes);
                Ok(sealed)
            }
        } else {
            Ok(bytes)
        }
    }
    fn open_stored(
        &self,
        key: &str,
        value: &[u8],
        fetch: impl FnMut(&str, &mut Vec<u8>) -> Result<()>,
    ) -> Result<Entry> {
        self.open_value(key, parts::read(key, value, fetch)?)
    }

    pub fn open(&self, entry_key: &str, bytes: &[u8]) -> Result<Entry> {
        self.open_value(entry_key, std::borrow::Cow::Borrowed(bytes))
    }

    fn open_value(&self, entry_key: &str, bytes: std::borrow::Cow<'_, [u8]>) -> Result<Entry> {
        use std::borrow::Cow;
        let bytes = if let Some(key) = self.encryption_key {
            #[cfg(target_arch = "wasm32")]
            {
                let _ = key;
                return Err(Error::InvalidInput("encrypted log storage is unavailable on Web"));
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let mut bytes = bytes.into_owned();
                let nonce = bytes
                    .first_chunk::<12>()
                    .copied()
                    .ok_or(Error::corrupt("encrypted bloblog entry is truncated"))?;
                let key = blake3::derive_key("app.playbit.bloblog.encryption.v1", &key);
                let key = ring::aead::LessSafeKey::new(
                    ring::aead::UnboundKey::new(&ring::aead::AES_256_GCM, &key).map_err(|_| {
                        Error::Internal("could not construct the bloblog encryption key")
                    })?,
                );
                let aad = format!("playbit/bloblog/1/{}/{entry_key}", self.volume);
                let length = key
                    .open_within(
                        ring::aead::Nonce::assume_unique_for_key(nonce),
                        ring::aead::Aad::from(aad.as_bytes()),
                        &mut bytes,
                        12..,
                    )
                    .map_err(|_| Error::corrupt("bloblog entry authentication failed"))?
                    .len();
                bytes.truncate(length);
                Cow::Owned(bytes)
            }
        } else {
            bytes
        };
        let prefix = 4 + ENTRY_HEADER_BYTES;
        if bytes.len() < prefix || bytes[..4] != 1u32.to_le_bytes() {
            return Err(Error::corrupt("bloblog record must contain exactly one entry"));
        }
        let header = EntryHeader::decode(bytes[4..prefix].try_into().expect("entry header width"))?;
        if header.length as usize != bytes.len() - prefix
            || header.id != identity(header.log, header.clock, header.nonce, &bytes[prefix..])
        {
            return Err(Error::corrupt("invalid stored bloblog entry"));
        }
        let data = match bytes {
            Cow::Borrowed(bytes) => bytes[prefix..].to_vec(),
            Cow::Owned(mut bytes) => {
                bytes.copy_within(prefix.., 0);
                bytes.truncate(header.length as usize);
                bytes
            }
        };
        let entry = header.entry(data);
        if entry.log != self.entry || entry_key != self::entry_key(&entry) {
            return Err(Error::corrupt("bloblog entry identity differs from its record key"));
        }
        Ok(entry)
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn put(&self, blobs: &[Vec<u8>]) -> Result<(Cursor, Vec<Entry>)> {
        self.put_with_nonce(blobs, Id::generate)
    }

    /// Platform entropy stays outside portable storage and never comes from the guest.
    pub fn put_with_nonce(
        &self,
        blobs: &[Vec<u8>],
        mut nonce: impl FnMut() -> Result<Id>,
    ) -> Result<(Cursor, Vec<Entry>)> {
        validate_blobs(blobs)?;
        let log = self.entry;
        let before = self.database.clock().as_u64();
        let clock = self.database.clock().incr(self.now)?.as_u64();
        let entries = blobs
            .iter()
            .map(|data| {
                let nonce = nonce()?;
                Ok(Entry {
                    log,
                    id: identity(log, clock, nonce, data),
                    clock,
                    nonce,
                    data: data.clone(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        self.apply(&entries, true)?;
        // A put receipt starts before this batch. Returning our own entries is
        // permitted, and concurrent arrivals must not disappear behind the put.
        Ok((cursor(self.database, self.volume, log, before, Id::from_bytes([255; 16])), entries))
    }
    pub fn apply(&self, entries: &[Entry], pending: bool) -> Result<bool> {
        self.apply_with(entries, pending, |_| Ok(false))
    }

    pub(super) fn apply_with(
        &self,
        entries: &[Entry],
        pending: bool,
        evidence: impl FnOnce(&mut kvdb::WriteTxn<'_, S>) -> Result<bool>,
    ) -> Result<bool> {
        if entries.len() > MAX_BLOBS {
            return Err(Error::LimitExceeded);
        }
        let mut tx = self.database.begin_write(self.now)?;
        let mut arrival = tx.clock();
        let mut changed = false;
        for entry in entries {
            let header = EntryHeader::from_entry(entry)?;
            if self.encryption_key.is_none() {
                let record = parts::Record::new(entry, header)?;
                changed |= self.apply_record(&mut tx, header, &record, &mut arrival, pending)?;
            } else {
                let key = entry_key(entry);
                if let Some(existing) = tx.get(key.as_bytes())? {
                    if self.open_stored(&key, &existing, load_parts!(tx))? != *entry {
                        return Err(Error::InvalidInput("bloblog entry identity collision"));
                    }
                    continue;
                }
                let sealed = self.seal(entry)?;
                changed |= self.apply_record(
                    &mut tx,
                    header,
                    &kvdb::storage::SliceValue(&sealed),
                    &mut arrival,
                    pending,
                )?;
            }
        }
        let evidence_changed = evidence(&mut tx)?;
        if changed || evidence_changed {
            tx.commit()?;
        }
        Ok(changed)
    }
    pub(super) fn apply_record(
        &self,
        tx: &mut kvdb::WriteTxn<'_, S>,
        header: EntryHeader,
        record: &dyn kvdb::ValueRead,
        arrival: &mut Clock,
        pending: bool,
    ) -> Result<bool> {
        if header.log != self.entry {
            return Err(Error::InvalidInput("entry belongs to another log"));
        }
        let key = format!("e/{}/{}", header.log, header.id);
        if parts::matches(tx, &key, record)? {
            return Ok(false);
        }
        *arrival = arrival.recv(Clock::from_u64(header.clock), self.now)?;
        parts::put_record(tx, &key, record, *arrival)?;
        let index = format!("l/{}/{:016x}/{}", header.log, arrival.as_u64(), header.id);
        tx.put(index.as_bytes(), key.as_bytes())?;
        if pending {
            tx.put(format!("p/{}/{}", header.log, header.id).as_bytes(), key.as_bytes())?;
        }
        Ok(true)
    }

    /// Replay from the start of this local replica.
    pub fn start_cursor(&self) -> Cursor {
        cursor(self.database, self.volume, self.entry, 0, Id::from_bytes([0; 16]))
    }

    /// Boundary after all currently committed arrivals on this replica.
    pub fn cursor(&self) -> Cursor {
        cursor(
            self.database,
            self.volume,
            self.entry,
            self.database.clock().as_u64(),
            Id::from_bytes([255; 16]),
        )
    }
    pub fn get(&self, after: Option<&Cursor>) -> Result<Page> {
        self.get_page(after, false, u64::MAX)
    }

    /// Legacy pending entries are retained for explicit recovery, never confirmed reads.
    pub fn get_committed(&self, after: Option<&Cursor>) -> Result<Page> {
        self.get_committed_limited(after, u64::MAX)
    }

    /// The bound includes the canonical entry header and is checked before loading the payload.
    pub fn get_committed_limited(&self, after: Option<&Cursor>, max_entry: u64) -> Result<Page> {
        self.get_page(after, true, max_entry)
    }

    fn get_page(
        &self,
        after: Option<&Cursor>,
        committed_only: bool,
        max_entry: u64,
    ) -> Result<Page> {
        let (entries, cursor, more) =
            self.read_page(after, committed_only, max_entry, 0, |stored, _| {
                let (tx, key) = (stored.tx, stored.key);
                let stored = tx
                    .get(key.as_bytes())?
                    .ok_or(Error::corrupt("referenced bloblog entry is missing"))?;
                let entry = self.open_stored(key, &stored, load_parts!(tx))?;
                Ok((entry.id, entry, false))
            })?;
        Ok(Page { entries, cursor, more })
    }

    /// Visit canonical singleton records in arrival order under one committed snapshot.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn visit_committed_page(
        &self,
        after: Option<&Cursor>,
        mut visit: impl FnMut(EntryHeader, &dyn kvdb::ValueRead) -> Result<()>,
    ) -> Result<(Cursor, bool)> {
        if self.encryption_key.is_some() {
            return Err(Error::Unsupported(
                "canonical page reads require an unencrypted projection",
            ));
        }
        let (_, cursor, more) = self.read_page(after, true, u64::MAX, 0, |stored, _| {
            let header = stored.header(self.entry)?;
            visit(header, stored)?;
            Ok((header.id, (), false))
        })?;
        Ok((cursor, more))
    }

    /// Read a range of an immutable canonical record selected by visit_committed_page.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn read_record_range(
        &self,
        header: EntryHeader,
        offset: u64,
        out: &mut [u8],
    ) -> Result<()> {
        if self.encryption_key.is_some() || header.log != self.entry {
            return Err(Error::InvalidInput("record does not belong to this unencrypted log"));
        }
        let tx = self.database.begin_read()?;
        let key = format!("e/{}/{}", self.entry, header.id);
        let stored = parts::Stored::open(&tx, &key)?;
        if stored.len != (4 + ENTRY_HEADER_BYTES) as u64 + u64::from(header.length) {
            return Err(Error::corrupt("stored bloblog record length changed"));
        }
        Ok(stored.read_range(offset, out)?)
    }

    /// A nonzero offset includes the cursor's entry. A replacement replica replays from the start.
    #[cfg(any(test, target_arch = "wasm32", feature = "native-runtime", feature = "wasm-runtime"))]
    pub(crate) fn guest_read(&self, after: Option<&Cursor>, offset: u64) -> Result<Vec<u8>> {
        use playbit_api::abi::bloblog as abi;
        if self.encryption_key.is_some() {
            return Err(Error::Unsupported("guest reads require an unencrypted local projection"));
        }
        if offset > u64::from(u32::MAX) || (offset != 0 && after.is_none()) {
            return Err(Error::InvalidInput("invalid bloblog chunk position"));
        }
        let (chunks, next, more) =
            self.read_page(after, true, u64::MAX, offset, |stored, offset| {
                // The immutable projection verified the complete digest at admission.
                let header = stored.header(self.entry)?;
                let length = u64::from(header.length);
                if offset != 0 && offset >= length {
                    return Err(Error::InvalidInput("bloblog chunk offset is past the entry"));
                }
                let mut bytes = vec![0; (length - offset).min(abi::PAGE_BYTES as u64) as usize];
                stored.read_range((4 + ENTRY_HEADER_BYTES) as u64 + offset, &mut bytes)?;
                let incomplete = offset + (bytes.len() as u64) < length;
                if offset == 0
                    && !incomplete
                    && header.id != identity(header.log, header.clock, header.nonce, &bytes)
                {
                    return Err(Error::corrupt("invalid stored bloblog entry"));
                }
                Ok((header.id, (header, offset, bytes), incomplete))
            })?;
        let entries = chunks.iter().map(|(header, offset, bytes)| abi::Entry {
            log: *header.log.as_bytes(),
            id: *header.id.as_bytes(),
            clock: header.clock,
            nonce: *header.nonce.as_bytes(),
            total_length: u64::from(header.length),
            offset: *offset,
            data: bytes,
        });
        guest_frame(entries, &next, more)
    }

    pub(super) fn read_page<T>(
        &self,
        after: Option<&Cursor>,
        committed_only: bool,
        max_entry: u64,
        offset: u64,
        mut load: impl FnMut(&parts::Stored<'_, '_, S>, u64) -> Result<(Id, T, bool)>,
    ) -> Result<(Vec<T>, Cursor, bool)> {
        let log = self.entry;
        let (clock, id, local) = cursor_position(self.database, self.volume, log, after)?;
        let offset = if local { offset } else { 0 };
        let prefix = format!("l/{log}/");
        let start = format!("{prefix}{clock:016x}/{id}");
        let tx = self.database.begin_read()?;
        let mut entries = Vec::new();
        let mut encoded = 4u64;
        let mut next = cursor(self.database, self.volume, log, clock, id);
        let mut more = false;
        for row in tx.iter_from(start.as_bytes()) {
            let (key, reference) = row?;
            if !key.starts_with(prefix.as_bytes()) {
                break;
            }
            if entries.is_empty() {
                if offset != 0 && &*key != start.as_bytes() {
                    break;
                }
                if offset == 0 && &*key == start.as_bytes() {
                    continue;
                }
            }
            if committed_only && !committed(&tx, &reference)? {
                continue;
            }
            if entries.len() == PAGE_ENTRIES
                || encoded >= PAGE_BYTES as u64
                || (offset != 0 && !entries.is_empty())
            {
                more = true;
                break;
            }
            let reference = std::str::from_utf8(&reference)
                .map_err(|_| Error::corrupt("invalid bloblog entry reference"))?;
            let stored = parts::Stored::open(&tx, reference)?;
            let bytes = stored.entry_bytes(self.encryption_key.is_some())?;
            if !entries.is_empty() && (bytes > PAGE_BYTES as u64 - encoded || bytes > max_entry) {
                more = true;
                break;
            }
            if bytes > max_entry {
                return Err(Error::LimitExceeded);
            }

            let (id, item, incomplete) = load(&stored, offset)?;
            let clock = indexed_clock(&key[prefix.len()..], id)?;
            next = cursor(self.database, self.volume, log, clock, id);
            entries.push(item);
            encoded += bytes;
            if incomplete {
                more = true;
                break;
            }
        }
        if offset != 0 && entries.is_empty() {
            return Err(Error::InvalidInput(
                "bloblog chunk cursor does not identify a committed entry",
            ));
        }
        Ok((entries, next, more))
    }

    pub fn pending(&self) -> Result<Vec<Entry>> {
        let tx = self.database.begin_read()?;
        let mut entries = Vec::new();
        for row in tx.iter_from(b"p/") {
            let (key, value) = row?;
            if !key.starts_with(b"p/") || entries.len() == MAX_BLOBS {
                break;
            }
            let reference = std::str::from_utf8(&value)
                .map_err(|_| Error::corrupt("bloblog reference is not UTF-8"))?;
            let entry = self.open_stored(
                reference,
                &tx.get(&value)?.ok_or(Error::corrupt("referenced bloblog entry is missing"))?,
                load_parts!(tx),
            )?;
            entries.push(entry);
        }
        Ok(entries)
    }
    pub fn acknowledge(&self, entries: &[Entry]) -> Result<()> {
        self.acknowledge_changed(entries).map(|_| ())
    }

    /// Report receipt bookkeeping changes only after their durable commit.
    pub(crate) fn acknowledge_changed(&self, entries: &[Entry]) -> Result<bool> {
        if entries.iter().any(|entry| entry.log != self.entry) {
            return Err(Error::InvalidInput("entry belongs to another log"));
        }
        let mut tx = self.database.begin_write(self.now)?;
        let mut changed = false;
        for entry in entries {
            changed |= tx.del(pending_key(entry).as_bytes())?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Remove one bounded page of unaccepted appends from a detached copy.
    /// The caller must retain the original before publishing this copy and
    /// replay the qualified AP pages, including any append whose ack was lost.
    pub fn discard_pending_page(&self) -> Result<(usize, bool)> {
        let mut tx = self.database.begin_write(self.now)?;
        let mut keys = Vec::with_capacity(64);
        let mut complete = true;
        for row in tx.iter_from(b"p/") {
            let (key, _) = row?;
            if !key.starts_with(b"p/") {
                break;
            }
            if keys.len() == 64 {
                complete = false;
                break;
            }
            keys.push(key.to_vec());
        }
        for key in &keys {
            let reference = tx
                .get(key)?
                .ok_or(Error::corrupt("pending bloblog reference is missing"))?
                .to_vec();
            let text = std::str::from_utf8(&reference)
                .map_err(|_| Error::corrupt("bloblog reference is not UTF-8"))?;
            let (arrival, value) = tx
                .get_with_clock(&reference)?
                .ok_or(Error::corrupt("referenced bloblog entry is missing"))?;
            let entry = self.open_stored(text, &value, load_parts!(tx))?;
            if entry.log != self.entry || key.as_slice() != pending_key(&entry).as_bytes() {
                return Err(Error::corrupt("pending bloblog entry does not match its index"));
            }
            let index = format!("l/{}/{:016x}/{}", self.entry, arrival.as_u64(), entry.id);
            if tx.get(index.as_bytes())?.as_deref() != Some(reference.as_ref()) {
                return Err(Error::corrupt("bloblog arrival index does not reference its entry"));
            }
            drop(value);
            tx.del(key)?;
            parts::remove(&mut tx, text)?;
            tx.del(index.as_bytes())?;
        }
        let count = keys.len();
        if count > 0 {
            tx.commit()?;
        }
        Ok((count, complete))
    }
}
