//! An owner socket holds the cancellation token through preparation and execution.
//! The engine admits exactly one private instance after the whole capture succeeds.
use super::{FRAME_BYTES, Selection};
use crate::{
    engine::{
        Engine, Result, Services,
        cancellation::Canceled,
        completion::Wake,
        ipc::codec,
        process_owner::Owner,
        reply::Reply,
        session_instance::{ProcessIdentity, SessionInstance, State},
    },
    store::{Id, IncognitoCleanup, LocalStore, PersonalVolumeGrant, Session},
};
use std::{
    collections::BTreeMap,
    io::Write,
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
};

#[path = "prepare.rs"]
mod prepare;
use prepare::Preparation;

const MAX_RUNS: usize = 4;

#[cfg(target_os = "macos")]
fn set_copy_priority() {
    // The person is waiting for preparation, but foreground app input has priority.
    #[allow(unsafe_code, reason = "The QoS request applies only to the calling worker thread.")]
    let error =
        unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
    if error != 0 {
        crate::diagnostic!(
            "Incognito worker QoS unavailable: {}",
            std::io::Error::from_raw_os_error(error)
        );
    }
}

#[derive(Default)]
pub(in crate::engine) struct Registry {
    runs: BTreeMap<String, Run>,
    credits: Arc<AtomicUsize>,
}

struct Credit(Arc<AtomicUsize>);
impl Drop for Credit {
    fn drop(&mut self) {
        let prior = self.0.fetch_sub(1, Ordering::Release);
        assert!((1..=MAX_RUNS).contains(&prior), "release a reserved incognito run");
    }
}

