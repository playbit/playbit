//! Per-run private stores for native app execution. Only immutable content inodes are shared.
use super::*;
#[cfg(test)]
use crate::package::AutomaticVolumeRole as Role;
#[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
use crate::package::Package;
use crate::store::EntryId;
#[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
use crate::store::change_feed::CommittedChangeFeed;
use std::collections::BTreeSet;

/// Called on the preparation worker. A zero byte count is a cancellation checkpoint.
/// A fetch supplies the exact authorized plaintext into a run-owned newly created file.
pub(crate) trait IncognitoPreparation {
    fn progress(&self, volume: Id, copied: u64) -> Result<()>;
    fn fetch_blob(
        &self,
        access: &Access,
        version: &BlobVersion,
        target: &mut fs::File,
    ) -> Result<()>;
}

pub(in crate::store::local) struct Incognito {
    directory: PathBuf,
    cleanup: Option<std::sync::mpsc::Sender<IncognitoCleanup>>,
    storage: Option<RunStorage>,
    pub(in crate::store::local) volumes: Mutex<BTreeSet<Id>>,
    pub(in crate::store::local) source: Arc<LocalStore>,
    verified_session: std::sync::OnceLock<(String, blake3::Hash)>,
}

// Drop order: both the catalog and every cached replica close while the worker
// still holds the profile's exclusive OS lock. The directory can then be removed.
struct RunStorage {
    _metadata: Arc<Database>,
    _replicas: Arc<Mutex<OpenDatabases>>,
    _lock: Arc<ProfileLock>,
}

pub(crate) struct IncognitoCleanup {
    directory: PathBuf,
    storage: Option<RunStorage>,
}
impl IncognitoCleanup {
    pub(crate) fn reclaim(self) {
        drop(self.storage);
        if let Err(error) = fs::remove_dir_all(self.directory) {
            crate::diagnostic!("Failed to remove incognito directory: {error}");
        }
    }
}

impl Drop for Incognito {
    fn drop(&mut self) {
        let cleanup = IncognitoCleanup {
            directory: std::mem::take(&mut self.directory),
            storage: self.storage.take(),
        };
        if let Some(worker) = self.cleanup.take() {
            // The last store user may be a File binding on the engine thread.
            // Its preparation worker closes redb and removes the tree before releasing its credit.
            if worker.send(cleanup).is_err() {
                crate::diagnostic!("Incognito cleanup worker stopped before store release");
            }
        } else {
            // The standalone test constructor has no preparation worker.
            cleanup.reclaim();
        }
    }
}

impl Incognito {
    /// A run owns one session. Reuse only its verified seed-to-public-ID
    /// derivation. The caller validates the current record on every read.
    pub(in crate::store::local) fn session_id_matches(
        &self,
        id: &str,
        seed: &Seed,
    ) -> Result<bool> {
        let digest = blake3::hash(seed);
        if self.verified_session.get().is_some_and(|(known, hash)| known == id && *hash == digest) {
            return Ok(true);
        }
        let derived = crate::store::session_id(seed)?;
        if derived != id {
            return Ok(false);
        }
        self.verified_session.get_or_init(|| (derived, digest));
        Ok(true)
    }
}

impl LocalStore {
    #[cfg(all(not(target_os = "ios"), feature = "process"))]
    pub(crate) fn open_incognito_with_wake(
        self: &Arc<Self>,
        path: &Path,
        cleanup: std::sync::mpsc::Sender<IncognitoCleanup>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        self.open_incognito_store(path, Some(cleanup), || {
            Ok(CommittedChangeFeed::with_wake(Id::generate()?, wake))
        })
    }

