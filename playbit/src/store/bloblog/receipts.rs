//! Local evidence of batch boundaries in the AP's canonical append order.
use super::*;
use kvdb::{Storage, WriteTxn};

pub(super) fn successor_key(entry: Id) -> [u8; 29] {
    let mut key = [0; 29];
    key[..13].copy_from_slice(b"ap-successor/");
    key[13..].copy_from_slice(entry.as_bytes());
    key
}

// An empty value proves the end of an append. A nonce proves which row
// immediately followed this row on AP, independently of local arrival order.
fn remember<S: Storage>(tx: &mut WriteTxn<'_, S>, entry: Id, successor: &[u8]) -> Result<bool> {
    let key = successor_key(entry);
    if tx.local_get(&key)?.is_some() {
        return Ok(false);
    }
    tx.local_indexes().put(&key, successor)?;
    Ok(true)
}

#[cfg(any(test, feature = "connected-engine"))]
pub(crate) enum ApReceipt<'a> {
    Batch,
    Page { after: Option<&'a Cursor>, cursor: &'a Cursor, more: bool },
}

impl<S: Storage> Log<'_, S> {
    #[cfg(any(test, feature = "connected-engine"))]
    pub(crate) fn apply_ap(&self, entries: &[Entry], receipt: ApReceipt<'_>) -> Result<bool> {
        self.apply_with(entries, false, |tx| {
            let ApReceipt::Page { after, cursor, more } = receipt else {
                return entries.last().map_or(Ok(false), |last| remember(tx, last.id, &[]));
            };
            let (volume, log, replica, clock, last_id) = Cursor::fields(cursor.as_str())?;
            if volume != self.volume
                || log != self.entry
                || entries.last().is_some_and(|last| last.id != last_id)
            {
                // Checkpoint validation owns errors independently of the data commit.
                return Ok(false);
            }
            let mut changed = false;
            for pair in entries.windows(2) {
                changed |= remember(tx, pair[0].id, pair[1].nonce.as_bytes())?;
            }
            if !more && let Some(last) = entries.last() {
                changed |= remember(tx, last.id, &[])?;
            }
            // AP restarts at the beginning on a replica change. A live-event
            // checkpoint can also jump over rows. Only link our own page tail
            // to a response to that exact cursor on the same AP replica.
            const TAIL: &[u8] = b"ap-nonterminal-page-cursor";
            if let Some(after) = after
                && tx.local_get(TAIL)?.as_deref() == Some(after.as_str().as_bytes())
            {
                let (v, l, r, c, previous) = Cursor::fields(after.as_str())?;
                if (v, l, r) == (volume, log, replica)
                    && tx.get(format!("e/{log}/{previous}").as_bytes())?.is_some()
                {
                    if let Some(first) = entries.first()
                        && c < clock
                    {
                        changed |= remember(tx, previous, first.nonce.as_bytes())?;
                    } else if entries.is_empty() && !more && after == cursor {
                        changed |= remember(tx, previous, &[])?;
                    }
                }
            }
            if more
                && !entries.is_empty()
                && tx.local_get(TAIL)?.as_deref() != Some(cursor.as_str().as_bytes())
            {
                tx.local_indexes().put(TAIL, cursor.as_str().as_bytes())?;
                changed = true;
            }
            Ok(changed)
        })
    }

    /// A detached stage can contain AP pages or a peer's local order. Carry
    /// through only boundary evidence the authenticated AP receiver recorded.
    pub(crate) fn merge_entries(&self, source: &Self, entries: &[Entry]) -> Result<bool> {
        let read = source.database.begin_read()?;
        self.apply_with(entries, false, |tx| {
            let mut changed = false;
            for entry in entries {
                if let Some(value) = read.local_get(&successor_key(entry.id))? {
                    changed |= remember(tx, entry.id, &value)?;
                }
            }
            Ok(changed)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
mod tests {
    use super::*;

    #[test]
    fn only_contiguous_pages_from_the_same_ap_replica_prove_a_tail_successor() {
        let dir = tempfile::tempdir().unwrap();
        let db = |name: &str| {
            crate::store::create_replica(&dir.path().join(name), [7; 32], 512 * 1024).unwrap()
        };
        let (hosted, local, replacement) = (db("ap"), db("client"), db("restored-ap"));
        let account = Id::generate().unwrap();
        let volume = Id::generate().unwrap();
        let log = EntryId::generate().unwrap();
        let ap = Log {
            database: &hosted,
            volume,
            entry: log,
            encryption_key: None,
            now: crate::store::now_unix_secs(),
        };
        let client = Log { database: &local, ..ap };
        let restored = Log { database: &replacement, ..ap };
        let batch =
            || append_entries(account, volume, log, Id::generate().unwrap(), &[vec![0]]).unwrap();
        ap.apply(&batch(), false).unwrap();
        let first = ap.get(None).unwrap();
        client
            .apply_ap(
                &first.entries,
                ApReceipt::Page { after: None, cursor: &first.cursor, more: true },
            )
            .unwrap();
        let next = batch();
        ap.apply(&next, false).unwrap();
        restored.apply(&next, false).unwrap();
        let second = ap.get(Some(&first.cursor)).unwrap();
        let receive = |after: &Cursor, page: &Page| {
            client
                .apply_ap(
                    &page.entries,
                    ApReceipt::Page { after: Some(after), cursor: &page.cursor, more: false },
                )
                .unwrap();
        };
        let successor = || {
            local
                .begin_read()
                .unwrap()
                .local_get(&successor_key(first.entries[0].id))
                .unwrap()
                .map(|v| v.to_vec())
        };
        let wrong_checkpoint = ap.start_cursor();
        receive(&wrong_checkpoint, &second);
        assert_eq!(successor(), None);
        receive(&first.cursor, &restored.get(None).unwrap());
        assert_eq!(successor(), None);
        receive(&first.cursor, &second);
        assert_eq!(successor(), Some(next[0].nonce.as_bytes().to_vec()));
    }
}