/// Owned only by the preparation worker. Its credit drops after recursive cleanup,
/// including when preparation exits early and the validated directory is only partial.
struct Cleanup {
    released: mpsc::Receiver<IncognitoCleanup>,
    _credit: Credit,
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Ok(cleanup) = self.released.recv() {
            cleanup.reclaim();
        }
    }
}
struct Run {
    services: Services,
    instance: Id,
    owner: ProcessIdentity,
    prepare: Arc<Preparation>,
    edit: Option<PendingEdit>,
    authority: Option<(Id, u64)>,
    changes: crate::store::change_feed::CommittedChangeReceiver,
    claim_deadline: Option<std::time::Instant>,
}
impl Registry {
    pub(in crate::engine) fn services(&self, session: &str) -> Option<&Services> {
        self.runs.get(session).filter(|r| !r.prepare.cancel.raised()).map(|r| &r.services)
    }
    pub(in crate::engine) fn claim_deadline(&self) -> Option<std::time::Instant> {
        self.runs.values().filter_map(|run| run.claim_deadline).min()
    }
    fn credit(&self) -> Result<Credit> {
        self.credits
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_RUNS).then_some(n + 1))
            .map_err(|_| "Too many incognito runs")?;
        Ok(Credit(self.credits.clone()))
    }
}
struct Prepared {
    instance: Id,
    session: Session,
    services: Services,
    grants: Vec<PersonalVolumeGrant>,
}
pub(in crate::engine) struct Stream {
    prepare: Arc<Preparation>,
    owner: ProcessIdentity,
    ready: Option<mpsc::Receiver<Result<Prepared>>>,
    instance: Option<Id>,
    frame: Vec<u8>,
    written: usize,
    ended: bool,
}
impl Drop for Stream {
    fn drop(&mut self) {
        self.prepare.cancel.raise();
        self.prepare.wake.notify();
    }
}
impl Stream {
    pub(in crate::engine) fn start(
        engine: &Engine,
        peer: &UnixStream,
        selector: Selection,
        root: Option<Id>,
        user: Option<Id>,
        grants: Vec<PersonalVolumeGrant>,
    ) -> Result<Self> {
        selector.validate()?;
        validate_grants(&grants)?;
        let credit = engine.incognito.credit()?;
        let owner = Owner::capture(peer)?.identity;
        let prepare = Arc::new(Preparation::new(engine));
        let task = prepare.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("incognito-preparation".into()).spawn(move || {
            #[cfg(target_os = "macos")]
            set_copy_priority();
            let (cleanup, released) = mpsc::channel();
            let reclaim = Cleanup { released, _credit: credit };
            let result = task.start(selector, root, user, grants, cleanup);
            let notify = |result| {
                let _ = sender.send(result);
                drop(sender);
                task.wake.notify();
            };
            match result {
                Ok(prepared) => {
                    notify(Ok(prepared));
                    drop(reclaim);
                }
                Err(error) => {
                    drop(reclaim);
                    notify(Err(error));
                }
            }
        })?;
        Ok(Self {
            prepare,
            owner,
            ready: Some(receiver),
            instance: None,
            frame: Vec::new(),
            written: 0,
            ended: false,
        })
    }
    pub(in crate::engine) fn writing(&self) -> bool {
        self.written < self.frame.len()
    }
    pub(in crate::engine) fn refresh(&mut self, engine: &mut Engine) -> Result<bool> {
        if self.writing() || self.ended {
            return Ok(false);
        }
        let response = match self.next(engine) {
            Ok(Some(reply)) => reply,
            Ok(None) => return Ok(false),
            Err(error) => Reply::Error { error: error.to_string() },
        };
        self.ended = matches!(response, Reply::Error { .. } | Reply::IncognitoEnded);
        self.frame.clear();
        self.written = 0;
        let limit = FRAME_BYTES - codec::HEADER_LEN;
        let body = codec::encode(&response, limit).or_else(|_| {
            self.ended = true;
            codec::encode(&Reply::Error { error: super::super::ipc::OVERSIZED_REPLY.into() }, limit)
        })?;
        codec::write(&mut self.frame, &body)?;
        Ok(true)
    }
    fn next(&mut self, engine: &mut Engine) -> Result<Option<Reply>> {
        if let Some(message) = self.prepare.notice.lock().expect("private progress mutex").take() {
            return Ok(Some(Reply::IncognitoProgress { message }));
        }
        if let Some(receiver) = &self.ready {
            match receiver.try_recv() {
                Ok(result) => {
                    self.ready = None;
                    let result = result?;
                    let instance =
                        engine.adopt_incognito(result, self.prepare.clone(), self.owner.clone())?;
                    self.instance = Some(instance);
                    return Ok(Some(engine.incognito_instance(instance)?));
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err("Incognito preparation stopped".into());
                }
            }
        } else if self.prepare.claimed.swap(false, Ordering::AcqRel) {
            return Ok(Some(Reply::IncognitoClaimed));
        } else if self.instance.is_some_and(|id| !engine.session_instances.is_private(id)) {
            return Ok(Some(Reply::IncognitoEnded));
        }
        Ok(None)
    }
    pub(in crate::engine) fn write(
        &mut self,
        socket: &mut UnixStream,
        budget: &mut usize,
    ) -> Result<bool> {
        if !self.writing() || *budget == 0 {
            return Ok(!self.ended || self.writing());
        }
        let end = self.frame.len().min(self.written + *budget);
        match socket.write(&self.frame[self.written..end]) {
            Ok(0) => Ok(false),
            Ok(n) => {
                self.written += n;
                *budget -= n;
                Ok(!self.ended || self.writing())
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                Ok(true)
            }
            Err(e) => Err(e.into()),
        }
    }
}
impl Engine {
    fn adopt_incognito(
        &mut self,
        prepared: Prepared,
        prepare: Arc<Preparation>,
        owner: ProcessIdentity,
    ) -> Result<Id> {
        if prepare.cancel.raised() || !Arc::ptr_eq(&prepare.source, &self.services.store) {
            return Err("Incognito account changed during preparation".into());
        }
        let Prepared { instance, services, session, grants } = prepared;
        let changes =
            services.store.take_change_receiver().ok_or("Incognito change feed unavailable")?;
        let id = session.id.clone();
        if self.incognito.runs.contains_key(&id) {
            return Err("Incognito session identity collision".into());
        }
        let config = SessionInstance {
            id: instance,
            launch_request: Id::generate()?,
            account: services.store.account().id,
            session: id.clone(),
            build: session.resolved_build_id,
            root: session.root_volume,
            extra_volumes: grants,
            host_mounts: Box::default(),
            restore_host_mounts: false,
            owner_generation: 0,
            state: State::Reserved,
        };
        let instance = self
            .session_instances
            .reserve_private(self.session_instances.incarnation(), config)?
            .id;
        self.incognito.runs.insert(
            id,
            Run {
                services,
                instance,
                owner,
                prepare,
                edit: None,
                authority: None,
                changes,
                claim_deadline: Some(
                    std::time::Instant::now() + std::time::Duration::from_secs(60),
                ),
            },
        );
        self.state_changed();
        Ok(instance)
    }
    pub(in crate::engine) fn incognito_instance(&self, instance: Id) -> Result<Reply> {
        if !self.session_instances.is_private(instance) {
            return Ok(Reply::IncognitoEnded);
        }
        let descriptor = self.session_instances.descriptor(instance)?;
        let Some(services) = self.incognito.services(&descriptor.session) else {
            return Ok(Reply::IncognitoEnded);
        };
        Ok(Reply::IncognitoReady {
            session: Box::new(services.store.session(&descriptor.session)?),
            instance: Box::new(descriptor),
            incarnation: self.session_instances.incarnation(),
            path: services.path.clone(),
        })
    }
    pub(in crate::engine) fn maintain_incognito(&mut self) -> Result<()> {
        let mut retired = Vec::new();
        let mut edited = false;
        for (id, run) in &mut self.incognito.runs {
            if run.prepare.dirty.swap(false, Ordering::AcqRel) {
                drop(run.changes.drain());
            }
            let instance = self.session_instances.descriptor_ref(run.instance)?;
            let state = instance.state;
            if instance.owner_generation > 0 && run.claim_deadline.take().is_some() {
                // Remember even a short-lived claim until the CLI reads its owner stream.
                run.prepare.claimed.store(true, Ordering::Release);
            }
            if !Arc::ptr_eq(&run.prepare.source, &self.services.store)
                || run.claim_deadline.is_some_and(|d| std::time::Instant::now() >= d)
                || run.prepare.cancel.raised()
                || run.services.store.refresh_incognito_authority(&mut run.authority).is_err()
                || matches!(state, State::Exited | State::LaunchFailed)
            {
                retired.push(id.clone());
            } else if run.finish_edit(id, &mut self.session_instances) {
                edited = true;
            }
        }
        for id in retired {
            self.session_instances.retire_private(&id)?;
            if let Some(run) = self.incognito.runs.remove(&id) {
                run.prepare.cancel.raise();
            }
            self.state_changed();
        }
        if edited {
            self.state_changed();
        }
        Ok(())
    }
}