    #[cfg(test)]
    fn open_incognito(self: &Arc<Self>, path: &Path) -> Result<Self> {
        self.open_incognito_store(path, None, || {
            CommittedChangeFeed::new(Id::generate()?).map_err(io)
        })
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    fn open_incognito_store(
        self: &Arc<Self>,
        path: &Path,
        cleanup: Option<std::sync::mpsc::Sender<IncognitoCleanup>>,
        changes: impl FnOnce() -> Result<CommittedChangeFeed>,
    ) -> Result<Self> {
        let owned = self.path.join(crate::paths::INCOGNITO_RUNS);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::InvalidInput("invalid incognito directory"))?;
        Id::parse(name)?;
        let canonical = path.canonicalize().map_err(io)?;
        if self.is_incognito()
            || canonical != owned.join(name)
            || !fs::symlink_metadata(path).map_err(io)?.is_dir()
            || fs::read_dir(&canonical).map_err(io)?.next().is_some()
        {
            return Err(Error::InvalidInput(
                "incognito requires a fresh run directory under profile staging",
            ));
        }
        let mut run = Incognito {
            directory: canonical,
            cleanup,
            storage: None,
            source: self.clone(),
            volumes: Default::default(),
            verified_session: Default::default(),
        };
        let mut private = Self::open_with_changes(
            RecoveryPersistence::Ephemeral(Mutex::new(None)),
            &run.directory,
            None,
            |_, fresh| {
                if fresh {
                    Ok(())
                } else {
                    Err(Error::InvalidInput("incognito profile already exists"))
                }
            },
            || {
                let (mut device, seed) = generate_account()?;
                device.id = self.account.id;
                Ok((device, seed))
            },
            changes,
        )?;
        // Local scope addresses are derived from the installation. Device signing
        // material, enrollment, account recovery and publisher seeds stay separate.
        private.installation = self.installation;
        let mut tx = private.metadata.begin_write(now_unix_secs())?;
        tx.put(b"installation", self.installation.as_bytes())?;
        tx.commit()?;
        if run.cleanup.is_some() {
            run.storage = Some(RunStorage {
                _metadata: private.metadata.clone(),
                _replicas: private.open.clone(),
                _lock: private._lock.clone(),
            });
        }
        private.incognito_directory = Some(run);
        Ok(private)
    }

