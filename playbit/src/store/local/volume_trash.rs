//! Trash affects listing and eligibility. Only the separate permanent account
//! tombstone fences access and authorizes a device to reclaim its backings.
use super::*;
use crate::store::account::Record;

#[cfg(any(feature = "app-host", test))]
pub(crate) struct TrashPublication {
    pub lifecycle_key: [u8; 32],
    pub deletion_key: [u8; 32],
    pub previous: Option<PendingAccountRecord>,
    pub dirty: bool,
    pub replacement: PendingAccountRecord,
}

pub(super) struct TrashMark {
    pub entered_ms: u64,
    pub age_from_ms: u64,
}

impl TrashMark {
    pub(super) fn encode(&self) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.entered_ms.to_le_bytes());
        bytes[8..].copy_from_slice(&self.age_from_ms.to_le_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let ([entered, age_from], []) = bytes.as_chunks::<8>() else {
            return Err(Error::corrupt("invalid trash timestamp pair"));
        };
        let mark = Self {
            entered_ms: u64::from_le_bytes(*entered),
            age_from_ms: u64::from_le_bytes(*age_from),
        };
        if mark.age_from_ms < mark.entered_ms {
            return Err(Error::corrupt("volume trash age precedes its origin"));
        }
        Ok(mark)
    }
}

impl LocalStore {
    pub(crate) fn trash_since(&self, volume: Id) -> Result<Option<u64>> {
        Ok(self.trash_mark(volume)?.map(|mark| mark.age_from_ms))
    }

    pub(super) fn trash_mark(&self, volume: Id) -> Result<Option<TrashMark>> {
        self.metadata
            .begin_read()?
            .get(format!("trash-volume/{volume}").as_bytes())?
            .map(|bytes| TrashMark::decode(&bytes))
            .transpose()
    }

    pub fn trash_volume(&self, volume: Id) -> Result<()> {
        self.trash_volume_at(volume, crate::store::now_millis()?.saturating_add(1))
    }

    /// A released profile can retain evidence of AP enrollment after sign-out,
    /// without the binding marker introduced with volume trash.
    fn trash_requires_ap(&self, volume: Id) -> Result<bool> {
        if !self.replication_supported(volume)? {
            return Ok(false);
        }
        let state = self.recovery_state()?;
        if state.as_ref().is_some_and(|state| state.acknowledged && state.revision != 0) {
            return Ok(true);
        }
        let metadata = self.metadata.begin_read()?;
        let mut has_ap_receipt = false;
        metadata.visit::<Error>(b"durable/", false, |key, _| {
            has_ap_receipt = key.starts_with(b"durable/");
            Ok(false)
        })?;
        if state.is_some()
            || metadata.has(b"account-authenticated")?
            || !self.agreement_required()?
            || self.prepared_account_key(self.account.id)?.is_some()
            || has_ap_receipt
        {
            return Err(Error::AccessDenied(
                "save or recover the account key to change synchronized volume trash",
            ));
        }
        Ok(false)
    }

    pub(crate) fn trash_volume_at(&self, volume: Id, entered: u64) -> Result<()> {
        let _profile = self.lock_profile()?;
        self.require_account_authority()?;
        self.volume(volume)?;
        if self.trash_since(volume)?.is_some() {
            return Ok(());
        }
        self.trash_requires_ap(volume)?;
        profile_format::enable_volume_trash(self)?;
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        let mark = TrashMark { entered_ms: entered, age_from_ms: entered };
        tx.put(format!("trash-volume/{volume}").as_bytes(), &mark.encode())?;
        let changed = self.queue_account_record(
            &mut tx,
            &Record::VolumeTrash { volume, entered_ms: Some(entered) },
        )?;
        tx.commit()?;
        if changed {
            self.changes.trash_changed();
        }
        self.changes.observed_changed(Some(volume));
        Ok(())
    }

    /// One bounded lookup; the caller releases the snapshot between rows.
    #[cfg(any(all(not(target_os = "ios"), feature = "process"), test))]
    pub(crate) fn next_trashed_volume(&self, after: Option<Id>) -> Result<Option<(Id, u64)>> {
        let start = after.map(|id| format!("trash-volume/{id}\0"));
        let tx = self.metadata.begin_read()?;
        let mut rows = tx.iter_from(start.as_deref().unwrap_or("trash-volume/").as_bytes());
        let Some((key, value)) = rows.next().transpose()? else { return Ok(None) };
        let Some(text) = key.strip_prefix(b"trash-volume/") else { return Ok(None) };
        let id = Id::parse(
            std::str::from_utf8(text).map_err(|_| Error::corrupt("invalid trash volume ID"))?,
        )?;
        Ok(Some((id, TrashMark::decode(&value)?.age_from_ms)))
    }