fn validate_grants(grants: &[PersonalVolumeGrant]) -> Result<()> {
    if grants.len() + 7 > playbit_api::abi::syscall::MAX_VOLUMES
        || grants
            .iter()
            .enumerate()
            .any(|(i, g)| grants[..i].iter().any(|prior| prior.volume == g.volume))
    {
        return Err("Too many or repeated incognito personal volumes".into());
    }
    Ok(())
}

/// The run owns an accepted edit through grant publication, even if the caller leaves.
struct PendingEdit {
    ready: mpsc::Receiver<Result<(Reply, Option<Vec<PersonalVolumeGrant>>)>>,
    receipt: mpsc::SyncSender<Reply>,
}
#[derive(Debug)]
enum Edit {
    Build(PathBuf),
    Mount(Vec<PersonalVolumeGrant>, bool),
}
impl Engine {
    pub(in crate::engine) fn start_incognito_edit(
        &mut self,
        request: crate::engine::Request,
        peer: &UnixStream,
    ) -> Result<mpsc::Receiver<Reply>> {
        use crate::engine::Request;
        let (session, edit) = match request {
            Request::UpdateIncognito { instance, bundle } => {
                Selection::Bundle(bundle.clone()).validate()?;
                let session = self.session_instances.descriptor(instance)?.session;
                let run = self.incognito.runs.get(&session).ok_or("Incognito run ended")?;
                if Owner::capture(peer)?.identity != run.owner {
                    return Err("Only the owning CLI can replace this build".into());
                }
                (session, Edit::Build(bundle))
            }
            Request::SelectPersonalVolumes { session, grants } => {
                (session, Edit::Mount(grants, false))
            }
            Request::AddPersonalVolumes { session, grants } => (session, Edit::Mount(grants, true)),
            _ => return Err("Expected private run edit".into()),
        };
        let run = self
            .incognito
            .runs
            .get_mut(&session)
            .filter(|r| !r.prepare.cancel.raised())
            .ok_or("Incognito run ended")?;
        if run.edit.is_some() {
            return Err("An incognito run change is already in progress".into());
        }
        let store = run.services.store.clone();
        let current = store.session(&session)?;
        let prep = run.prepare.clone();
        let wake = prep.wake.clone();
        let (sender, ready) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("incognito-edit".into()).spawn(move || {
            #[cfg(target_os = "macos")]
            set_copy_priority();
            let result = match edit {
                Edit::Build(bundle) => {
                    prep.replace(&store, &current, bundle).map(|reply| (reply, None))
                }
                Edit::Mount(grants, add) => prepare_grants(&prep, &store, &current, grants, add)
                    .map(|grants| {
                        (
                            Reply::PersonalVolumesSelected { personal_volumes_selected: true },
                            Some(grants),
                        )
                    }),
            };
            let _ = sender.send(result);
            drop(sender);
            wake.notify();
        })?;
        let (receipt, receiver) = mpsc::sync_channel(1);
        run.edit = Some(PendingEdit { ready, receipt });
        Ok(receiver)
    }
}
impl Run {
    fn finish_edit(
        &mut self,
        session: &str,
        instances: &mut crate::engine::session_instance::registry::Registry,
    ) -> bool {
        let Some(edit) = &self.edit else {
            return false;
        };
        let result = match edit.ready.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Err("Incognito worker stopped".into()),
        };
        let result = result.and_then(|(reply, grants)| {
            if let Some(grants) = grants {
                // Tighten access and fence old handles in the store before advertising the new ceiling.
                self.services.store.select_personal_volumes(session, grants.clone())?;
                instances.set_private_grants(session, grants)?;
            }
            Ok(reply)
        });
        let changed = result.is_ok();
        let reply = result.unwrap_or_else(|error| Reply::Error { error: error.to_string() });
        let _ = edit.receipt.send(reply);
        self.edit = None;
        changed
    }
}

