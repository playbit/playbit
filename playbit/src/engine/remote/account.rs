//! Account bootstrap on the existing network owner and AP connection.
use super::*;

const JOURNAL_BYTES: usize = 128 * 1024 * 1024;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotReceipt {
    root: crate::store::ReplicaRoot,
}

impl Remote {
    /// Account bootstrap is independent of bulk volume admission. Publication
    /// retains its existing dependency checks for volume-bearing records.
    pub(crate) fn initialize_account(&mut self, store: &Arc<LocalStore>) -> Result<()> {
        self.connect(store)?;
        self.ensure_live(store)?;
        self.restore_protected_credentials(store)?;
        let prepared = self.begin_account_sync(store)?;
        self.finish_account_sync(store, prepared)
    }
    pub(super) fn restore_protected_credentials(&mut self, store: &LocalStore) -> Result<()> {
        if self.scope.read().provider() {
            return Ok(());
        }
        let canceled = self.canceled.clone();
        crate::engine::recovery::restore_protected_credentials(self, store, canceled.as_deref())
    }
    fn account_metadata_ready(&mut self, store: &Arc<LocalStore>) -> Result<()> {
        if let Some(live) = &mut self.live {
            let recovering = live.account_recovery_claimed();
            if !recovering && !live.account_installed() {
                return Ok(());
            }
            // A delayed World install can finish a claimed gap before its
            // corrected outgoing invitation is ready for publication.
            self.runtime.block_on(live.account_receive_fence())?;
            if recovering {
                live.complete_account_recovery()?;
            }
            self.account_ready.store(true, std::sync::atomic::Ordering::Release);
            self.completion.notify();
            // Install the recipient's saved decisions before showing the inbox.
            self.start_volume_invitations(store)?;
        }
        Ok(())
    }

    pub(super) fn begin_account_sync(
        &mut self,
        store: &Arc<LocalStore>,
    ) -> Result<Option<crate::engine::live::PreparedAccount>> {
        // A previous install may have committed its decision before a local
        // filesystem failure. Finish it before opening any affected replica.
        store.resume_world_recovery()?;
        if store.recovery_state()?.is_none_or(|state| !state.acknowledged || state.revision == 0) {
            return Ok(None);
        }
        if self.live.as_ref().is_some_and(|live| live.account_installed()) {
            return Ok(None);
        }
        self.prepare_account_sync(store).map(Some)
    }

    fn prepare_account_sync(
        &mut self,
        store: &Arc<LocalStore>,
    ) -> Result<crate::engine::live::PreparedAccount> {
        self.account_ready.store(false, std::sync::atomic::Ordering::Release);
        store.seed_account_records()?;
        let connection =
            self.connection.as_ref().ok_or("Disconnected from the sync service")?.clone();
        let prepared = self.runtime.block_on(
            self.live.as_mut().ok_or("live account unavailable")?.begin_account(connection.clone()),
        )?;
        if let Err(error) = self.pull_account(store, &connection, None) {
            self.runtime.block_on(
                self.live
                    .as_mut()
                    .expect("account binding initialized live replication")
                    .fail_account(error.as_ref()),
            )?;
            return Err(error);
        }
        Ok(prepared)
    }

    pub(super) fn finish_account_sync(
        &mut self,
        store: &Arc<LocalStore>,
        prepared: Option<crate::engine::live::PreparedAccount>,
    ) -> Result<()> {
        let Some(prepared) = prepared else {
            return self.account_metadata_ready(store);
        };
        let result = (|| {
            let publisher = self.live.as_ref().ok_or("live account unavailable")?.publisher();
            let slots = self
                .live
                .as_ref()
                .expect("account binding initialized live replication")
                .apply_slots();
            let ready = publisher.account_ready_volumes();
            let mut cursor = None;
            while let Some(record) = store.pending_account_record(cursor)? {
                cursor = Some(record.key);
                if store
                    .account_record_dependencies(&record)?
                    .into_iter()
                    .flatten()
                    .all(|volume| ready.contains(&volume))
                {
                    let _permit = self.runtime.block_on(slots.acquire())?;
                    if store.stage_account_record(&record)?.is_none() {
                        store.adopt_account_record(&record.key)?;
                    }
                }
            }
            self.push_account(store)?;
            self.runtime.block_on(
                self.live
                    .as_mut()
                    .expect("account binding initialized live replication")
                    .finish_account(prepared),
            )
        })();
        if let Err(error) = &result {
            self.runtime.block_on(
                self.live
                    .as_mut()
                    .expect("account binding initialized live replication")
                    .fail_account(error.as_ref()),
            )?;
        }
        result?;
        self.account_metadata_ready(store)
    }

    pub(super) fn recover_account(
        &mut self,
        store: &Arc<LocalStore>,
        kind: crate::engine::live::RecoveryKind,
    ) -> Result<()> {
        if !self.live.as_ref().is_some_and(|live| live.account_recovery_is_current(kind)) {
            return Err("account recovery changed or failed before bootstrap".into());
        }
        // No unrelated volume pulls or admissions. Existing capability proofs
        // survive a transport reconnect and account-only gap recovery.
        let prepared = self.prepare_account_sync(store)?;
        // The receive checkpoint completes recovery. Outgoing invitations can
        // depend on volumes that this worker initializes after recovery returns.
        self.finish_account_sync(store, Some(prepared))
    }

