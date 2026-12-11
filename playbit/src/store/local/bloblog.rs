use super::*;
use crate::store::{
    EntryId,
    bloblog::{self, Cursor, Entry, Log, Page},
    volume_index::{self, DatabaseProtocol, IndexSnapshot},
};

impl LocalStore {
    /// Authorize against the current index under the volume operation boundary.
    /// Empty cache reads are resolved by the online operation owner.
    pub(super) fn with_bloblog<T>(
        &self,
        access: &Access,
        volume: Id,
        entry: EntryId,
        permission: Permission,
        prepare: bool,
        f: impl FnOnce(Log<'_, kvdb::redb::RedbStorage>, &Database) -> Result<T>,
    ) -> Result<T> {
        let operations = self.access_operations(access, volume)?;
        let _guards = operations.lock()?;
        let policy = self.index(volume)?;
        self.check_authority(access, volume, Some(entry))?;
        if let Some(grant) = self.admit_access(access, &policy)?
            && !grant.write
            && permission == Permission::Write
        {
            return Err(Error::AccessDenied("personal volume is read-only"));
        }
        let index = self.db(volume, crate::store::DatabaseId::Index)?;
        let snapshot = IndexSnapshot::new(index.begin_read()?);
        snapshot.authorize(
            policy.volume(),
            policy.default_permissions(),
            self.entry_actor(access, policy.volume(), entry, permission)?,
            entry,
            permission,
        )?;
        if snapshot.live_entry(entry)?.info.protocol != Some(DatabaseProtocol::BlobLog) {
            return Err(Error::InvalidInput("entry is not an append log"));
        }
        if permission == Permission::Write && !policy.volume().share_key_with_service {
            return Err(Error::Unsupported("append logs require service database replication"));
        }
        let ready = snapshot.backing_ready(entry)?;
        if snapshot.backing_quarantined(entry)? {
            return Err(Error::NotFound("accepted log backing is pending"));
        }
        if !ready && !prepare {
            return Err(Error::NotFound("append log backing is unavailable"));
        }
        drop(snapshot);
        let db = self.entry_backing(volume, entry, prepare && !ready)?;
        if prepare && !ready {
            super::initialization::sync_directory(
                &self.path.join(crate::paths::VOLUMES).join(volume.to_string()),
            )?;
        }
        f(Log { database: &db, volume, entry, encryption_key: None, now: now_unix_secs() }, &index)
    }

    pub fn bloblog_prepare(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        blobs: &[Vec<u8>],
    ) -> Result<Cursor> {
        bloblog::validate_blobs(blobs)?;
        self.with_bloblog(access, volume, log, Permission::Write, true, |store, _| {
            Ok(store.start_cursor())
        })
    }

    /// The temporary database is the authority for this run. Reserve the append
    /// identity before applying it so a partial local failure is safely retryable.
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    pub(crate) fn incognito_bloblog_append(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        append_id: Id,
        blobs: &[Vec<u8>],
    ) -> Result<Cursor> {
        if !self.is_incognito() {
            return Err(Error::Unsupported("local append requires an incognito run"));
        }
        let entries = bloblog::append_entries(access.account, volume, log, append_id, blobs)?;
        let identity = bloblog::append_identity(&entries)?;
        self.with_bloblog(access, volume, log, Permission::Write, true, |store, index| {
            let key = format!("incognito-append/{}/{append_id}", access.account);
            let mut tx = store.database.begin_write(now_unix_secs())?;
            let prior = tx.local_get(key.as_bytes())?.map(|bytes| bytes.as_ref() == identity);
            match prior {
                Some(false) => {
                    return Err(Error::AlreadyExists("append identity with a different payload"));
                }
                Some(true) => drop(tx),
                None => {
                    store.check_captured_append(&tx, access.account, append_id, &entries)?;
                    tx.local_indexes().put(key.as_bytes(), &identity)?;
                    tx.commit()?;
                }
            }
            if store.apply(&entries, false)? {
                self.changes
                    .observed_database_changed(volume, crate::store::DatabaseId::Entry(log));
            }
            let mut tx = index.begin_write(now_unix_secs())?;
            volume_index::mark_backing_ready(&mut tx, log)?;
            tx.commit()?;
            Ok(store.start_cursor())
        })
    }

    #[cfg(all(
        feature = "connected-engine",
        any(feature = "wasm-runtime", feature = "native-runtime")
    ))]
    pub(crate) fn bloblog_authorize_append(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
    ) -> Result<()> {
        self.with_bloblog(access, volume, log, Permission::Write, true, |_, _| Ok(()))
    }

    #[cfg(test)]
    pub(crate) fn bloblog_put(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        blobs: &[Vec<u8>],
    ) -> Result<Cursor> {
        let cursor = self.bloblog_prepare(access, volume, log, blobs)?;
        let entries = bloblog::append_entries(access.account, volume, log, Id::generate()?, blobs)?;
        self.bloblog_receive_ap(access, volume, log, &entries, bloblog::ApReceipt::Batch)?;
        Ok(cursor)
    }

    pub fn bloblog_get(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        cursor: Option<&Cursor>,
    ) -> Result<Page> {
        self.bloblog_get_limited(access, volume, log, cursor, u64::MAX)
    }

    pub(crate) fn bloblog_get_limited(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        cursor: Option<&Cursor>,
        max_entry: u64,
    ) -> Result<Page> {
        self.with_bloblog(access, volume, log, Permission::Read, true, |store, _| {
            store.get_committed_limited(cursor, max_entry)
        })
    }

    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    pub(crate) fn bloblog_guest_read(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        cursor: Option<&Cursor>,
        offset: u64,
    ) -> Result<Vec<u8>> {
        self.with_bloblog(access, volume, log, Permission::Read, true, |store, _| {
            store.guest_read(cursor, offset)
        })
    }

    /// Capture one private page and its source cut under the same admission gate.
    #[cfg(feature = "connected-engine")]
    pub(crate) fn private_log_page(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        cursor: Option<&Cursor>,
    ) -> Result<bloblog::ReplicaPage> {
        if access.invitation_peer.is_none() {
            return Err(Error::AccessDenied("private log reader required"));
        }
        self.with_bloblog(access, volume, log, Permission::Read, false, |store, index| {
            Ok(bloblog::ReplicaPage {
                page: store.get_committed(cursor)?,
                source: self.source_snapshot_token(volume)?,
                policy_revision: MetadataPolicy::read(index)?.revision(),
                database_clock: store.database.clock().as_u64(),
            })
        })
    }

    /// A verified service page can initialize a read-only participant's backing.
    pub fn bloblog_receive(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        entries: &[Entry],
    ) -> Result<bool> {
        self.receive_bloblog(access, volume, log, entries.iter().map(|e| e.data.len()), |store| {
            store.apply(entries, false)
        })
    }

    #[cfg(any(test, feature = "connected-engine"))]
    pub(crate) fn bloblog_receive_ap(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        entries: &[Entry],
        receipt: bloblog::ApReceipt<'_>,
    ) -> Result<bool> {
        self.receive_bloblog(access, volume, log, entries.iter().map(|e| e.data.len()), |store| {
            store.apply_ap(entries, receipt)
        })
    }

    #[cfg(any(test, feature = "connected-engine"))]
    pub(crate) fn receive_detached_bloblog_page(
        &self,
        log: &Log<'_, kvdb::redb::RedbStorage>,
        page: &Page,
        staged: Option<&bloblog::StagedEntry>,
        receipt: Option<bloblog::ApReceipt<'_>>,
    ) -> Result<()> {
        log.validate_cursor(&page.cursor)?;
        if let Some(staged) = staged {
            self.admit_bloblog_parts(std::iter::once(staged.header().length as usize))?;
            staged
                .apply(log, receipt.ok_or(Error::InvalidInput("missing AP log page receipt"))?)?;
        } else {
            self.admit_bloblog_parts(page.entries.iter().map(|e| e.data.len()))?;
            if let Some(receipt) = receipt {
                log.apply_ap(&page.entries, receipt)?;
            } else {
                log.apply(&page.entries, false)?;
            }
        }
        log.save_cursor(&page.cursor)
    }

    fn admit_bloblog_parts(&self, mut lengths: impl Iterator<Item = usize>) -> Result<()> {
        if lengths.any(|len| len > kvdb::VALUE_SIZE_MAX - 4 - bloblog::ENTRY_HEADER_BYTES) {
            let _guard = self.lock_profile()?;
            profile_format::enable_app_scopes(self, profile::format::BLOBLOG_PARTS)?;
        }
        Ok(())
    }

    #[cfg(feature = "connected-engine")]
    pub(crate) fn receive_staged_bloblog(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        staged: &bloblog::StagedEntry,
        receipt: bloblog::ApReceipt<'_>,
    ) -> Result<bool> {
        self.receive_bloblog(
            access,
            volume,
            log,
            std::iter::once(staged.header().length as usize),
            |store| staged.apply(store, receipt),
        )
    }

    fn receive_bloblog(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        lengths: impl Iterator<Item = usize>,
        apply: impl FnOnce(&Log<'_, kvdb::redb::RedbStorage>) -> Result<bool>,
    ) -> Result<bool> {
        self.with_bloblog(access, volume, log, Permission::Read, true, |store, index| {
            self.admit_bloblog_parts(lengths)?;
            let changed = apply(&store)?;
            if changed {
                // Record the durable content commit even if readiness bookkeeping
                // fails below. Receipt metadata alone must not invalidate guests.
                self.changes
                    .observed_database_changed(volume, crate::store::DatabaseId::Entry(log));
            }
            let mut tx = index.begin_write(now_unix_secs())?;
            volume_index::mark_backing_ready(&mut tx, log)?;
            tx.commit()?;
            Ok(changed)
        })
    }

    pub fn bloblog_pending(&self, access: &Access, volume: Id, log: EntryId) -> Result<Vec<Entry>> {
        self.with_bloblog(access, volume, log, Permission::Read, false, |store, _| store.pending())
    }

    pub fn bloblog_checkpoint(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
    ) -> Result<Option<Cursor>> {
        self.with_bloblog(access, volume, log, Permission::Read, true, |store, _| {
            get(store.database, b"remote-cursor")
        })
    }

    pub fn bloblog_set_checkpoint(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        cursor: &Cursor,
    ) -> Result<()> {
        self.bloblog_set_checkpoint_changed(access, volume, log, cursor).map(|_| ())
    }

    pub(crate) fn bloblog_set_checkpoint_changed(
        &self,
        access: &Access,
        volume: Id,
        log: EntryId,
        cursor: &Cursor,
    ) -> Result<bool> {
        self.with_bloblog(access, volume, log, Permission::Read, false, |store, _| {
            store.validate_cursor(cursor)?;
            if get::<Cursor>(store.database, b"remote-cursor")?.as_ref() == Some(cursor) {
                return Ok(false);
            }
            put(store.database, b"remote-cursor", cursor)?;
            #[cfg(any(test, feature = "file-provider"))]
            self.changes.payload_size_changed(volume);
            Ok(true)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
mod tests {
    use super::*;

    fn setup(share_key_with_service: bool) -> (tempfile::TempDir, LocalStore, Volume, Access) {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        let owner = Access::owner(store.account.id);
        let volume = store.create_volume("Root", share_key_with_service).unwrap();
        (dir, store, volume, owner)
    }

    #[cfg(all(
        feature = "connected-engine",
        any(feature = "native-runtime", feature = "wasm-runtime")
    ))]
    #[test]
    fn durable_outbox_reopens_with_the_original_ids_bytes_and_order() {
        use crate::store::bloblog_outbox::Append;
        let (dir, store, volume, owner) = setup(true);
        let log = store.create_bloblog(&owner, volume.id, "Journal").unwrap().id;
        let history = bloblog::append_entries(
            owner.account,
            volume.id,
            log,
            Id::generate().unwrap(),
            &[vec![0, 193], vec![]],
        )
        .unwrap();
        store.bloblog_receive(&owner, volume.id, log, &history).unwrap();
        let cursor = store.bloblog_get(&owner, volume.id, log, None).unwrap().cursor;
        store.bloblog_set_checkpoint(&owner, volume.id, log, &cursor).unwrap();

        let first = Append {
            access: owner.clone(),
            volume: volume.id,
            log,
            append: Id::generate().unwrap(),
        };
        let second = Append { append: Id::generate().unwrap(), ..first.clone() };
        let data = [vec![0, 255, 7]];
        let (_, seq) = store.enqueue_bloblog(first.clone(), &data).unwrap();
        let (_, next) = store.enqueue_bloblog(second.clone(), &data).unwrap();
        assert!(next > seq && seq > 0);
        assert_eq!(store.enqueue_bloblog(first.clone(), &data).unwrap().1, seq);
        assert!(matches!(
            store.enqueue_bloblog(first.clone(), &[vec![8]]),
            Err(Error::AlreadyExists(_))
        ));
        assert_eq!(store.bloblog_get(&owner, volume.id, log, None).unwrap().entries, history);
        drop(store);

        let reopened = LocalStore::open(dir.path()).unwrap();
        assert_eq!(reopened.bloblog_get(&owner, volume.id, log, None).unwrap().entries, history);
        assert_eq!(reopened.bloblog_checkpoint(&owner, volume.id, log).unwrap(), Some(cursor));
        let rows = reopened.bloblog_uploads(|_, _, _| true, 2).unwrap();
        assert_eq!(
            rows.iter().map(|row| row.intent.append).collect::<Vec<_>>(),
            [first.append, second.append]
        );
        assert_eq!(bloblog::decode(&rows[0].bytes).unwrap()[0].data, data[0]);
        reopened.record_bloblog_result(&rows[0], None).unwrap();
        reopened.record_bloblog_result(&rows[0], None).unwrap();
        assert!(
            reopened.bloblog_confirmed(volume.id, log, first.append, seq).unwrap()
                && !reopened.bloblog_confirmed(volume.id, log, second.append, next).unwrap()
        );
        assert_eq!(reopened.enqueue_bloblog(first, &data).unwrap().1, 0);
        assert_eq!(
            reopened.bloblog_uploads(|_, _, _| true, 2).unwrap()[0].intent.append,
            second.append
        );
        use crate::store::bloblog_outbox::Refusal;
        reopened.record_bloblog_result(&rows[1], Some(Refusal::AccessDenied)).unwrap();
        drop(reopened);
        let reopened = LocalStore::open(dir.path()).unwrap();
        assert!(matches!(
            reopened.bloblog_confirmed(volume.id, log, second.append, next),
            Err(Error::AccessDenied(_))
        ));
        assert_eq!(reopened.bloblog_uploads(|_, _, _| true, 1).unwrap()[0].sequence, next);
        reopened.record_bloblog_result(&rows[1], None).unwrap();
        assert!(matches!(
            reopened.bloblog_confirmed(volume.id, log, second.append, next),
            Err(Error::AccessDenied(_))
        ));
        assert_eq!(reopened.enqueue_bloblog(second.clone(), &data).unwrap().1, 0);
        let conflicting = Append { append: Id::generate().unwrap(), ..second };
        reopened.enqueue_bloblog(conflicting.clone(), &data).unwrap();
        let row = reopened.bloblog_uploads(|_, _, _| true, 1).unwrap().pop().unwrap();
        let recovery = format!(
            "bloblog-conflict/{}/{}/{}/{}",
            owner.account, volume.id, log, conflicting.append
        );
        let mut tx = reopened.metadata.begin_write(1).unwrap();
        tx.put(recovery.as_bytes(), b"prior recovery bytes").unwrap();
        tx.commit().unwrap();
        assert!(reopened.record_bloblog_result(&row, Some(Refusal::Conflict)).is_err());
        assert_eq!(reopened.bloblog_uploads(|_, _, _| true, 1).unwrap()[0].bytes, row.bytes);
        let mut tx = reopened.metadata.begin_write(1).unwrap();
        assert_eq!(tx.get(recovery.as_bytes()).unwrap().unwrap().as_ref(), b"prior recovery bytes");
        assert!(tx.del(recovery.as_bytes()).unwrap());
        tx.commit().unwrap();

        reopened.record_bloblog_result(&row, Some(Refusal::Conflict)).unwrap();
        drop(reopened);

        let reopened = LocalStore::open(dir.path()).unwrap();
        reopened.record_bloblog_result(&row, None).unwrap();
        let read = reopened.metadata.begin_read().unwrap();
        assert_eq!(
            read.get(recovery.as_bytes()).unwrap().expect("missing conflicting bytes").as_ref(),
            row.bytes.as_slice(),
        );
        assert!(matches!(
            reopened.enqueue_bloblog(conflicting, &data),
            Err(Error::AlreadyExists(_))
        ));
        assert!(reopened.bloblog_uploads(|_, _, _| true, 1).unwrap().is_empty());
    }

    #[test]
    fn read_only_participant_can_receive_and_checkpoint_but_not_append() {
        let (_dir, store, volume, owner) = setup(true);
        let reader = Id::generate().unwrap();
        store.grant_volume(&owner, volume.id, reader, false).unwrap();
        let reader_access = Access::owner(reader);

        let log = store.create_bloblog(&owner, volume.id, "edits").unwrap().id;
        store.bloblog_put(&owner, volume.id, log, &[b"hello".to_vec()]).unwrap();
        let page = store.bloblog_get(&owner, volume.id, log, None).unwrap();

        // A read-only participant can apply entries the service already
        // replicated and persist the resulting checkpoint...
        store.bloblog_receive(&reader_access, volume.id, log, &page.entries).unwrap();
        store.bloblog_set_checkpoint(&reader_access, volume.id, log, &page.cursor).unwrap();

        // ...but cannot append entries of their own.
        let error =
            store.bloblog_put(&reader_access, volume.id, log, &[b"nope".to_vec()]).unwrap_err();
        assert!(matches!(error, Error::AccessDenied(_)), "{error:?}");
    }

    #[test]
    fn received_entries_invalidate_only_their_content_scope_without_publication() {
        // Compare scoped delivery fences across a new receipt and its replay;
        // content must wake readers without changing authority or publishing again.
        let (_dir, store, volume, owner) = setup(true);
        let log = store.create_bloblog(&owner, volume.id, "edits").unwrap().id;
        let unrelated = store.create_volume("Other", true).unwrap().id;
        let entries = bloblog::append_entries(
            owner.account,
            volume.id,
            log,
            Id::generate().unwrap(),
            &[b"new entry".to_vec()],
        )
        .unwrap();
        let before = store.delivery_revision();
        let publication = store.publication_generation();
        assert!(store.bloblog_receive(&owner, volume.id, log, &entries).unwrap());
        let after = store.delivery_revision();
        assert_ne!(before, after);
        assert!(store.delivery_scope_revision(before, &[volume.id]).1.is_some());
        assert_eq!(store.delivery_scope_revision(before, &[unrelated]).1, None);
        assert_eq!(store.delivery_snapshot_revision(before, &[volume.id]).1, None);
        assert_eq!(store.publication_generation(), publication);
        assert!(!store.bloblog_receive(&owner, volume.id, log, &entries).unwrap());
        assert!(!store.bloblog_receive(&owner, volume.id, log, &[]).unwrap());
        assert_eq!(store.delivery_revision(), after);
        assert_eq!(store.publication_generation(), publication);
    }

    #[test]
    fn checkpoint_receipts_require_changed_authorized_commits() {
        // Checkpoint storage changes Size without invalidating guest data or
        // publishing again. Rejected and duplicate checkpoints must not notify.
        let (_dir, store, volume, owner) = setup(true);
        let log = store.create_bloblog(&owner, volume.id, "edits").unwrap().id;
        let other = store.create_bloblog(&owner, volume.id, "other").unwrap().id;
        store.bloblog_put(&owner, volume.id, log, &[b"retained".to_vec()]).unwrap();
        let page = store.bloblog_get(&owner, volume.id, log, None).unwrap();
        let source = store.delivery_revision();
        let publication = store.publication_generation();
        let receipt = store.delivery_provider_revision(None, None).0;
        assert!(store.bloblog_set_checkpoint(&owner, volume.id, other, &page.cursor).is_err());
        assert_eq!(store.delivery_provider_revision(None, None).0, receipt);

        store.bloblog_set_checkpoint(&owner, volume.id, log, &page.cursor).unwrap();
        let committed = store.delivery_provider_revision(None, None).0;
        assert_ne!(committed, receipt);
        assert_eq!(store.delivery_revision(), source);
        assert_eq!(store.publication_generation(), publication);
        assert_eq!(store.bloblog_get(&owner, volume.id, log, None).unwrap().entries, page.entries);
        store.bloblog_set_checkpoint(&owner, volume.id, log, &page.cursor).unwrap();
        assert_eq!(store.delivery_provider_revision(None, None).0, committed);

        store
            .set_entry_permissions(
                &owner,
                volume.id,
                log,
                EntryAcl::Replace(crate::store::object_contract::Acl::default()),
            )
            .unwrap();
        let denied = store.delivery_provider_revision(None, None).0;
        let source = store.delivery_revision();
        let publication = store.publication_generation();
        assert!(matches!(
            store.bloblog_set_checkpoint(&owner, volume.id, log, &page.cursor),
            Err(Error::AccessDenied(_))
        ));
        assert_eq!(store.delivery_provider_revision(None, None).0, denied);
        assert_eq!(store.delivery_revision(), source);
        assert_eq!(store.publication_generation(), publication);
    }

    #[test]
    fn named_log_overrides_replace_owner_content_permissions_and_isolate_backings() {
        use crate::store::object_contract::{Acl, Grant, Subject};
        let (_dir, store, volume, owner) = setup(true);
        let participant = Id::generate().unwrap();
        let reader = Access::owner(participant);
        store.grant_volume(&owner, volume.id, participant, true).unwrap();
        let first = store.create_bloblog(&owner, volume.id, "first").unwrap().id;
        let second = store.create_bloblog(&owner, volume.id, "second").unwrap().id;
        store.bloblog_put(&owner, volume.id, first, &[b"first".to_vec()]).unwrap();
        let first_page = store.bloblog_get(&owner, volume.id, first, None).unwrap();
        assert!(store.bloblog_receive(&owner, volume.id, second, &first_page.entries).is_err());
        assert!(store.bloblog_get(&owner, volume.id, second, None).unwrap().entries.is_empty());
        store
            .set_entry_permissions(
                &owner,
                volume.id,
                first,
                EntryAcl::Replace(Acl {
                    grants: vec![Grant {
                        subject: Subject::Public,
                        permissions: vec![Permission::Read],
                    }],
                }),
            )
            .unwrap();
        for access in [&owner, &reader] {
            assert_eq!(store.bloblog_get(access, volume.id, first, None).unwrap().entries.len(), 1);
            assert!(store.bloblog_put(access, volume.id, first, &[vec![1]]).is_err());
            assert!(store.rename_entry(access, volume.id, first, "renamed").is_err());
        }
        store.bloblog_put(&reader, volume.id, second, &[b"second".to_vec()]).unwrap();
        // Managing overrides remains an owner operation under the volume gate.
        assert!(store.set_entry_permissions(&reader, volume.id, first, EntryAcl::Inherit).is_err());
        store.set_entry_permissions(&owner, volume.id, first, EntryAcl::Inherit).unwrap();
        store.rename_entry(&owner, volume.id, first, "renamed").unwrap();
        store.bloblog_set_checkpoint(&reader, volume.id, first, &first_page.cursor).unwrap();
        assert_eq!(
            store.bloblog_checkpoint(&reader, volume.id, first).unwrap(),
            Some(first_page.cursor)
        );
    }

    #[test]
    fn unknown_or_retired_logs_never_publish_empty_backings_or_resurrect_data() {
        let (directory, store, volume, owner) = setup(true);
        let unknown = EntryId::generate().unwrap();
        assert!(store.bloblog_get(&owner, volume.id, unknown, None).is_err());
        assert!(store.bloblog_receive(&owner, volume.id, unknown, &[]).is_err());
        assert!(
            !directory
                .path()
                .join(crate::paths::VOLUMES)
                .join(volume.id.to_string())
                .join(format!("{unknown}.kvdb"))
                .exists()
        );
        let first = store.create_bloblog(&owner, volume.id, "edits").unwrap().id;
        store.bloblog_put(&owner, volume.id, first, &[b"retained".to_vec()]).unwrap();
        let page = store.bloblog_get(&owner, volume.id, first, None).unwrap();
        store.remove_entry(&owner, volume.id, first).unwrap();
        let recreated = store.create_bloblog(&owner, volume.id, "edits").unwrap().id;
        assert_ne!(first, recreated);
        assert!(store.bloblog_receive(&owner, volume.id, first, &page.entries).is_err());
        assert!(store.bloblog_receive(&owner, volume.id, recreated, &page.entries).is_err());
        assert!(store.bloblog_get(&owner, volume.id, recreated, None).unwrap().entries.is_empty());
        let retained = store.entry_backing(volume.id, first, false).unwrap();
        assert_eq!(
            Log {
                database: &retained,
                volume: volume.id,
                entry: first,
                encryption_key: None,
                now: now_unix_secs(),
            }
            .get(None)
            .unwrap()
            .entries,
            page.entries
        );
    }
}
