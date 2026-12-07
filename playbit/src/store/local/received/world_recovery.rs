//! A publisher's devices can initialize the same automatic World independently.
//! Only an untouched seed can yield its physical databases to an authenticated
//! owner capture. Existing sessions keep their identities and builds.
use super::*;
#[cfg(any(feature = "connected-engine", test))]
mod seed;
#[cfg(any(feature = "connected-engine", test))]
mod sessions;

const INSTALL: &[u8] = b"installing-owned-world/v1";
#[cfg(test)]
thread_local! { static STOP_AFTER_RETIRING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Installation {
    volume: Id,
    operation: Id,
    log: EntryId,
}

impl LocalStore {
    #[cfg(any(feature = "connected-engine", test))]
    pub(crate) fn prepare_world_recovery(
        &self,
        volume: &Volume,
        credentials: &Credentials,
        scope: &AppScope,
    ) -> Result<ReceivedVolume> {
        self.check_world_candidate(volume, credentials, scope)?;
        // Independent local data already rules out replacement. Check before
        // creating the stage or pulling from AP, then check under the install
        // gate again for edits made during the transfer.
        self.check_provisional_seed(volume.id, scope)?;
        self.prepare_received_with_key(volume.clone(), credentials.database_key)
    }

    #[cfg(any(feature = "connected-engine", test))]
    pub(crate) fn adopt_world_recovery(
        &self,
        volume: &Volume,
        credentials: &Credentials,
        scope: &AppScope,
        stage: ReceivedVolume,
        commit_allowed: impl FnOnce() -> bool,
    ) -> Result<()> {
        let candidate = stage.prepare_world_files(volume, credentials, self.account.id)?;
        let _authority = self.lock_account_authority()?;
        let gate = self.volume_operation(volume.id)?;
        let _guard = gate.lock()?;
        let _profile = self.lock_profile()?;
        self.check_world_candidate(volume, credentials, scope)?;
        let epoch = gate.write_epoch.snapshot()?;
        let log = self.check_provisional_seed(volume.id, scope)?;
        stage.check_canonical_seed(log)?;
        if self.authority_generation(volume.id)? != stage.authority_generation
            || self.pending_publication(volume.id)?.is_some()
            || self.metadata.begin_read()?.has(INSTALL)?
        {
            return Err(Error::LocalContention("World changed during credential recovery"));
        }
        let _backings = self.retire_app_volume_backings(
            volume.id,
            &[DatabaseId::Index, DatabaseId::Revocations, DatabaseId::Entry(log)],
        )?;
        if gate.write_epoch.snapshot()? != epoch {
            return Err(Error::LocalContention("World changed during credential recovery"));
        }
        let install = Installation { volume: volume.id, operation: stage.operation, log };
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        self.restore_world_capabilities(&mut tx, &candidate, credentials, scope)?;
        tx.put(INSTALL, &encode(&install)?)?;
        // Promoting the profile format is the first irreversible change.
        // Once admitted under these guards, complete the installation decision.
        if !commit_allowed() {
            return Err(Error::System("World recovery canceled".into()));
        }
        profile_format::enable_world_recovery(self, &mut tx)?;
        // A detached installation is a real mutation of this volume. Advance
        // its normal source epoch so a capture predating the switch cannot
        // mistake the replacement for its original idle backings.
        stage.metadata.bind_write_epoch(gate.write_epoch.clone())?;
        let mut index = stage.metadata.begin_write(now_unix_secs())?;
        index.local_indexes().put(INSTALL, install.operation.as_bytes())?;
        index.commit()?;
        // Retain the sealed files before a potentially uncertain commit. All
        // earlier exits remove the private stage. Reopen completes the decision.
        self.commit_world_install(tx, &stage, &gate, &install)?;
        drop(_profile);
        drop(stage);
        self.install_world_files(&install)?;
        self.finish_world_recovery(&gate, volume.id);
        Ok(())
    }

    #[cfg(any(feature = "connected-engine", test))]
    fn commit_world_install(
        &self,
        tx: kvdb::WriteTxn<'_, RedbStorage>,
        stage: &ReceivedVolume,
        gate: &VolumeOperation,
        install: &Installation,
    ) -> Result<()> {
        stage._directory.retain(true);
        gate.fence_publication(true);
        if let Err(error) = tx.commit() {
            match get::<Installation>(&self.metadata, INSTALL) {
                Ok(Some(decision)) if &decision == install => {}
                Ok(None) => {
                    stage._directory.retain(false);
                    self.finish_world_recovery(gate, install.volume);
                    return Err(error.into());
                }
                _ => {
                    return Err(Error::System(
                        "Could not verify World recovery. Reopen the profile to retry.".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn resume_world_recovery(&self) -> Result<()> {
        let Some(install) = get::<Installation>(&self.metadata, INSTALL)? else { return Ok(()) };
        let gate = self.volume_operation(install.volume)?;
        let _guard = gate.lock_for_publication()?;
        let profile = self.lock_profile()?;
        if get::<Installation>(&self.metadata, INSTALL)?.as_ref() != Some(&install) {
            return Ok(());
        }
        if self.pending_publication(install.volume)?.is_some() {
            return Err(Error::corrupt("World has overlapping publication decisions"));
        }
        gate.fence_publication(true);
        let _backings = self.retire_app_volume_backings(
            install.volume,
            &[DatabaseId::Index, DatabaseId::Revocations, DatabaseId::Entry(install.log)],
        )?;
        drop(profile);
        self.install_world_files(&install)?;
        self.finish_world_recovery(&gate, install.volume);
        Ok(())
    }

    fn finish_world_recovery(&self, gate: &VolumeOperation, volume: Id) {
        gate.fence_publication(false);
        self.changes.account_changed();
        self.changes.local_policy_changed();
        self.changes.observed_changed(Some(volume));
    }

    pub(super) fn world_install_pending(&self, volume: Id) -> Result<bool> {
        Ok(get::<Installation>(&self.metadata, INSTALL)?
            .is_some_and(|value| value.volume == volume))
    }

    /// The profile+volume gates reserve all three names. Each rename has a
    /// directory fsync before the next transition. Once the journal disappears,
    /// the released volume layout and its profile credentials agree.
    fn install_world_files(&self, install: &Installation) -> Result<()> {
        // Complete the prior physical decision even if a later user-authorized
        // deletion fenced reads. Neither the descriptor nor its tombstone changes here.
        let volume: Volume = required(&self.metadata, format!("volume/{}", install.volume))?;
        if volume.owner != self.account.id
            || self.automatic_binding(volume.id)?.is_none()
            || install.operation == Id::from_bytes([0; 16])
        {
            return Err(Error::corrupt("invalid owned World installation"));
        }
        let parent = self.path.join(crate::paths::VOLUMES);
        let live = parent.join(volume.id.to_string());
        let base = self.path.join(crate::paths::RECEIVED).join(install.operation.to_string());
        let old = base.join("previous");
        let new = base.join("install");
        if new.try_exists().map_err(io)? {
            if !old.try_exists().map_err(io)? {
                fs::rename(&live, &old).map_err(io)?;
            }
            sync_directory(&base)?;
            sync_directory(&parent)?;
            #[cfg(test)]
            if STOP_AFTER_RETIRING.replace(false) {
                return Err(Error::System("interrupted World recovery".into()));
            }
            if live.try_exists().map_err(io)? {
                return Err(Error::corrupt("World replacement has conflicting retained files"));
            }
            fs::rename(&new, &live).map_err(io)?;
        }
        sync_directory(&parent)?;
        if base.try_exists().map_err(io)? {
            sync_directory(&base)?;
        }
        let index = open_replica(&live.join(DatabaseId::Index.file_name()), STAGED_CACHE_BYTES)?;
        let key = self.credentials(volume.id)?.database_key;
        if index.meta().hash_key != DatabaseId::Index.hash_key(&key, volume.id)
            || index.begin_read()?.local_get(INSTALL)?.as_deref()
                != Some(install.operation.as_bytes())
        {
            return Err(Error::corrupt("World installation marker differs"));
        }
        drop(index);
        if base.try_exists().map_err(io)? {
            fs::remove_dir_all(&base).map_err(io)?;
            sync_directory(base.parent().expect("receive directory has a parent"))?;
        }
        let _profile = self.lock_profile()?;
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        tx.del(INSTALL)?;
        tx.commit()?;
        // The capture supplies the World label too. Invalidate running guests'
        // cached names once the replacing index is available, including on resume.
        self.volume_names_generation.fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

#[cfg(any(feature = "connected-engine", test))]
impl ReceivedVolume {
    fn check_canonical_seed(&self, log: EntryId) -> Result<()> {
        let tx = self.metadata.begin_read()?;
        let genesis = tx.get_with_clock(&FORMAT_KEY)?.ok_or(Error::UnsupportedVolumeFormat)?.0;
        let index = volume_index::IndexSnapshot::new(tx);
        let header = index.header(log)?;
        if header.deleted
            || header.protocol != Some(volume_index::DatabaseProtocol::BlobLog)
            || index.created_clock(log)? != genesis.as_u64()
            || !index.backing_ready(log)?
        {
            return Err(Error::AccessDenied("World no longer has the initialized append log"));
        }
        Ok(())
    }

    /// Prepare all files outside store gates. The received namespace receipt
    /// qualifies the empty target independently of the provisional namespace.
    fn prepare_world_files(
        &self,
        volume: &Volume,
        credentials: &Credentials,
        owner: Id,
    ) -> Result<Volume> {
        if !self.authority_qualified
            || self.entry_scope.is_some()
            || !self.identity.same_identity(volume)
            || self.volume != volume.id
            || self.database_key != credentials.database_key
        {
            return Err(Error::AccessDenied(
                "owned World requires a complete authenticated AP capture",
            ));
        }
        let descriptor = MetadataPolicy::read(&self.metadata)?.volume;
        if !descriptor.same_identity(volume)
            || descriptor.owner != owner
            || participant_revoked(&self.revocations, owner)?
        {
            return Err(Error::AccessDenied("owned World capture identity or participant differs"));
        }
        let install = self._directory.0.join("install");
        fs::DirBuilder::new().mode(0o700).create(&install).map_err(io)?;
        namespace::qualify_fresh_world(self)?;
        let mut after = None;
        loop {
            let page = self.database_page(after)?;
            for database in page.databases {
                let DatabaseId::Entry(entry) = database else {
                    unreachable!("named database page")
                };
                let policy = DatabasePolicy::read_source(&self.metadata, database)?;
                let ready = volume_index::IndexSnapshot::new(self.metadata.begin_read()?)
                    .source_backing_ready(entry)?;
                // An AP owner capture includes the namespace of peer-only
                // entries, but cannot supply or qualify their backing bytes.
                match policy.authorize_reader(ReplicaReader::Service).and_then(|()| {
                    policy.authorize_reader(ReplicaReader::SessionParticipant(owner.into()))
                }) {
                    Err(Error::AccessDenied(_)) if !ready => continue,
                    other => other?,
                }
                if !ready {
                    return Err(Error::NotFound("owned World backing is not available"));
                }
                self.link_world_backing(&install, database)?;
            }
            let Some(next) = page.next else { break };
            after = Some(next);
        }
        self.link_world_backing(&install, DatabaseId::Index)?;
        self.link_world_backing(&install, DatabaseId::Revocations)?;
        sync_directory(&install)?;
        sync_directory(&self._directory.0)?;
        let parent = self._directory.0.parent().expect("received directory has a parent");
        sync_directory(parent)?;
        sync_directory(parent.parent().expect("received stages are nested in the profile"))?;
        Ok(descriptor)
    }

    fn link_world_backing(&self, install: &Path, db: DatabaseId) -> Result<()> {
        let from = self._directory.0.join(db.file_name());
        let to = install.join(db.file_name());
        fs::hard_link(from, &to).map_err(io)?;
        fs::File::open(to).and_then(|file| file.sync_all()).map_err(io)
    }
}

#[cfg(test)]
mod tests;
