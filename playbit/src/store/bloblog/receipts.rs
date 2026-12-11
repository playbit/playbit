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
            self.record_receipt(tx, entries.iter().map(|e| (e.id, e.nonce)), receipt)
        })
    }

    #[cfg(any(test, feature = "connected-engine"))]
    pub(super) fn record_receipt(
        &self,
        tx: &mut WriteTxn<'_, S>,
        entries: impl DoubleEndedIterator<Item = (Id, Id)> + Clone,
        receipt: ApReceipt<'_>,
    ) -> Result<bool> {
        let first = entries.clone().next();
        let last = entries.clone().next_back();
        let ApReceipt::Page { after, cursor, more } = receipt else {
            return last.map_or(Ok(false), |(id, _)| remember(tx, id, &[]));
        };
        let (volume, log, replica, clock, last_id) = Cursor::fields(cursor.as_str())?;
        if volume != self.volume || log != self.entry || last.is_some_and(|(id, _)| id != last_id) {
            // Checkpoint validation owns errors independently of the data commit.
            return Ok(false);
        }
        let mut changed = false;
        for ((previous, _), (_, nonce)) in entries.clone().zip(entries.skip(1)) {
            changed |= remember(tx, previous, nonce.as_bytes())?;
        }
        if !more && let Some((id, _)) = last {
            changed |= remember(tx, id, &[])?;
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
                && tx.visit_value::<kvdb::Error>(
                    format!("e/{log}/{previous}").as_bytes(),
                    |_, _| Ok(()),
                )?
            {
                if let Some((_, first_nonce)) = first
                    && c < clock
                {
                    changed |= remember(tx, previous, first_nonce.as_bytes())?;
                } else if first.is_none() && !more && after == cursor {
                    changed |= remember(tx, previous, &[])?;
                }
            }
        }
        if more
            && first.is_some()
            && tx.local_get(TAIL)?.as_deref() != Some(cursor.as_str().as_bytes())
        {
            tx.local_indexes().put(TAIL, cursor.as_str().as_bytes())?;
            changed = true;
        }
        Ok(changed)
    }

    /// A detached stage can contain AP pages or a peer's local order. Carry
    /// through only boundary evidence the authenticated AP receiver recorded.
    pub(crate) fn merge_page(
        &self,
        source: &Self,
        after: Option<&Cursor>,
    ) -> Result<Option<Cursor>> {
        let mut tx = self.database.begin_write(self.now)?;
        let mut arrival = tx.clock();
        let mut changed = false;
        let mut scratch = Vec::new();
        let (_, next, more) = source.read_page(after, false, u64::MAX, 0, |record, _| {
            let header = record.header(self.entry)?;
            record.verify(header, &mut scratch)?;
            changed |= self.apply_record(&mut tx, header, record, &mut arrival, false)?;
            if let Some(value) = record.tx.local_get(&successor_key(header.id))? {
                changed |= remember(&mut tx, header.id, &value)?;
            }
            Ok((header.id, (), false))
        })?;
        if changed {
            tx.commit()?;
        }
        Ok(more.then_some(next))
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
