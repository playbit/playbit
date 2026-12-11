//! One full synchronization, yielded only between completed durable units.
//! The continuation owns its finite catalog and first failure until terminal completion.
use super::*;

enum Phase {
    Registrations,
    Owned,
    Sessions,
    Files,
    Finish,
}

pub(crate) struct Synchronization {
    phase: Phase,
    volumes: Vec<Id>,
    sessions: Vec<Session>,
    synchronized: Vec<usize>,
    unavailable_sessions: BTreeSet<String>,
    // Captured reconnect scopes can fail before this pass selects its catalog.
    denied_catalogs: Vec<(String, Id)>,
    next: usize,
    total: usize,
    scope: ClientScope,
    first_error: Option<Box<dyn std::error::Error + Send + Sync>>,
    // Wall time covers the entire synchronization, including foreground loans.
    _timing: crate::trace::Interval,
}

#[cfg(all(feature = "test-support", feature = "app-host"))]
impl crate::engine::Engine {
    /// Let real-AP tests interleave local first use after the owner and listener passes.
    pub fn sync_at_first_session_for_test(&self) -> bool {
        self.synchronization
            .as_ref()
            .is_some_and(|sync| matches!(sync.phase, Phase::Sessions) && sync.next == 0)
    }
}

impl Synchronization {
    pub(in crate::engine) fn new(
        store: &LocalStore,
        scope: ClientScope,
        timing: crate::trace::Interval,
    ) -> Result<Self> {
        let mut volumes = Vec::new();
        for volume in remote_volumes(store)? {
            if scope.admits(volume.id)
                && (volume.owner == store.account().id
                    || (!scope.provider() && store.has_direct_volume_grant(volume.id)?))
            {
                volumes.push(volume.id);
            }
        }
        Ok(Self {
            total: volumes.len(),
            volumes,
            phase: Phase::Registrations,
            sessions: Vec::new(),
            synchronized: Vec::new(),
            unavailable_sessions: BTreeSet::new(),
            denied_catalogs: Vec::new(),
            next: 0,
            scope,
            first_error: None,
            _timing: timing,
        })
    }

