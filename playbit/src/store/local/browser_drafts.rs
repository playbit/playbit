//! The engine's profile writer owns bounded, non-replicating editor recovery.
use super::*;
use crate::store::browser_drafts::{
    BrowserDraft, BrowserDraftOperation, BrowserDraftResult, MAX_ACCOUNT_BYTES, MAX_DRAFTS,
    MAX_RECORD_BYTES,
};
use kvdb::storage::ValueRead;

fn prefix(account: Id) -> String {
    format!("settings/browser-drafts/{account}/")
}
fn key(account: Id, id: Id) -> String {
    format!("{}{id}", prefix(account))
}

#[derive(Default)]
struct DraftQuota {
    count: usize,
    bytes: usize,
}

impl DraftQuota {
    fn charge(&mut self, bytes: usize) -> Result<()> {
        if self.count >= MAX_DRAFTS || bytes > MAX_ACCOUNT_BYTES - self.bytes {
            return Err(Error::LimitExceeded);
        }
        self.count += 1;
        self.bytes += bytes;
        Ok(())
    }
}

fn draft_bytes(reader: &dyn ValueRead) -> Result<Vec<u8>> {
    if reader.len() > MAX_RECORD_BYTES {
        return Err(Error::LimitExceeded);
    }
    let mut bytes = vec![0; reader.len()];
    reader.read_exact_at(0, &mut bytes)?;
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<BrowserDraft> {
    let draft: BrowserDraft = record::decode(bytes)?;
    draft.validate()?;
    Ok(draft)
}

fn read_for_update(
    tx: &kvdb::WriteTxn<'_, RedbStorage>,
    key: &[u8],
) -> Result<Option<BrowserDraft>> {
    let mut draft = None;
    tx.visit::<Error>(key, false, |stored_key, reader| {
        if stored_key == key {
            draft = Some(decode(&draft_bytes(reader)?)?);
        }
        Ok(false)
    })?;
    Ok(draft)
}

fn validate_target(old: &BrowserDraft, draft: &BrowserDraft) -> Result<()> {
    if old.id != draft.id
        || old.volume != draft.volume
        || old.entry != draft.entry
        || std::mem::discriminant(&old.body) != std::mem::discriminant(&draft.body)
    {
        return Err(Error::InvalidInput("browser draft target cannot change"));
    }
    Ok(())
}

impl LocalStore {
    pub fn browser_drafts(
        &self,
        account: Id,
        operation: BrowserDraftOperation,
    ) -> Result<BrowserDraftResult> {
        if account != self.account.id {
            return Err(Error::AccessDenied("browser drafts belong to another account"));
        }
        match operation {
            BrowserDraftOperation::List => {
                let mut drafts = Vec::new();
                self.visit_browser_drafts(account, |_, _, raw| {
                    if let Some(raw) = raw {
                        drafts.push(decode(raw)?.summary());
                    }
                    Ok(())
                })?;
                Ok(BrowserDraftResult::List(drafts))
            }
            BrowserDraftOperation::Get { id } => {
                let tx = self.metadata.begin_read()?;
                let draft = tx
                    .value_reader(key(account, id).as_bytes())?
                    .map(|reader| decode(&draft_bytes(&reader)?))
                    .transpose()?;
                if draft.as_ref().is_some_and(|draft| draft.id != id) {
                    return Err(Error::corrupt("browser draft key mismatch"));
                }
                Ok(BrowserDraftResult::Draft { id, draft: draft.map(Box::new) })
            }
            BrowserDraftOperation::Upsert { expected_revision, mut draft } => {
                draft.canonicalize();
                draft.validate()?;
                self.upsert_browser_draft(account, expected_revision, *draft)
            }
            BrowserDraftOperation::Remove { id, expected_revision } => {
                self.remove_browser_draft(account, id, expected_revision)
            }
        }
    }

    // Caller holds the profile lock and stages the erased-volume fence in the
    // same transaction, so a queued first draft cannot follow the cleanup.
    pub(super) fn remove_erased_volume_drafts(
        &self,
        tx: &mut kvdb::WriteTxn<'_, RedbStorage>,
        volumes: &BTreeSet<Id>,
    ) -> Result<()> {
        self.visit_browser_drafts(self.account.id, |id, volume, raw| {
            if let Some(raw) = raw {
                decode(raw)?;
            }
            if volumes.contains(&volume) {
                tx.del(key(self.account.id, id).as_bytes())?;
            }
            Ok(())
        })
    }

    fn visit_browser_drafts(
        &self,
        account: Id,
        mut visit: impl FnMut(Id, Id, Option<&[u8]>) -> Result<()>,
    ) -> Result<()> {
        let prefix = prefix(account);
        let tx = self.metadata.begin_read()?;
        let mut active = DraftQuota::default();
        let mut historical = DraftQuota::default();
        tx.visit::<Error>(prefix.as_bytes(), false, |stored_key, reader| {
            if !stored_key.starts_with(prefix.as_bytes()) {
                return Ok(false);
            }
            let raw = draft_bytes(reader)?;
            let mode = record::Mode::Write;
            let fields = record::View::record(&raw)?.fields(mode, &[1, 2, 3, 4, 5, 6])?;
            let id = fields.required(1, mode)?;
            if stored_key != key(account, id).as_bytes() {
                return Err(Error::corrupt("browser draft key mismatch"));
            }
            // The retired editor could fill its account quota before upgrade.
            // Keep its original rows bounded and available for volume erasure.
            let volume = fields.required(3, mode)?;
            if fields.get(6)?.variant()?.0 == 3 {
                historical.charge(raw.len())?;
                visit(id, volume, None)?;
            } else {
                active.charge(raw.len())?;
                visit(id, volume, Some(&raw))?;
            }
            Ok(true)
        })
    }

    fn upsert_browser_draft(
        &self,
        account: Id,
        expected_revision: Option<u64>,
        draft: BrowserDraft,
    ) -> Result<BrowserDraftResult> {
        if expected_revision.unwrap_or(0).checked_add(1) != Some(draft.revision) {
            return Err(Error::InvalidInput("browser draft revision must advance by one"));
        }
        // Bound the caller's payload before opening the profile writer.
        let encoded = record::encode(&draft)?;
        if encoded.len() > MAX_RECORD_BYTES {
            return Err(Error::LimitExceeded);
        }
        let draft_key = key(account, draft.id);
        let _profile = self.lock_profile()?;
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        if tx.has(app_removal::erased_local_volume(draft.volume).as_bytes())? {
            return Err(Error::NotFound("local app data was erased"));
        }
        let old = read_for_update(&tx, draft_key.as_bytes())?;
        if old.as_ref().map(|old| old.revision) != expected_revision {
            return Err(Error::LocalContention("browser draft changed; reload before updating it"));
        }
        if let Some(old) = &old {
            validate_target(old, &draft)?;
        }
        // Preserve optional future PBR fields on an existing record.
        let encoded = if old.is_some() {
            let old = tx
                .get(draft_key.as_bytes())?
                .ok_or(Error::Internal("draft disappeared inside profile transaction"))?;
            record::rewrite(&old, &draft)?
        } else {
            encoded
        };
        if encoded.len() > MAX_RECORD_BYTES {
            return Err(Error::LimitExceeded);
        }
        self.check_draft_quota(&tx, draft.id, encoded.len())?;
        tx.put(draft_key.as_bytes(), &encoded)?;
        tx.commit()?;
        Ok(BrowserDraftResult::Stored { id: draft.id, revision: draft.revision })
    }

    fn check_draft_quota(
        &self,
        tx: &kvdb::WriteTxn<'_, RedbStorage>,
        draft_id: Id,
        encoded_bytes: usize,
    ) -> Result<()> {
        let prefix = prefix(self.account.id);
        let draft_key = format!("{prefix}{draft_id}");
        // The usual save checks lengths alone. Only read the records when the
        // combined size or count could include a separate historical quota.
        let mut quota = DraftQuota::default();
        quota.charge(encoded_bytes)?;
        let mut fits = true;
        tx.visit::<Error>(prefix.as_bytes(), false, |stored_key, reader| {
            if !stored_key.starts_with(prefix.as_bytes()) {
                return Ok(false);
            }
            if reader.len() > MAX_RECORD_BYTES {
                return Err(Error::LimitExceeded);
            }
            if stored_key != draft_key.as_bytes() {
                fits = quota.charge(reader.len()).is_ok();
            }
            Ok(fits)
        })?;
        if !fits {
            let mut active = DraftQuota::default();
            active.charge(encoded_bytes)?;
            self.visit_browser_drafts(self.account.id, |id, _, raw| {
                if let Some(raw) = raw
                    && id != draft_id
                {
                    active.charge(raw.len())?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn remove_browser_draft(
        &self,
        account: Id,
        id: Id,
        expected_revision: u64,
    ) -> Result<BrowserDraftResult> {
        let draft_key = key(account, id);
        let _profile = self.lock_profile()?;
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        let old = read_for_update(&tx, draft_key.as_bytes())?;
        if old.as_ref().is_none_or(|old| old.id != id || old.revision != expected_revision) {
            return Err(Error::LocalContention(
                "browser draft changed; an older completion cannot remove it",
            ));
        }
        tx.del(draft_key.as_bytes())?;
        tx.commit()?;
        Ok(BrowserDraftResult::Removed { id, revision: expected_revision })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert durable local editor recovery.")]
mod tests {
    use super::*;
    use crate::store::EntryId;
    use crate::store::browser_drafts::*;

    fn draft(id: u8) -> BrowserDraft {
        BrowserDraft {
            id: Id::from_bytes([id; 16]),
            revision: 1,
            volume: Id::from_bytes([42; 16]),
            entry: Some(EntryId::from_bytes([43; 15]).unwrap()),
            ancestors: vec![EntryId::from_bytes([44; 15]).unwrap()],
            body: BrowserDraftBody::Kv(KvDraft {
                creating: false,
                original_key: Some(vec![0, 255, 128]),
                key_text: "00ff800".into(),
                value_text: "ff 0\nabc".into(),
                key_encoding: DraftEncoding::Hex,
                value_encoding: DraftEncoding::Hex,
                base: Some(KvDraftBase {
                    root: crate::store::key_value::Root { level: 2, digest: [9; 32] },
                    offset: 0,
                    total_bytes: crate::store::key_value::MAX_BYTES as u64,
                    bytes: vec![0x80; crate::store::key_value::MAX_BYTES],
                }),
                changed_during_edit: true,
                uncertain: true,
                read_unavailable: true,
                complete_put: false,
            }),
        }
    }
    fn put(
        store: &LocalStore,
        account: Id,
        expected_revision: Option<u64>,
        draft: BrowserDraft,
    ) -> Result<BrowserDraftResult> {
        store.browser_drafts(
            account,
            BrowserDraftOperation::Upsert { expected_revision, draft: Box::new(draft) },
        )
    }
    fn get(store: &LocalStore, account: Id, id: Id) -> BrowserDraft {
        let BrowserDraftResult::Draft { draft: Some(draft), .. } =
            store.browser_drafts(account, BrowserDraftOperation::Get { id }).unwrap()
        else {
            panic!("retained draft")
        };
        *draft
    }

    #[test]
    fn binary_partial_input_modes_and_new_rows_survive_reopen_without_publication() {
        let directory = tempfile::tempdir().unwrap();
        let existing = draft(1);
        let mut creating = draft(2);
        let BrowserDraftBody::Kv(value) = &mut creating.body else { unreachable!() };
        value.creating = true;
        value.original_key = None;
        value.key_text.clear();
        value.base = None;
        let account;
        {
            let store = LocalStore::open(directory.path()).unwrap();
            account = store.account.id;
            let pending = store.pending_change_count();
            for draft in [existing.clone(), creating.clone()] {
                put(&store, account, None, draft).unwrap();
            }
            assert_eq!(
                store.pending_change_count(),
                pending,
                "local drafts publish no replica notice"
            );
        }
        let store = LocalStore::open(directory.path()).unwrap();
        for expected in [existing, creating] {
            assert_eq!(get(&store, account, expected.id), expected);
        }
        let BrowserDraftResult::List(summaries) =
            store.browser_drafts(account, BrowserDraftOperation::List).unwrap()
        else {
            panic!("list")
        };
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].ancestors, vec![EntryId::from_bytes([44; 15]).unwrap()]);
    }

    #[test]
    fn account_gate_and_compare_and_swap_preserve_newer_edits_and_reject_old_deletion_receipts() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let account = store.account.id;
        let mut edited = draft(1);
        let id = edited.id;
        put(&store, account, None, edited.clone()).unwrap();
        edited.revision = 2;
        let BrowserDraftBody::Kv(value) = &mut edited.body else { unreachable!() };
        value.value_text = "newer".into();
        put(&store, account, Some(1), edited.clone()).unwrap();
        assert!(put(&store, account, Some(1), edited.clone()).is_err());
        assert!(
            store
                .browser_drafts(account, BrowserDraftOperation::Remove { id, expected_revision: 1 })
                .is_err()
        );
        assert_eq!(get(&store, account, id), edited);
        for operation in [
            BrowserDraftOperation::List,
            BrowserDraftOperation::Get { id },
            BrowserDraftOperation::Upsert {
                expected_revision: Some(2),
                draft: Box::new(edited.clone()),
            },
            BrowserDraftOperation::Remove { id, expected_revision: 2 },
        ] {
            assert!(store.browser_drafts(Id::from_bytes([99; 16]), operation).is_err());
        }
        store
            .browser_drafts(account, BrowserDraftOperation::Remove { id, expected_revision: 2 })
            .unwrap();
        edited.revision = 1;
        put(&store, account, None, edited.clone()).unwrap();
        assert_eq!(
            get(&store, account, id),
            edited,
            "physical deletion permits a fresh revision sequence"
        );
    }

    #[test]
    fn quota_never_evicts_and_invalid_or_damaged_records_are_preserved() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let account = store.account.id;
        for id in 1..=MAX_DRAFTS as u8 {
            put(&store, account, None, draft(id)).unwrap();
        }
        assert!(put(&store, account, None, draft(100)).is_err());
        assert_eq!(get(&store, account, draft(1).id), draft(1));
        let mut oversized = draft(1);
        oversized.revision = 2;
        let BrowserDraftBody::Kv(value) = &mut oversized.body else { unreachable!() };
        value.value_text = "a".repeat(MAX_VALUE_TEXT + 1);
        assert!(put(&store, account, Some(1), oversized).is_err());
        let stored_key = key(account, draft(1).id);
        let damaged = vec![3; MAX_RECORD_BYTES + 1];
        let mut tx = store.metadata.begin_write(now_unix_secs()).unwrap();
        tx.put(stored_key.as_bytes(), &damaged).unwrap();
        tx.commit().unwrap();
        assert!(
            store.browser_drafts(account, BrowserDraftOperation::Get { id: draft(1).id }).is_err()
        );
        assert!(
            store
                .browser_drafts(
                    account,
                    BrowserDraftOperation::Remove { id: draft(1).id, expected_revision: 1 }
                )
                .is_err()
        );
        let tx = store.metadata.begin_read().unwrap();
        assert_eq!(tx.value_reader(stored_key.as_bytes()).unwrap().unwrap().len(), damaged.len());
    }

    #[test]
    fn retained_editor_payloads_leave_the_full_quota_for_current_drafts() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let account = store.account.id;
        let size = MAX_ACCOUNT_BYTES / MAX_DRAFTS;
        let mut original = Vec::new();
        let mut tx = store.metadata.begin_write(now_unix_secs()).unwrap();
        for index in 0..MAX_DRAFTS {
            let draft = draft(100 + index as u8);
            let mut raw = record::MAGIC.to_vec();
            raw.push(record::STRUCT);
            record::put(&mut raw, 1, &draft.id).unwrap();
            record::put(&mut raw, 2, &draft.revision).unwrap();
            record::put(&mut raw, 3, &draft.volume).unwrap();
            record::put(&mut raw, 4, &draft.entry).unwrap();
            record::put(&mut raw, 5, &draft.ancestors).unwrap();
            let mut body = Vec::new();
            record::variant(&mut body, 3);
            // The retired body's payload is opaque. Include the two six-byte
            // PBR field headers in the exact per-record size.
            let mut payload = vec![index as u8; size - raw.len() - body.len() - 12];
            payload[0] = record::BYTES;
            record::put_raw(&mut body, 1, &payload).unwrap();
            record::put_raw(&mut raw, 6, &body).unwrap();
            assert_eq!(raw.len(), size);
            let stored_key = key(account, draft.id);
            tx.put(stored_key.as_bytes(), &raw).unwrap();
            original.push((stored_key, raw));
        }
        tx.commit().unwrap();
        for index in 0..MAX_DRAFTS {
            let mut active = draft(index as u8 + 1);
            if index == 0 {
                active.body = BrowserDraftBody::Permissions(PermissionDraft {
                    base_active: EntryAcl::Inherit,
                    base_retained: None,
                    active: EntryAcl::Inherit,
                    retained: None,
                    adding_grant: true,
                    grant_input: "unsaved principal".into(),
                    grant_target: None,
                    grant_service: false,
                });
            }
            put(&store, account, None, active.clone()).unwrap();
            assert_eq!(get(&store, account, active.id), active);
        }
        assert!(matches!(put(&store, account, None, draft(90)), Err(Error::LimitExceeded)));
        let mut latest = draft(2);
        latest.revision = 2;
        put(&store, account, Some(1), latest.clone()).unwrap();
        drop(store);
        let store = LocalStore::open(directory.path()).unwrap();
        assert_eq!(get(&store, account, latest.id), latest);
        let BrowserDraftResult::List(summaries) =
            store.browser_drafts(account, BrowserDraftOperation::List).unwrap()
        else {
            panic!("list")
        };
        assert_eq!(summaries.len(), MAX_DRAFTS);
        let tx = store.metadata.begin_read().unwrap();
        for (stored_key, raw) in original {
            assert_eq!(tx.get(stored_key.as_bytes()).unwrap().unwrap().as_ref(), raw.as_slice());
        }
    }

    #[test]
    fn dormant_permissions_remain_local_and_replacement_acl_is_canonical() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let account = store.account.id;
        let acl = Acl {
            grants: vec![crate::store::object_contract::Grant {
                subject: crate::store::object_contract::Subject::Public,
                permissions: vec![crate::store::object_contract::Permission::Read],
            }],
        };
        let mut permissions = draft(1);
        permissions.body = BrowserDraftBody::Permissions(PermissionDraft {
            base_active: EntryAcl::Inherit,
            base_retained: None,
            active: EntryAcl::Inherit,
            retained: Some(acl.clone()),
            adding_grant: true,
            grant_input: "unfinished ID".into(),
            grant_target: None,
            grant_service: true,
        });
        put(&store, account, None, permissions.clone()).unwrap();
        assert_eq!(get(&store, account, permissions.id), permissions);
        permissions.revision = 2;
        let BrowserDraftBody::Permissions(value) = &mut permissions.body else { unreachable!() };
        value.active = EntryAcl::Replace(acl.clone());
        value.retained = None;
        put(&store, account, Some(1), permissions.clone()).unwrap();
        permissions.canonicalize();
        assert_eq!(get(&store, account, permissions.id), permissions);
    }

    #[test]
    fn updating_a_draft_preserves_unknown_optional_record_fields() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let account = store.account.id;
        let mut draft = draft(1);
        put(&store, account, None, draft.clone()).unwrap();
        let stored_key = key(account, draft.id);
        let mut bytes = record::encode(&draft).unwrap();
        let extension = [99, 0, 2, 0, 0, 0, record::TEXT, b'x'];
        bytes.extend_from_slice(&extension);
        let mut tx = store.metadata.begin_write(now_unix_secs()).unwrap();
        tx.put(stored_key.as_bytes(), &bytes).unwrap();
        tx.commit().unwrap();
        draft.revision = 2;
        put(&store, account, Some(1), draft.clone()).unwrap();
        assert_eq!(get(&store, account, draft.id), draft);
        let tx = store.metadata.begin_read().unwrap();
        assert!(tx.get(stored_key.as_bytes()).unwrap().unwrap().ends_with(&extension));
    }
}