    pub(crate) fn pull_recovery_fences(
        &mut self,
        store: &LocalStore,
        key: &[u8; 16],
    ) -> Result<()> {
        // Account-key recovery is available before the current agreement. Keep
        // this authenticated pull separate from the transport admitted for sync.
        self.authenticate(store)?;
        if self.identity.account_id()? != *store.account().id.as_bytes() {
            return Err(
                "The account on the sync service doesn’t match the one on this device.".into()
            );
        }
        let connection =
            self.authenticated_transport().ok_or("Disconnected from the sync service")?;
        self.pull_account(store, &connection, Some(key))
    }

    fn pull_account(
        &mut self,
        store: &LocalStore,
        connection: &ApConnection,
        recovery_key: Option<&[u8; 16]>,
    ) -> Result<()> {
        let _timing = crate::trace::Interval::new("account.bootstrap_pull");
        let database = match recovery_key {
            Some(_) => store.open_account_replica()?,
            None => store.account_replica()?,
        };
        let request = ServiceRequest::SyncAccount {
            operation_id: Id::generate()?.to_string(),
            direction: SyncDirection::Pull,
        };
        // Transport retains a pinned read snapshot and bounded file journals,
        // never the account writer or profile gate.
        let prepared = self.runtime.block_on(async {
            let mut stream = wire::begin(connection, &request).await?;
            wire::response(&mut stream, request.operation_id()).await?;
            let mut output = Vec::new();
            let mut receiver = kvdb::sync::PreparedSync::new(
                &database,
                crate::store::sync_staging(&store.profile_path().join(crate::paths::STAGING))?,
                crate::store::sync_journal(
                    &store.profile_path().join(crate::paths::STAGING),
                    JOURNAL_BYTES,
                )?,
                JOURNAL_BYTES,
                &mut output,
            )?;
            loop {
                wire::send_data(&mut stream, &output).await?;
                output.clear();
                let input = sync_payload(
                    wire::receive_transfer(&mut stream).await?,
                    request.operation_id(),
                )?;
                if receiver.process(&input, &mut output)? == SyncStatus::Done {
                    break;
                }
            }
            let prepared = receiver.finish()?;
            // End the account exchange before requesting World backings. AP
            // holds a bulk transfer slot until it receives this final frame.
            wire::send_data(&mut stream, &output).await?;
            stream.finish()?;
            let response = wire::response(&mut stream, request.operation_id()).await?;
            let receipt: SnapshotReceipt =
                serde_json::from_value(response.data.ok_or("missing account receipt")?)?;
            let _ = receipt.root;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(prepared)
        })?;
        let slots = self.live.as_ref().map(|live| live.apply_slots());
        let _permit =
            slots.as_ref().map(|slots| self.runtime.block_on(slots.acquire())).transpose()?;
        if let Some(secret) = recovery_key {
            return Ok(store.recover_account_fences(secret, prepared)?);
        }
        let mut capture_error = None;
        let merged = store.merge_account_snapshot_with(prepared, |world| {
            self.recover_world(store, world).map_err(|error| {
                // Carry the original transport or store error through the
                // store's callback so bootstrap can classify a lost connection.
                capture_error = Some(error);
                crate::store::Error::Internal("World recovery interrupted account bootstrap")
            })
        });
        if let Some(error) = capture_error {
            return Err(error);
        }
        merged?;
        Ok(())
    }

    fn push_account(&self, store: &LocalStore) -> Result<()> {
        store.check_account_authority()?;
        let _timing = crate::trace::Interval::new("account.bootstrap_push");
        let database = store.account_replica()?;
        let request = ServiceRequest::SyncAccount {
            operation_id: Id::generate()?.to_string(),
            direction: SyncDirection::Push,
        };
        let connection = self.connection.as_ref().ok_or("Disconnected from the sync service")?;
        self.runtime.block_on(async {
            store.check_account_authority()?;
            let mut stream = wire::begin(connection, &request).await?;
            wire::response(&mut stream, request.operation_id()).await?;
            let mut sender = SyncSender::new(&database)?;
            let mut output = vec![0; 64 * 1024];
            loop {
                let input = sync_payload(
                    wire::receive_transfer(&mut stream).await?,
                    request.operation_id(),
                )?;
                let status = sender.process(&input)?;
                let mut sent = false;
                loop {
                    let count = sender.write_output(&mut output)?;
                    if count == 0 {
                        break;
                    }
                    store.check_account_authority()?;
                    wire::send_data(&mut stream, &output[..count]).await?;
                    sent = true;
                }
                if status == SyncStatus::Done {
                    if sent {
                        sender.process(&sync_payload(
                            wire::receive_transfer(&mut stream).await?,
                            request.operation_id(),
                        )?)?;
                    }
                    break;
                }
            }
            stream.finish()?;
            let response = wire::response(&mut stream, request.operation_id()).await?;
            let receipt: SnapshotReceipt =
                serde_json::from_value(response.data.ok_or("missing account receipt")?)?;
            // Other devices may concurrently change AP state; the returned root
            // is not an acknowledgment of the source snapshot's exact root.
            let _ = receipt.root;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
    }

    pub(crate) fn publish_backup_deletions(&mut self, store: &Arc<LocalStore>) -> Result<()> {
        self.initialize_account(store)?;
        if !store.has_pending_backup_deletions()? {
            return Ok(());
        }
        let live = self.live.as_ref().ok_or("live account unavailable")?;
        let result = self.runtime.block_on(live.publisher().fence_account());
        // Unrelated records can still await volume provisioning. Only an
        // unacknowledged deletion can invalidate this backup's omission.
        if store.has_pending_backup_deletions()? {
            result?;
            return Err("volume deletion has not reached the account".into());
        }
        Ok(())
    }
}