    pub(super) fn advance(
        &mut self,
        remote: &mut Remote,
        store: &Arc<LocalStore>,
        active: &[String],
    ) -> Result<bool> {
        match self.phase {
            Phase::Registrations => self.registrations(remote, store)?,
            Phase::Owned => self.owned(remote, store, active)?,
            Phase::Sessions => self.session(remote, store, active)?,
            Phase::Files => self.files(remote, store, active)?,
            Phase::Finish => {
                let result = self
                    .completion_result(store, active)
                    .and_then(|_| remote.pending_subscription(store));
                remote.finish_synchronization(
                    store,
                    result,
                    &self.volumes,
                    &self.unavailable_sessions,
                    active,
                )?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn registrations(&mut self, remote: &Remote, store: &LocalStore) -> Result<()> {
        // Account catch-up can overlap locally queued registrations. Preserve
        // the post-account pass before admitting this catalog's owner roots.
        let result = remote
            .connection
            .as_ref()
            .ok_or_else(|| "Disconnected from the sync service".into())
            .and_then(|connection| {
                remote.sync_registrations(
                    store,
                    connection,
                    self.scope.selected(),
                    WorldRegistrations::Publish,
                )
            });
        match result {
            Ok(deferred) => {
                if let Some(&first) = deferred.first() {
                    self.volumes.retain(|volume| !deferred.contains(volume));
                    self.total = self.volumes.len();
                    self.retain_error(Err(sync_failure::volume(
                        store,
                        first,
                        wire::SharedServiceUpgradeRequired,
                    )));
                }
            }
            Err(error) => {
                self.retain_error(Err(error));
                self.next = self.volumes.len();
                if self.scope.provider() {
                    self.phase = Phase::Finish;
                    return Ok(());
                }
            }
        }
        self.phase = Phase::Owned;
        Ok(())
    }

    fn owned(
        &mut self,
        remote: &mut Remote,
        store: &Arc<LocalStore>,
        active: &[String],
    ) -> Result<()> {
        if let Some(volume) = self.volumes.get(self.next).copied() {
            remote.progress.set(
                Some(TransferProgress::Volumes { current: self.next + 1, total: self.total }),
                &remote.completion,
            );
            let result = store.volume(volume).map_err(Into::into).and_then(|descriptor| {
                if descriptor.owner == store.account().id {
                    remote.sync_owned_volume(store, descriptor)
                } else {
                    remote.sync_direct_volume(store, volume)?;
                    if !descriptor.share_key_with_service {
                        remote.checkpoint_direct_volume(volume)?;
                    }
                    Ok(())
                }
            });
            let ready = match &result {
                Ok(()) => true,
                Err(error) if error.is::<wire::SharedServiceUpgradeRequired>() => false,
                Err(_) => !store.is_publisher_world(volume)?,
            };
            self.retain_error(result.map_err(|error| sync_failure::volume(store, volume, error)));
            if ready && let Some(live) = &remote.live {
                self.retain_error(
                    remote
                        .runtime
                        .block_on(live.publisher().account_volume_ready(volume))
                        .map_err(|error| sync_failure::volume(store, volume, error)),
                );
            }
            self.next += 1;
            return Ok(());
        }
        if self.scope.provider() {
            return self.begin_files(store);
        }
        self.retain_error(remote.start_listeners(store, active));
        let sessions = store.sessions()?;
        // Retain the same catalog snapshot as synchronous full sync. Successful
        // session indices add no second catalog or new sidebar/live-slot limit.
        self.total = sessions.len();
        self.sessions = sessions;
        self.next = 0;
        self.phase = Phase::Sessions;
        Ok(())
    }

    fn session(
        &mut self,
        remote: &mut Remote,
        store: &Arc<LocalStore>,
        active: &[String],
    ) -> Result<()> {
        let Some(session) = self.sessions.get(self.next) else {
            self.retain_error(remote.checkpoint_pending_changes(store, active));
            return self.begin_files(store);
        };
        let index = self.next;
        self.next += 1;
        remote.progress.set(
            Some(TransferProgress::Sessions { current: self.next, total: self.total }),
            &remote.completion,
        );
        if !store.session_sync_requested(session, active)? {
            return Ok(());
        }
        match remote.sync_required_session(store, session) {
            Ok(()) => {
                self.synchronized.push(index);
                let world = remote.sync_optional_world(store, session, false);
                if let Err(error) = world {
                    self.retain_session_failure(index, error);
                }
            }
            Err(error) if error.is::<SessionBuildUnavailable>() => {
                self.unavailable_sessions.insert(session.id.clone());
            }
            Err(error) => {
                if store.session_denial(&session.id).is_ok_and(|denial| denial.is_some())
                    && let Some(listener) =
                        remote.listeners.lock().expect("mutex is not poisoned").remove(&session.id)
                {
                    listener.abort();
                }
                let error = sync_failure::volume(store, session.replica_volume(), error);
                self.retain_session_failure(index, error);
            }
        }
        Ok(())
    }

    fn retain_session_failure(&mut self, index: usize, error: sync_failure::Cause) {
        if let Some(volume) = sync_failure::denied_catalog(error.as_ref()) {
            if self.first_error.as_ref().is_none_or(|error| error.is::<initialization::Pending>()) {
                self.denied_catalogs.push((self.sessions[index].id.clone(), volume));
            }
        } else {
            self.retain_error(Err(error));
        }
    }

    fn completion_result(&mut self, store: &LocalStore, active: &[String]) -> Result<()> {
        if self.first_error.as_ref().is_some_and(|error| !error.is::<initialization::Pending>()) {
            return self.first_error.take().map_or(Ok(()), Err);
        }
        let mut denied = Vec::new();
        for (id, volume) in &self.denied_catalogs {
            if store.session_sync_requested(&store.catalog_session(id)?, active)? {
                denied.push((id.clone(), *volume));
            }
        }
        if !denied.is_empty() {
            return Err(sync_failure::session_catalog_denial(store, denied));
        }
        self.first_error.take().map_or(Ok(()), Err)
    }

    fn begin_files(&mut self, store: &LocalStore) -> Result<()> {
        // Inbox delivery can install credentials during this operation. A new direct
        // grant gets its own initialization before inspecting or fencing its backings.
        let mut admitted = std::mem::take(&mut self.volumes);
        admitted.sort_unstable();
        for volume in remote_volumes(store)? {
            if self.scope.admits(volume.id)
                && (volume.owner == store.account().id
                    || admitted.binary_search(&volume.id).is_ok()
                    || !store.has_direct_volume_grant(volume.id)?)
            {
                self.volumes.push(volume.id);
            }
        }
        self.total = self.volumes.len();
        self.next = 0;
        self.phase = Phase::Files;
        Ok(())
    }

    fn files(&mut self, remote: &mut Remote, store: &LocalStore, active: &[String]) -> Result<()> {
        let Some(volume) = self.volumes.get(self.next).copied() else {
            self.phase = Phase::Finish;
            return Ok(());
        };
        self.next += 1;
        remote.progress.set(
            Some(TransferProgress::Files { current: self.next, total: self.total }),
            &remote.completion,
        );
        self.retain_error(
            remote
                .sync_blob_selected(
                    store,
                    volume,
                    self.synchronized.iter().map(|index| &self.sessions[*index]),
                    active,
                )
                .map_err(|error| sync_failure::volume(store, volume, error)),
        );
        Ok(())
    }

    pub(super) fn retain_error(&mut self, result: Result<()>) {
        if let Err(error) = result {
            // A later unit can restore this subscription. Finish checks the
            // live registry for the scopes that still have a scheduled retry.
            if matches!(
                error.downcast_ref::<initialization::Pending>(),
                Some(initialization::Pending::Subscription(_))
            ) {
                return;
            }
            let scoped = sync_failure::denied_catalog_sessions(error.as_ref());
            if scoped.is_empty() {
                initialization::retain_error(&mut self.first_error, error);
            } else {
                self.denied_catalogs.extend_from_slice(scoped);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert successful isolated fixture operations.")]
mod tests {
    use super::*;

    #[test]
    fn an_offer_received_during_sync_joins_the_next_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let owner = LocalStore::open(dir.path().join("owner")).unwrap();
        let recipient = LocalStore::open(dir.path().join("recipient")).unwrap();
        let secret = [41; 16];
        recipient
            .save_recovery_state(&crate::store::RecoveryState {
                secret,
                acknowledged: true,
                revision: 1,
                synchronized_digest: None,
                pending: None,
            })
            .unwrap();
        let local = recipient.create_volume("Existing", true).unwrap().id;
        let start = || {
            Synchronization::new(
                &recipient,
                ClientScope::FullClient,
                crate::trace::Interval::new("replication.sync"),
            )
            .unwrap()
        };
        let mut running = start();
        let shared = owner.create_volume("Incoming", true).unwrap().id;
        let account = recipient.account().id;
        owner.grant_volume(&Access::owner(owner.account().id), shared, account, false).unwrap();
        let clock = owner.volume_invitation_policy(shared).unwrap().unwrap().clock;
        let key =
            crate::store::account_key::volume_invitation_public_key(account, &secret).unwrap();
        let envelope = owner.seal_volume_invitation(shared, account, clock, &key).unwrap();
        recipient
            .apply_volume_invitation(owner.account().id, shared, clock, true, &envelope, None)
            .unwrap();

        running.begin_files(&recipient).unwrap();
        assert_eq!(running.volumes, [local]);
        let mut next = start();
        assert!(next.volumes.contains(&shared));
        next.begin_files(&recipient).unwrap();
        assert!(next.volumes.contains(&shared));
    }

    #[test]
    fn account_only_provider_never_admits_volumes_or_session_phase() {
        // Account discovery must stay useful for an empty drive without using
        // FullClient's meaning of an unrestricted volume/session catalog.
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(LocalStore::open(directory.path()).unwrap());
        let first = store.create_volume("First", true).unwrap();
        store.create_volume("Unrelated", true).unwrap();
        let timing = || crate::trace::Interval::new("replication.sync");
        let mut empty =
            Synchronization::new(&store, ClientScope::Provider(vec![]), timing()).unwrap();
        assert!(empty.volumes.is_empty());
        let completion = crate::engine::completion::Completion::unix().unwrap();
        let mut remote = Remote::open(directory.path(), completion.wake.clone()).unwrap();
        empty.phase = Phase::Owned;
        assert!(!empty.advance(&mut remote, &store, &[]).unwrap());
        assert!(matches!(empty.phase, Phase::Files));
        assert!(empty.sessions.is_empty());
        assert!(empty.volumes.is_empty());
        let selected =
            Synchronization::new(&store, ClientScope::Provider(vec![first.id]), timing()).unwrap();
        assert_eq!(selected.volumes, [first.id]);

        let package = crate::package::Package::new(
            "test".into(),
            "Test".into(),
            b"\0asm\x01\0\0\0".to_vec(),
            BTreeMap::new(),
        )
        .unwrap();
        let package = crate::package::signature::testing::signed(&store, package).unwrap();
        let builds = directory.path().join(crate::paths::BUILDS);
        std::fs::create_dir_all(&builds).unwrap();
        std::fs::write(builds.join(package.id().unwrap()), package.to_bytes().unwrap()).unwrap();
        store.remember_imported_app(&package).unwrap();
        let local = store
            .open_app_volume(
                package.identity().unwrap(),
                crate::package::AutomaticVolumeRole::Local,
            )
            .unwrap();
        let mut selected =
            Synchronization::new(&store, ClientScope::Provider(vec![first.id, local.id]), timing())
                .unwrap();
        assert_eq!(selected.volumes, [first.id]);
        selected.begin_files(&store).unwrap();
        assert_eq!(selected.volumes, [first.id]);
    }

    #[test]
    fn the_first_sync_error_survives_later_units_and_terminal_completion() {
        // A later unit's success/error cannot replace the original terminal failure.
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(LocalStore::open(directory.path()).unwrap());
        let completion = crate::engine::completion::Completion::unix().unwrap();
        let mut remote = Remote::open(directory.path(), completion.wake.clone()).unwrap();
        let mut state = Synchronization::new(
            &store,
            ClientScope::FullClient,
            crate::trace::Interval::new("replication.sync"),
        )
        .unwrap();
        let first = store.create_volume("first\nwaiting for an authorized peer", true).unwrap();
        let cause = sync_failure::volume(&store, first.id, "access denied: volume permission");
        assert!(!waiting_peer(cause.as_ref()), "a name cannot select private-peer recovery");
        state.retain_error(Err(cause));
        state.retain_error(Ok(()));
        state.retain_error(Err("later volume failed".into()));
        state.phase = Phase::Finish;
        assert_eq!(
            state.advance(&mut remote, &store, &[]).unwrap_err().to_string(),
            format!(
                "Couldn’t sync volume \"first\\nwaiting for an authorized peer\" ({})\naccess denied: volume permission",
                first.id
            )
        );
    }
}

#[cfg(all(test, feature = "app-host"))]
mod registration_tests;