fn prepare_grants(
    prep: &Preparation,
    store: &LocalStore,
    session: &Session,
    grants: Vec<PersonalVolumeGrant>,
    add: bool,
) -> Result<Vec<PersonalVolumeGrant>> {
    validate_grants(&grants)?;
    let mut merged =
        if add { store.personal_volume_grants(&session.id)?.unwrap_or_default() } else { vec![] };
    for grant in grants {
        if let Some(previous) = merged.iter_mut().find(|g| g.volume == grant.volume) {
            previous.write |= grant.write;
        } else {
            merged.push(grant);
        }
    }
    validate_grants(&merged)?;
    let volumes: Vec<_> = merged.iter().map(|grant| grant.volume).collect();
    let crate::store::GuestScopes::Bound(slots) = store.guest_scopes(session)? else {
        return Err("Missing incognito automatic scopes".into());
    };
    LocalStore::validate_incognito_grant_slots(&slots, &volumes)?;
    prep.mount(store, &volumes)?;
    Ok(merged)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Exercise successful isolated profile and worker teardown.")]
mod tests {
    use super::*;

    #[test]
    fn final_store_release_hands_directory_and_credit_to_the_preparation_worker() {
        let profile = tempfile::tempdir().unwrap();
        let source = Arc::new(LocalStore::open(profile.path()).unwrap());
        let directory = crate::paths::private_directory(profile.path(), "staging/incognito")
            .unwrap()
            .join(Id::generate().unwrap().to_string());
        std::fs::create_dir(&directory).unwrap();
        let registry = Registry::default();
        let credit = registry.credit().unwrap();
        let (cleanup, released) = mpsc::channel();
        let store = Arc::new(source.open_incognito_with_wake(&directory, cleanup, || {}).unwrap());
        let volume = store.create_volume("Cleanup", false).unwrap().id;
        let replicas = directory.join(crate::paths::VOLUMES).join(volume.to_string());
        let files = [
            directory.join(crate::paths::PROFILE_DB),
            replicas.join(crate::store::DatabaseId::Index.file_name()),
            replicas.join(crate::store::DatabaseId::Revocations.file_name()),
            directory.join(crate::paths::LOCAL_LOCK),
        ]
        .map(|path| std::fs::File::options().read(true).write(true).open(path).unwrap());
        let file_binding = Arc::clone(&store);
        drop(store);
        assert!(matches!(released.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(file_binding);
        // The last binding has gone, but the worker has not started reclaiming yet.
        assert!(directory.exists());
        for file in &files {
            assert!(matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        }
        assert_eq!(registry.credits.load(Ordering::Acquire), 1);
        std::thread::spawn(move || drop(Cleanup { released, _credit: credit })).join().unwrap();
        assert!(!directory.exists());
        for file in files {
            file.try_lock().unwrap();
        }
        assert_eq!(registry.credits.load(Ordering::Acquire), 0);
    }
}