    /// Serialize standalone decisions with trash, account setup and deletion.
    /// For a shared account return an unstaged candidate for the AP writer.
    #[cfg(any(feature = "app-host", test))]
    pub(crate) fn change_volume_trash(
        &self,
        volume: Id,
        sweep: Option<(u64, u64)>,
    ) -> Result<Option<TrashPublication>> {
        let operations = self.operations(&[volume])?;
        let gate = self.volume_operation(volume)?;
        let _guards = operations.lock_for_publication(&gate)?;
        let _profile = self.lock_profile()?;
        self.require_account_authority()?;
        let entered = self.trash_since(volume)?;
        if let Some((expected, now)) = sweep
            && (entered != Some(expected)
                || now.saturating_sub(expected) < crate::store::VOLUME_TRASH_MINIMUM_MILLIS)
        {
            return Ok(None);
        }
        self.volume(volume)?;
        let collect = sweep.is_some();
        if self.trash_requires_ap(volume)? {
            let owner = if collect { self.withdrawal_owner_on_delete(volume)? } else { None };
            return self.prepare_trash_publication(volume, collect, owner).map(Some);
        }
        if collect {
            self.delete_volume_locked(volume)?;
            drop(_profile);
            drop(_guards);
            #[cfg(any(feature = "ios", all(target_os = "ios", feature = "file-provider")))]
            self.reclamation_ready.notify_one();
        } else if entered.is_some() {
            let mut tx = self.metadata.begin_write(now_unix_secs())?;
            tx.del(format!("trash-volume/{volume}").as_bytes())?;
            tx.commit()?;
            self.changes.observed_changed(Some(volume));
        }
        Ok(None)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert successful isolated volume operations.")]
mod tests {
    use super::*;
    use crate::store::VOLUME_TRASH_MINIMUM_MILLIS as RETENTION;

    #[test]
    fn locked_account_cannot_begin_a_trash_episode_it_cannot_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = LocalStore::open(dir.path()).unwrap();
        store.bind_authenticated_account(Id::generate().unwrap()).unwrap();
        let volume = store.create_volume("Locked", false).unwrap().id;
        assert!(store.trash_volume(volume).is_err());
        assert_eq!(store.trash_since(volume).unwrap(), None);
    }

    #[test]
    fn locked_legacy_profile_never_collects_a_replicated_volume_locally() {
        // Older clients stored AP acknowledgments, prepared keys and unfinished
        // recovery independently of the binding marker added with trash.
        for evidence in ["receipt", "agreement", "prepared key", "unfinished recovery"] {
            let dir = tempfile::tempdir().unwrap();
            let store = LocalStore::open(dir.path()).unwrap();
            let volume = store.create_volume("Original", false).unwrap().id;
            let other = store.create_volume("Other", false).unwrap().id;
            store.trash_volume_at(volume, 10).unwrap();
            match evidence {
                "receipt" => store
                    .acknowledge_replica(
                        other,
                        crate::store::DatabaseId::Index,
                        &DurableRevision { revision: 1, policy_revision: 1, root: None },
                    )
                    .unwrap(),
                "prepared key" => store.protect_account_key(store.account.id, &[3; 16]).unwrap(),
                "agreement" => store.set_agreement_required(false).unwrap(),
                _ => store
                    .save_recovery_state(&RecoveryState {
                        secret: [3; 16],
                        acknowledged: false,
                        revision: 0,
                        synchronized_digest: None,
                        pending: None,
                    })
                    .unwrap(),
            }
            drop(store);
            let store = LocalStore::open(dir.path()).unwrap();
            assert!(store.trash_volume(other).is_err(), "{evidence}");
            assert!(store.change_volume_trash(volume, None).is_err(), "{evidence}");
            assert!(store.change_volume_trash(volume, Some((10, 10 + RETENTION))).is_err());
            assert_eq!(store.trash_since(volume).unwrap(), Some(10));
            assert!(store.volume(volume).is_ok());
        }
    }

    #[test]
    fn restore_racing_overdue_collection_only_succeeds_if_the_volume_survives() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        let volume = store.create_volume("Race", false).unwrap().id;
        let access = Access::owner(store.account.id);
        let blob = store.create_blob(&access, volume, "contents", b"same bytes").unwrap().id;
        store.trash_volume_at(volume, 10).unwrap();
        let both = std::sync::Barrier::new(2);
        let restored = std::thread::scope(|scope| {
            let restorer = scope.spawn(|| {
                both.wait();
                store.change_volume_trash(volume, None).is_ok()
            });
            both.wait();
            store.change_volume_trash(volume, Some((10, RETENTION + 10))).unwrap();
            restorer.join().unwrap()
        });
        assert_eq!(store.volume_deleted(volume).unwrap(), !restored);
        let data = store.read_blob_entry(&access, volume, blob);
        if restored {
            assert_eq!(data.unwrap(), b"same bytes");
        } else {
            assert!(data.is_err());
        }
    }

    #[test]
    fn restore_after_restart_preserves_id_data_and_trash_age() {
        let dir = tempfile::tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        let owner = Access::owner(store.account.id);
        let volume = store.create_volume("Notes", false).unwrap().id;
        let blob = store.create_blob(&owner, volume, "page", b"original contents").unwrap().id;
        store.trash_volume_at(volume, 100).unwrap();
        store.trash_volume_at(volume, 200).unwrap(); // original reply was lost
        drop(store);
        let store = LocalStore::open(dir.path()).unwrap();
        assert_eq!(store.next_trashed_volume(None).unwrap(), Some((volume, 100)));
        store.change_volume_trash(volume, Some((100, 99 + RETENTION))).unwrap();
        assert_eq!(store.trash_since(volume).unwrap(), Some(100));
        // Eligibility has passed. A restore still wins before the collector's transaction.
        store.change_volume_trash(volume, None).unwrap();
        store.change_volume_trash(volume, None).unwrap();
        store.change_volume_trash(volume, Some((100, 110 + RETENTION))).unwrap();
        assert_eq!(store.read_blob_entry(&owner, volume, blob).unwrap(), b"original contents");
        store.trash_volume_at(volume, 9000).unwrap();
        store.change_volume_trash(volume, Some((100, 10000 + RETENTION))).unwrap();
        assert_eq!(store.trash_since(volume).unwrap(), Some(9000));
        store.change_volume_trash(volume, Some((9000, 9000 + RETENTION))).unwrap();
        assert!(store.change_volume_trash(volume, None).is_err());
        assert!(store.read_blob_entry(&owner, volume, blob).is_err());
    }
}