    pub(crate) fn is_incognito(&self) -> bool {
        self.incognito_directory.is_some()
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    fn owned_incognito<'a>(&self, private: &'a Self) -> Result<&'a Incognito> {
        private
            .incognito_directory
            .as_ref()
            .filter(|run| std::ptr::eq(run.source.as_ref(), self) && run.directory == private.path)
            .ok_or(Error::AccessDenied("incognito source profile differs"))
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    pub(crate) fn prepare_incognito(
        &self,
        private: &Self,
        request: SessionCreation,
        package: &Package,
        grants: &[PersonalVolumeGrant],
        work: &dyn IncognitoPreparation,
    ) -> Result<Session> {
        self.owned_incognito(private)?;
        if package.identity().map_err(package_error)? != &request.app
            || package.id().map_err(package_error)? != request.resolved_build_id
        {
            return Err(Error::AccessDenied("incognito package differs from the selected build"));
        }
        if grants.len() > playbit_api::abi::syscall::MAX_VOLUMES - 1 {
            return Err(Error::LimitExceeded);
        }
        self.require_account_authority()?;
        let seed = random_array::<SEED_BYTES>()?;
        let slots = private.resolve_automatic_volume_addresses(
            &request.app,
            &crate::store::session_id(&seed)?,
            request.root_volume,
            request.user_volume,
        )?;
        let personal: Vec<_> = grants
            .iter()
            .map(|grant| grant.volume)
            .filter(|volume| *volume != request.root_volume)
            .collect();
        Self::validate_incognito_grant_slots(&slots, &personal)?;
        self.validate_incognito_mounts(&personal)?;
        self.retain_incognito_package(private, package)?;
        // The source has no record of this fresh session. Session-derived slots
        // initialize only inside the run, using the original creation build.
        let mut selected = self.incognito_automatic_volumes(&slots, request.app.publisher)?;
        selected.extend(personal);
        self.install_incognito_volumes(private, &selected, work)?;
        let session = private.bind_automatic_session(request, Some(seed), Some(package))?;
        private.check_incognito_binding(&Access::owner(self.account.id), &session, None)?;
        let personal = grants
            .iter()
            .filter(|grant| {
                grant.volume != session.root_volume && Some(grant.volume) != session.shared_volume
            })
            .cloned()
            .collect();
        private.select_personal_volumes(&session.id, personal)?;
        Ok(session)
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    fn incognito_automatic_volumes(
        &self,
        slots: &[automatic::AutomaticVolumeAddress],
        publisher: Id,
    ) -> Result<Vec<Id>> {
        let mut selected = Vec::new();
        for slot in slots.iter().filter(|slot| !slot.role.is_session()) {
            if slot.role == crate::package::AutomaticVolumeRole::Root
                && !slot.overridden
                && publisher != self.account.id
            {
                // A foreign World can be unavailable before the run starts.
                // Its publisher alone can initialize this address in the run.
                let access = Access::owner(self.account.id);
                let operations = self.access_operations(&access, slot.volume)?;
                let _guards = operations.lock()?;
                let admitted = self.volume(slot.volume).and_then(|_| {
                    self.authorize(&access, &self.index(slot.volume)?, Permission::Read)
                });
                match admitted {
                    Ok(()) => {}
                    Err(
                        Error::AccessDenied(_)
                        | Error::ParticipantRevoked { .. }
                        | Error::NotFound(_),
                    ) => continue,
                    Err(error) => return Err(error),
                }
            } else {
                self.require_volume_available(slot.volume)?;
                if !slot.overridden
                    && get::<Volume>(&self.metadata, format!("volume/{}", slot.volume).as_bytes())?
                        .is_none()
                {
                    self.check_app_data_erasure(slot.volume, slot.role)?;
                    continue;
                }
            }
            selected.push(slot.volume);
        }
        Ok(selected)
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    pub(crate) fn validate_incognito_grant_slots(
        slots: &[automatic::AutomaticVolumeAddress],
        volumes: &[Id],
    ) -> Result<()> {
        for (index, slot) in slots.iter().enumerate() {
            if slots[..index].iter().any(|prior| prior.volume == slot.volume) {
                return Err(Error::InvalidInput("incognito automatic volumes must be distinct"));
            }
            if volumes.contains(&slot.volume) {
                return Err(Error::InvalidInput(
                    "the selected volume is already an automatic mount",
                ));
            }
        }
        Ok(())
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    pub(crate) fn capture_incognito_mounts(
        &self,
        private: &Self,
        volumes: &[Id],
        work: &dyn IncognitoPreparation,
    ) -> Result<()> {
        self.owned_incognito(private)?;
        self.validate_incognito_mounts(volumes)?;
        self.install_incognito_volumes(private, volumes, work)
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    fn validate_incognito_mounts(&self, volumes: &[Id]) -> Result<()> {
        if volumes.len() > playbit_api::abi::syscall::MAX_VOLUMES - 1 {
            return Err(Error::LimitExceeded);
        }
        if !volumes.is_empty() {
            let eligible = self.personal_volumes()?;
            if volumes.iter().any(|id| !eligible.iter().any(|candidate| candidate.id == *id)) {
                return Err(Error::AccessDenied("ineligible incognito personal volume"));
            }
        }
        Ok(())
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    fn install_incognito_volumes(
        &self,
        private: &Self,
        volumes: &[Id],
        work: &dyn IncognitoPreparation,
    ) -> Result<()> {
        let run = self.owned_incognito(private)?;
        let mut existing = run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?
            .clone();
        let mut snapshots = Vec::new();
        let access = Access::owner(self.account.id);
        let missing: Vec<_> = volumes.iter().copied().filter(|id| existing.insert(*id)).collect();
        if existing.len() > playbit_api::abi::syscall::MAX_VOLUMES + 6 {
            return Err(Error::LimitExceeded);
        }
        for volume in missing {
            let snapshot = self.capture_with(&access, volume, Some((&private.path, work)))?;
            prepare_incognito_index(&snapshot, work)?;
            snapshots.push(snapshot);
        }
        if snapshots.is_empty() {
            return Ok(());
        }
        for snapshot in &snapshots {
            work.progress(snapshot.volume, 0)?;
            let operations = self.access_operations(&access, snapshot.volume)?;
            let _guards = operations.lock()?;
            self.authorize(&access, &self.index(snapshot.volume)?, Permission::Read)?;
        }
        private.commit_incognito_volumes(run, snapshots, work)
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    fn commit_incognito_volumes(
        &self,
        run: &Incognito,
        mut snapshots: Vec<VolumeSnapshot>,
        work: &dyn IncognitoPreparation,
    ) -> Result<()> {
        let directory =
            crate::paths::private_directory(&self.path, crate::paths::VOLUMES).map_err(io)?;
        let _private = self.lock_profile()?;
        let captured = run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?;
        snapshots.retain(|snapshot| !captured.contains(&snapshot.volume));
        if captured.len() + snapshots.len() > playbit_api::abi::syscall::MAX_VOLUMES + 6 {
            return Err(Error::LimitExceeded);
        }
        // The profile lock serializes all mount additions. Guest data access
        // can continue checking the earlier registry while manifests are read.
        drop(captured);
        // All directories and one profile transaction become visible together. A
        // failed later rename, canceled mount or failed commit drops every new path.
        let mut moved = InstalledDirectories::default();
        let mut tx = self.metadata.begin_write(now_unix_secs())?;
        for snapshot in &snapshots {
            work.progress(snapshot.volume, 0)?;
            let manifest = snapshot.manifest()?;
            let metadata = manifest.begin_read()?;
            for item in metadata.iter_from(b"profile/") {
                let (key, bytes) = item?;
                let Some(key) = key.strip_prefix(b"profile/") else { break };
                tx.put(key, &bytes)?;
            }
            drop(metadata);
            drop(manifest);
            fs::remove_file(snapshot.directory.0.join(MANIFEST_FILE)).map_err(io)?;
            let target = directory.join(snapshot.volume.to_string());
            if target.try_exists().map_err(io)? {
                return Err(Error::InvalidInput("incognito volume already has private data"));
            }
            fs::rename(&snapshot.directory.0, &target).map_err(io)?;
            moved.0.push(target);
        }
        let mut captured = run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?;
        tx.commit()?;
        captured.extend(snapshots.iter().map(|snapshot| snapshot.volume));
        moved.0.clear();
        Ok(())
    }

    pub(super) fn capture_incognito_metadata(
        &self,
        capture: &Capture<'_>,
        catalog: kvdb::ReadTxn<'_, RedbStorage>,
    ) -> Result<()> {
        let volume = capture.snapshot.volume;
        let mut tx = capture.manifest.begin_write(now_unix_secs())?;
        for key in [
            format!("volume/{volume}"),
            format!("credentials/{volume}"),
            format!("automatic-volume/{volume}"),
            initialization::receipt_key(volume),
            format!("world-projection/{volume}"),
            format!("world-credentialed/{volume}"),
            self.volume_offer_key(volume),
            self.volume_decision_key(volume),
        ] {
            if let Some(value) = catalog.get(key.as_bytes())? {
                tx.put(format!("profile/{key}").as_bytes(), &value)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    fn retain_incognito_package(&self, private: &Self, package: &Package) -> Result<()> {
        let now = now_unix_secs();
        let status = self.package_publisher_status(package, now).map_err(package_error)?;
        private.cache_publisher_status(status.claims.issuer, &status.to_bytes(), now)?;
        let build = package.id().map_err(package_error)?;
        let key = format!("publisher/admitted-build/{build}");
        if let Some(value) = self.metadata.begin_read()?.get(key.as_bytes())? {
            let admission = crate::package::signature::PackageAdmission::from_trusted_bytes(&value)
                .map_err(package_error)?;
            private.save_package_admission(&admission)?;
        }
        let directory =
            crate::paths::private_directory(&private.path, crate::paths::BUILDS).map_err(io)?;
        let file = directory.join(&build);
        if file.try_exists().map_err(io)? {
            let existing = private
                .authenticate_package(Package::open(&file).map_err(package_error)?, now)
                .map_err(package_error)?;
            if existing.digest() != package.digest() {
                return Err(Error::AccessDenied("incognito cached package differs"));
            }
        } else {
            let candidate = directory.join(format!("{}.candidate", Id::generate()?));
            let result = (|| {
                let mut target = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&candidate)
                    .map_err(io)?;
                package.write_to(&mut target).map_err(package_error)?;
                let copied = private
                    .authenticate_package(Package::open(&candidate).map_err(package_error)?, now)
                    .map_err(package_error)?;
                if copied.digest() != package.digest() {
                    return Err(Error::AccessDenied("incognito package changed during import"));
                }
                fs::rename(&candidate, &file).map_err(io)
            })();
            if candidate.try_exists().map_err(io)? {
                fs::remove_file(&candidate).map_err(io)?;
            }
            result?;
        }
        Ok(())
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    pub(crate) fn update_incognito_build(
        &self,
        private: &Self,
        previous: &Session,
        package: &Package,
    ) -> Result<Session> {
        self.owned_incognito(private)?;
        if package.identity().map_err(package_error)? != &previous.app {
            return Err(Error::AccessDenied("incognito rebuild app differs"));
        }
        self.retain_incognito_package(private, package)?;
        let build = package.id().map_err(package_error)?;
        let mut candidate = previous.clone();
        candidate.resolved_build_id = build.clone();
        let source_access = Access::owner(self.account.id);
        let operations = self.access_operations(&source_access, candidate.replica_volume())?;
        let _guards = operations.lock()?;
        private.check_incognito_binding(&source_access, &candidate, None)?;
        private.select_development_build(previous, &build)?;
        private.session(&previous.id)
    }

    pub(in crate::store::local) fn incognito_locks(
        &self,
        volumes: &[Id],
    ) -> Result<Option<Box<SourceLocks<'_>>>> {
        let Some(run) = &self.incognito_directory else { return Ok(None) };
        let consent = run.source.lock_account_authority()?;
        let captured = run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?;
        let mut source_ids = [Id::from_bytes([0; 16]); MAX_OPERATION_VOLUMES];
        let mut count = 0;
        for volume in volumes {
            if captured.contains(volume) {
                source_ids[count] = *volume;
                count += 1;
            }
        }
        drop(captured);
        let source = run.source.operations(&source_ids[..count])?;
        Ok(Some(Box::new(SourceLocks { _consent: consent, handles: source.handles })))
    }

    /// A publisher World qualifies data in that World. An explicit Root is
    /// also the session's authority for its other targets and control calls.
    pub(in crate::store::local) fn check_incognito_binding(
        &self,
        access: &Access,
        session: &Session,
        target: Option<Id>,
    ) -> Result<bool> {
        let Some(run) = &self.incognito_directory else { return Ok(false) };
        let source = &run.source;
        source.require_account_authority()?;
        let root = session.root_volume;
        if target != Some(root)
            && (session.shared_volume.is_some() || self.has_implicit_local_root(session)?)
        {
            return Ok(false);
        }
        if !run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?
            .contains(&root)
        {
            return Ok(false);
        }
        let principal = Access::owner(access.account);
        let db = source.db(root, DatabaseId::Index)?;
        let index = db.begin_read()?;
        if let Some((volume, expected)) = access.personal_incarnation
            && target == Some(root)
            && volume == root
            && expected != Id::from_bytes([0; 16])
            && expected != source.world_file_epoch_at(session, &index)?
        {
            return Err(Error::AccessDenied("World File grant changed"));
        }
        Self::check_dependency_authority_at(&index, access.account)?;
        Self::check_authority_marker_at(&index, access.account, None)?;
        let policy = MetadataPolicy::read_snapshot(&index, MetadataPolicy::MAX_MATERIALIZED_BYTES)?;
        source.admit_access(&principal, &policy)?;
        policy.authorize(access.account, Permission::Read)?;
        if policy.volume().owner != access.account {
            if session.is_distinct_world(root) {
                policy.admit_world(access.account, session)?;
            } else {
                policy.admit(access.account, session, root)?;
            }
        }
        Ok(true)
    }

    /// The logical World always exists. Only a captured canonical World has a
    /// source File grant whose withdrawal and restoration must retire old handles.
    #[cfg(any(
        test,
        feature = "native-runtime",
        feature = "wasm-runtime",
        all(not(target_os = "ios"), feature = "process")
    ))]
    pub(crate) fn incognito_world_file_epoch(&self, session: &Session) -> Result<Id> {
        let zero = Id::from_bytes([0; 16]);
        let Some(run) = &self.incognito_directory else { return Ok(zero) };
        if !run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?
            .contains(&session.root_volume)
        {
            return Ok(zero);
        }
        let source = &run.source;
        // The engine advertises an epoch from committed snapshots without waiting for a
        // source writer. File operations fence and recheck that epoch before accessing data.
        let db = match source.db(session.root_volume, DatabaseId::Index) {
            Ok(db) => db,
            Err(Error::NotFound(_)) => return Ok(zero),
            Err(error) => return Err(error),
        };
        source.world_file_epoch_at(session, &db.begin_read()?)
    }

    /// Read only records that qualify this account and build. Data, entry
    /// ACLs, volume labels and provisions for other builds leave the grant intact.
    fn world_file_epoch_at(
        &self,
        session: &Session,
        index: &kvdb::ReadTxn<'_, RedbStorage>,
    ) -> Result<Id> {
        use crate::store::authority::{Barrier, barrier_key, catalog_key};
        let account = self.account.id;
        let mut digest =
            blake3::Hasher::new_derive_key("app.playbit.incognito.world-file-grant.v1");
        digest.update(session.root_volume.as_bytes());
        digest.update(account.as_bytes());
        digest.update(session.resolved_build_id.as_bytes());
        let barrier = index.local_get(&barrier_key(account))?;
        digest.update(&Barrier::decode(barrier.as_deref())?.encode());
        digest.update(&[u8::from(index.local_get(&catalog_key(account))?.is_some())]);
        if account != session.app.publisher {
            for key in [
                crate::store::catalog::DEFAULT_PERMISSIONS_KEY.to_vec(),
                crate::store::catalog::provision_key(&session.resolved_build_id)?,
            ] {
                let clock = index.get_with_clock(&key)?.map(|(clock, _)| clock.as_u64());
                digest.update(&clock.unwrap_or_default().to_le_bytes());
            }
        }
        let revocations = self.db(session.root_volume, DatabaseId::Revocations)?;
        let tx = revocations.begin_read()?;
        let key = account.to_string();
        let revoked = tx.get_with_clock(key.as_bytes())?.map(|(clock, _)| clock);
        let clock = match revoked {
            Some(clock) => Some(clock),
            None => tx.is_del(key.as_bytes())?,
        };
        digest.update(&[u8::from(revoked.is_some())]);
        digest.update(&clock.map_or(0, |value| value.as_u64()).to_le_bytes());
        Ok(Id::from_bytes(digest.finalize().as_bytes()[..16].try_into().expect("ID width")))
    }

    /// Intersect live source permissions with private policy. A removed or renamed
    /// entry retains the same ACL; source namespace and data are never consulted.
    pub(in crate::store::local) fn incognito_permission(
        &self,
        access: &Access,
        volume: Id,
        entry: Option<EntryId>,
        permission: Permission,
    ) -> Result<()> {
        let Some(run) = &self.incognito_directory else { return Ok(()) };
        let source = &run.source;
        source.require_account_authority()?;
        if !run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?
            .contains(&volume)
        {
            return Ok(());
        }
        let principal = Access::owner(access.account);
        let db = source.db(volume, DatabaseId::Index)?;
        let index = db.begin_read()?;
        let policy = MetadataPolicy::read_snapshot(&index, MetadataPolicy::MAX_MATERIALIZED_BYTES)?;
        Self::check_authority_marker_at(&index, access.account, entry)?;
        source.admit_access(&principal, &policy)?;
        if let Some(entry) = entry {
            let private_index = self.db(volume, DatabaseId::Index)?;
            if private_index.begin_read()?.local_get(&source_entry_key(entry))?.is_none() {
                return policy.authorize(access.account, permission);
            }
            IndexSnapshot::new(db.begin_read()?).authorize_acl(
                policy.volume(),
                policy.default_permissions(),
                access.account,
                entry,
                permission,
            )
        } else {
            policy.authorize(access.account, permission)
        }
    }

    /// The calling authorization path still checks the ordinary private policy
    /// and consent using this actor.
    pub(in crate::store::local) fn entry_actor(
        &self,
        access: &Access,
        volume: &Volume,
        entry: EntryId,
        permission: Permission,
    ) -> Result<DataActor> {
        self.incognito_permission(access, volume.id, Some(entry), permission)?;
        self.data_actor(access, volume)
    }

    #[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
    pub(crate) fn refresh_incognito_authority(
        &self,
        previous: &mut Option<(Id, u64)>,
    ) -> Result<()> {
        let run = self
            .incognito_directory
            .as_ref()
            .ok_or(Error::InvalidInput("ordinary store has no incognito authority"))?;
        if previous.is_some() && *previous == run.source.delivery_revision() {
            return Ok(());
        }
        let volumes = run
            .volumes
            .lock()
            .map_err(|_| Error::Internal("incognito volume registry poisoned"))?
            .clone();
        let current =
            run.source.changes.forward_incognito_authority(*previous, &volumes, &self.changes);
        *previous = current;
        current.map(|_| ()).ok_or(Error::AccessDenied("incognito source authority is unavailable"))
    }

    #[cfg(all(feature = "process", not(target_os = "ios")))]
    pub(crate) fn decrypt_incognito_blob(
        &self,
        access: &Access,
        version: &BlobVersion,
        ciphertext: &mut impl Read,
        destination: &mut fs::File,
    ) -> Result<()> {
        self.validate_blob_version(access, version)?;
        crate::store::open_blob_to(
            &self.credentials(version.address.volume)?.blob_key,
            version,
            ciphertext,
            destination,
        )?;
        self.validate_blob_version(access, version)
    }
}

#[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
fn package_error(error: impl std::fmt::Display) -> Error {
    Error::System(error.to_string())
}

#[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
#[derive(Default)]
struct InstalledDirectories(Vec<PathBuf>);
#[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
impl Drop for InstalledDirectories {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(any(test, all(not(target_os = "ios"), feature = "process")))]
fn prepare_incognito_index(
    snapshot: &VolumeSnapshot,
    work: &dyn IncognitoPreparation,
) -> Result<()> {
    let volume = snapshot.volume;
    let manifest = snapshot.manifest()?;
    let metadata = manifest.begin_read()?;
    let index =
        open_replica(&snapshot.directory.0.join(DatabaseId::Index.file_name()), CACHE_BYTES)?;
    for item in metadata.iter_from(b"hydrate/") {
        let (key, value) = item?;
        if !key.starts_with(b"hydrate/") {
            break;
        }
        work.progress(volume, 0)?;
        let id: EntryId = decode(&value)?;
        let mut write = index.begin_write(now_unix_secs())?;
        crate::store::volume_index::mark_backing_ready(&mut write, id)?;
        write.commit()?;
    }
    let snapshot_index = IndexSnapshot::new(index.begin_read()?);
    let mut after = None;
    loop {
        work.progress(volume, 0)?;
        let page = snapshot_index.headers(after, 64)?;
        let mut write = index.begin_write(now_unix_secs())?;
        for entry in page.entries {
            write.local_indexes().put(&source_entry_key(entry.id), &[1])?;
            if entry.protocol == Some(crate::store::volume_index::DatabaseProtocol::BlobLog) {
                let path = snapshot.directory.0.join(DatabaseId::Entry(entry.id).file_name());
                if path.try_exists().map_err(io)? {
                    let backing = open_replica(&path, CACHE_BYTES)?;
                    crate::store::bloblog::Log {
                        database: &backing,
                        volume,
                        entry: entry.id,
                        encryption_key: None,
                        now: now_unix_secs(),
                    }
                    .index_captured_appends(|| work.progress(volume, 0))?;
                }
            }
        }
        write.commit()?;
        let Some(next) = page.next else { break };
        after = Some(next);
    }
    Ok(())
}

fn source_entry_key(entry: EntryId) -> [u8; 31] {
    let mut key = [0; 31];
    key[..16].copy_from_slice(b"incognito-entry/");
    key[16..].copy_from_slice(entry.as_bytes());
    key
}

#[cfg(test)]
mod tests;
