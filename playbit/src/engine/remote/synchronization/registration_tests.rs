//! First World or Shared use may register a session after the synchronization registration cut.
#![allow(clippy::unwrap_used, reason = "Tests assert isolated fixture operations.")]
use super::*;
use crate::network::ap::{Frame, frame_type, operation::SERVICE_DESTINATION, service, testing};
use crate::package::{AutomaticVolumeRole as Role, Package, VolumeInitializers};
use crate::store::{InitialDatabase, InitialDatabaseKind, RootInitialization, SessionCreation};

fn lazy_session(store: &LocalStore, profile: &Path, role: Role) -> Session {
    let declaration = RootInitialization {
        permissions: Default::default(),
        databases: vec![InitialDatabase {
            id: crate::store::EntryId::from_bytes([8; 15]).unwrap(),
            name: "data".into(),
            kind: InitialDatabaseKind::KvDb {},
        }],
        blobs: vec![],
    };
    let package = crate::package::signature::testing::signed(
        store,
        Package::create(
            "late-root".into(),
            "Late Root".into(),
            b"\0asm\x01\0\0\0".to_vec(),
            BTreeMap::new(),
            &VolumeInitializers::single(role, declaration).unwrap(),
        )
        .unwrap(),
    )
    .unwrap();
    let build = package.id().unwrap();
    let builds = profile.join(crate::paths::BUILDS);
    std::fs::create_dir_all(&builds).unwrap();
    let path = builds.join(&build);
    std::fs::write(&path, package.to_bytes().unwrap()).unwrap();
    store.remember_imported_app(&package).unwrap();
    store.queue_build_upload(&build, path).unwrap();
    let app = package.identity().unwrap().clone();
    store
        .create_session_binding(SessionCreation {
            root_volume: app.volume_id(Role::Root, None, None, None).unwrap(),
            app,
            selector: crate::store::BuildSelector::Exact { build_id: build.clone() },
            resolved_build_id: build,
            user_volume: None,
            sync_shared: role == Role::Session,
        })
        .unwrap()
}

fn connected_remote(
    directory: &Path,
    store: &LocalStore,
    config: crate::network::ap::ClientConfig,
) -> (Remote, crate::engine::completion::Completion) {
    let completion = crate::engine::completion::Completion::unix().unwrap();
    let mut remote = Remote::open(directory, completion.wake.clone()).unwrap();
    let mut identity =
        ClientIdentity::from_seed("late-root@test.invalid", "Test", store.account_seed().unwrap())
            .unwrap();
    identity.auth_token = store.account().id.as_bytes().iter().copied().chain([0; 56]).collect();
    identity.instance_id = Id::from_bytes([1; 16]).to_string().into_bytes();
    identity.ca_certificate = vec![1];
    identity.instance_certificate = vec![1];
    remote.identity = identity;
    remote.set_test_transport(config);
    remote.connect(store).unwrap();
    (remote, completion)
}

#[test]
fn removed_world_session_is_rechecked_between_synchronization_units() {
    let directory = tempfile::tempdir().unwrap();
    let recipient_path = directory.path().join("recipient");
    let mut engine = crate::engine::Engine::open(&recipient_path).unwrap();
    let store = engine.services.store.clone();
    let channel = crate::release_channel::ReleaseChannel::Public;
    let import = |name| {
        let path = directory.path().join(name);
        let publisher = LocalStore::open(&path).unwrap();
        let session = lazy_session(&publisher, &path, Role::Root);
        publisher.open_automatic_volume(&session.id, Role::Root).unwrap();
        let link = publisher.invitation(&session.id, channel).unwrap();
        store
            .import_invitation_link(
                &link,
                &publisher.session_envelope(&session.id).unwrap(),
                channel,
            )
            .unwrap();
        store.complete_invitation(&session.id).unwrap();
        (session, link)
    };
    let (session, link) = import("first-publisher");
    let (other, _) = import("second-publisher");
    let owned = store.create_volume("Independent", true).unwrap();
    let mut state = Synchronization::new(
        &store,
        ClientScope::FullClient,
        crate::trace::Interval::new("replication.sync"),
    )
    .unwrap();
    assert!(state.volumes.contains(&owned.id));
    assert!(!state.volumes.contains(&session.root_volume));
    assert!(!state.volumes.contains(&other.root_volume));
    state.sessions = vec![session.clone(), other.clone()];
    state.total = state.sessions.len();
    state.phase = Phase::Sessions;

    let mut deny = |index, session: &Session| {
        let denied = sync_failure::database(
            &store,
            &Access::session(store.account().id, &session.id),
            session.root_volume,
            crate::store::DatabaseId::Index,
            crate::store::Error::System("access denied: volume permission".into()),
        );
        let expected = denied.to_string();
        state.retain_session_failure(index, denied);
        expected
    };
    let expected = deny(0, &session);
    let other_expected = deny(1, &other);
    let current = state.completion_result(&store, &[]).unwrap_err();
    assert_eq!(current.to_string(), expected);
    let (sender, remote) = crate::engine::background::tests::transfer(&mut engine);
    let ticket = crate::engine::background::tests::diagnostic_ticket(&mut engine);
    sender.send((remote, Err(current), BTreeMap::new())).unwrap();
    crate::engine::background::tests::notify(&engine);
    engine.complete_background().unwrap();
    let failed = engine.status_snapshot().unwrap().transfer;
    assert_eq!(failed.kind, crate::engine::reply::TransferKind::Failed);
    assert_eq!(failed.session.as_deref(), Some(session.id.as_str()));
    assert_eq!(failed.message.as_deref(), Some(expected.as_str()));

    store.remove_app(&session.app, true, false).unwrap();
    let current = engine.status_snapshot().unwrap().transfer;
    assert_eq!(current.kind, crate::engine::reply::TransferKind::Failed);
    assert_eq!(current.session.as_deref(), Some(other.id.as_str()));
    assert_eq!(current.message.as_deref(), Some(other_expected.as_str()));
    store.remove_app(&other.app, true, false).unwrap();
    assert_eq!(
        engine.status_snapshot().unwrap().transfer.kind,
        crate::engine::reply::TransferKind::Idle
    );
    assert_eq!(engine.take_network_request(ticket).unwrap_err().to_string(), expected);
    // The snapshot predates removal. Attempting to admit it now would hit
    // this fixture's disconnected transport and retain a genuine error.
    state.advance(engine.remote.as_mut().unwrap(), &store, &[]).unwrap();
    assert!(state.synchronized.is_empty());
    assert!(state.completion_result(&store, &[]).is_ok());
    assert_eq!(
        state.completion_result(&store, std::slice::from_ref(&session.id)).unwrap_err().to_string(),
        expected
    );

    store.preview_invitation(&link, channel).unwrap();
    assert_eq!(state.completion_result(&store, &[]).unwrap_err().to_string(), expected);
    store.pause_invitation(&session.id, true).unwrap();
    state.retain_error(Err("independent volume write rejected".into()));
    assert_eq!(
        state.completion_result(&store, &[]).unwrap_err().to_string(),
        "independent volume write rejected"
    );
}

#[test]
fn removed_world_retry_keeps_only_current_session_routes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publisher");
    let publisher = LocalStore::open(&path).unwrap();
    let session = lazy_session(&publisher, &path, Role::Session);
    let channel = crate::release_channel::ReleaseChannel::Public;
    let link = publisher.invitation(&session.id, channel).unwrap();
    let engine = crate::engine::Engine::open(directory.path().join("recipient")).unwrap();
    let store = engine.services.store;
    let mut remote = engine.remote.unwrap();
    store
        .import_invitation_link(&link, &publisher.session_envelope(&session.id).unwrap(), channel)
        .unwrap();
    store.complete_invitation(&session.id).unwrap();
    let shared = session.shared_volume.unwrap();
    let source = initialization::Source::WorldControls(shared);
    let captured = Some((
        crate::identifier::decode(&session.id).unwrap(),
        crate::identifier::decode(&session.resolved_build_id).unwrap(),
    ));
    remote.identity = super::super::tests::preissued_identity(&store);
    remote.ensure_live(&store).unwrap();
    let publication = remote.live.as_ref().unwrap().publisher();
    remote.runtime.block_on(publication.account_volume_ready(shared)).unwrap();
    assert_eq!(
        publication.state(shared),
        Some((0, crate::engine::publisher::PublishState::NeedsBootstrap))
    );
    assert!(remote.schedule_world_initialization(shared));
    store.remove_app(&session.app, true, false).unwrap();
    remote.initialize_volumes(&store, &[]).unwrap();
    assert!(!remote.initializations.tracked(source));
    assert!(publication.state(shared).is_none());
    assert!(!publication.needs_initialization());
    assert!(Remote::initialization_session(&store, shared, captured, &[], None).unwrap().is_none());
    assert!(
        Remote::initialization_session(&store, Id::generate().unwrap(), None, &[], None).is_err()
    );

    // A still-open owner and a newly supplied invitation both keep the route.
    // Admission here reaches the fixture's disconnected transport.
    let mut denied = Vec::new();
    for active in [vec![session.id.clone()], vec![]] {
        if active.is_empty() {
            store.preview_invitation(&link, channel).unwrap();
        }
        assert_eq!(
            Remote::initialization_session(&store, shared, captured, &active, None)
                .unwrap()
                .unwrap()
                .id,
            session.id
        );
        assert!(remote.schedule_world_initialization(shared));
        assert!(remote.retry_world_controls(&store, &active, &mut denied).is_err());
    }
    assert!(denied.is_empty());
}

#[test]
fn full_sync_reports_only_subscriptions_still_waiting_after_transport_recovery() {
    use crate::engine::{
        live::{RecoveryKind, ScopeKey, tests::observed_entry},
        publisher::PublishState,
        replication::ReplicaState,
    };
    let directory = tempfile::tempdir().unwrap();
    let engine = crate::engine::Engine::open(directory.path()).unwrap();
    let store = engine.services.store;
    let mut remote = engine.remote.unwrap();
    remote.identity = super::super::tests::preissued_identity(&store);
    remote.ensure_live(&store).unwrap();
    let catalog = ScopeKey { volume: Id::from_bytes([1; 16]), entry: None, session: None };
    let selected =
        ScopeKey { entry: Some(crate::store::EntryId::from_bytes([3; 15]).unwrap()), ..catalog };
    let live = remote.live.as_mut().unwrap();
    for key in [catalog, selected] {
        observed_entry(
            live,
            key,
            1,
            [1; 16],
            PublishState::Disconnected,
            ReplicaState::Disconnected,
        );
    }
    let kind = RecoveryKind::Transport;
    let scopes = live.take_recoveries(kind);
    assert_eq!(scopes.len(), 2);
    let mut sync = Synchronization::new(
        &store,
        ClientScope::FullClient,
        crate::trace::Interval::new("replication.sync"),
    )
    .unwrap();
    for scope in scopes {
        sync.retain_error(remote.recover_scope_with(&store, &scope, kind, |_, _, _, _| {
            Err(initialization::AP_CAPACITY.into())
        }));
    }
    let live = remote.live.as_mut().unwrap();
    live.reset_recovery_attempts();
    observed_entry(live, catalog, 2, [2; 16], PublishState::Ready, ReplicaState::Live);
    sync.phase = Phase::Finish;
    let waiting = sync.advance(&mut remote, &store, &[]).unwrap_err();
    assert!(remote.recovery_retrying(waiting.as_ref()));
    assert!(waiting.to_string().contains(&selected.entry.unwrap().to_string()));
    let live = remote.live.as_mut().unwrap();
    observed_entry(live, selected, 2, [2; 16], PublishState::Ready, ReplicaState::Live);
    assert!(sync.advance(&mut remote, &store, &[]).unwrap());
}

#[test]
fn removed_catalog_reconnect_retires_only_the_unrequested_stream() {
    use crate::engine::{
        live::{RecoveryKind, ScopeKey, tests::observed_entry},
        publisher::PublishState,
        replication::ReplicaState,
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publisher");
    let publisher = LocalStore::open(&path).unwrap();
    let session = lazy_session(&publisher, &path, Role::Root);
    publisher.open_automatic_volume(&session.id, Role::Root).unwrap();
    let channel = crate::release_channel::ReleaseChannel::Public;
    let engine = crate::engine::Engine::open(directory.path().join("recipient")).unwrap();
    let store = engine.services.store;
    let mut remote = engine.remote.unwrap();
    store
        .import_invitation_link(
            &publisher.invitation(&session.id, channel).unwrap(),
            &publisher.session_envelope(&session.id).unwrap(),
            channel,
        )
        .unwrap();
    store.complete_invitation(&session.id).unwrap();
    remote.identity = super::super::tests::preissued_identity(&store);
    remote.ensure_live(&store).unwrap();
    let scope = ScopeKey {
        volume: session.root_volume,
        session: Some((
            crate::identifier::decode(&session.id).unwrap(),
            crate::identifier::decode(&session.resolved_build_id).unwrap(),
        )),
        entry: None,
    };
    let entry =
        ScopeKey { entry: Some(crate::store::EntryId::from_bytes([19; 15]).unwrap()), ..scope };
    let live = remote.live.as_mut().unwrap();
    for key in [scope, entry] {
        observed_entry(
            live,
            key,
            1,
            [7; 16],
            PublishState::Disconnected,
            ReplicaState::Disconnected,
        );
    }
    let kind = RecoveryKind::Transport;
    assert_eq!(live.take_recoveries(kind).len(), 2);
    let reason = sync_failure::database(
        &store,
        &Access::session(store.account().id, &session.id),
        scope.volume,
        crate::store::DatabaseId::Index,
        crate::store::Error::AccessDenied("volume permission"),
    );
    let expected = reason.to_string();
    let mut denied = Vec::new();
    Remote::retain_catalog_recovery(Err(reason), session.id.clone(), scope.volume, &mut denied)
        .unwrap();
    let mut sync = Synchronization::new(
        &store,
        ClientScope::FullClient,
        crate::trace::Interval::new("replication.sync"),
    )
    .unwrap();
    // The pre-account restore can fail before full sync snapshots its sessions.
    sync.retain_error(Err(sync_failure::session_catalog_denial(&store, denied)));
    let sibling = lazy_session(&publisher, &path, Role::Session);
    assert_eq!(sibling.root_volume, scope.volume);
    store
        .import_invitation_link(
            &publisher.invitation(&sibling.id, channel).unwrap(),
            &publisher.session_envelope(&sibling.id).unwrap(),
            channel,
        )
        .unwrap();
    store.complete_invitation(&sibling.id).unwrap();
    store.remove_app(&session.app, true, false).unwrap();
    assert!(sync.completion_result(&store, &[]).is_ok());
    let active = std::slice::from_ref(&session.id);
    assert_eq!(sync.completion_result(&store, active).unwrap_err().to_string(), expected);
    let mut denied = Vec::new();
    assert!(
        remote
            .recover_scope(&store, &scope, kind, active, false, &mut denied)
            .unwrap_err()
            .to_string()
            .contains("AP disconnected during replica recovery")
    );
    // Full sync retires the obsolete route now and admits the active sibling
    // in its session pass. The disconnected transport distinguishes both steps.
    let active = [sibling.id.clone()];
    let shared = sibling.replica_volume();
    remote.recover_scope(&store, &scope, kind, &active, true, &mut denied).unwrap();
    assert!(sync.completion_result(&store, &active).is_ok());
    sync.sessions = vec![sibling];
    sync.phase = Phase::Sessions;
    sync.total = 1;
    sync.advance(&mut remote, &store, &active).unwrap();
    let error = sync.completion_result(&store, &active).unwrap_err();
    assert_eq!(sync_failure::volume_id(error.as_ref()), Some(shared));
    assert!(
        !remote.runtime.block_on(remote.live.as_mut().unwrap().retire_catalog(&scope)).unwrap()
    );
    let live = remote.live.as_ref().unwrap();
    assert!(!live.recovery_is_current(&scope, kind));
    assert!(live.recovery_is_current(&entry, kind));
    assert!(denied.is_empty());
}

#[test]
fn replacement_world_reports_exhausted_room_and_preserves_its_sibling() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publisher");
    let publisher = LocalStore::open(&path).unwrap();
    let session = lazy_session(&publisher, &path, Role::Session);
    let channel = crate::release_channel::ReleaseChannel::Public;
    let profile = directory.path().join("recipient");
    let store = LocalStore::open(&profile).unwrap();
    let sibling = lazy_session(&publisher, &path, Role::Session);
    assert_eq!(session.root_volume, sibling.root_volume);
    for room in [&session, &sibling] {
        store
            .import_invitation_link(
                &publisher.invitation(&room.id, channel).unwrap(),
                &publisher.session_envelope(&room.id).unwrap(),
                channel,
            )
            .unwrap();
        store.complete_invitation(&room.id).unwrap();
    }
    // Reconnect is replacing a previously captured World. Both rooms share
    // the descriptor; their cached admissions remain independent.
    let world = publisher.open_automatic_volume(&session.id, Role::Root).unwrap();
    store.prepare_world_replica(&session, &world).unwrap();
    store.set_world_denied(&session, true).unwrap();
    store.remove_app(&session.app, true, false).unwrap();
    let mut retries = initialization::Initializations::default();
    let mut requalify = WorldRequalification { retries: &mut retries, failure: None };
    let shared = initialization::Source::WorldControls(session.replica_volume());
    let active = std::slice::from_ref(&session.id);
    let select = |active: &[String], requalify: &mut WorldRequalification<'_>| {
        Remote::initialization_session(&store, session.root_volume, None, active, Some(requalify))
    };
    assert!(select(active, &mut requalify).unwrap().is_none());
    assert!(requalify.retries.scheduled(shared));
    // Spend the finite retry budget without advancing wall-clock time.
    for _ in 0..32 {
        if !requalify.retries.scheduled(shared) {
            break;
        }
        requalify.retries.start(shared);
        requalify.retries.schedule_retry(shared, Instant::now()).unwrap();
    }
    assert!(!requalify.retries.scheduled(shared));
    let exhausted = select(active, &mut requalify).unwrap_err();
    assert_eq!(sync_failure::volume_id(exhausted.as_ref()), Some(session.root_volume));
    assert!(exhausted.to_string().contains(&session.id));
    assert!(exhausted.to_string().contains("Choose Sync"));
    assert!(!requalify.retries.scheduled(shared));
    // Another requested room can restore the catalog. Its admission grants
    // nothing to the exhausted room, whose failure survives independently.
    let both = [session.id.clone(), sibling.id.clone()];
    assert_eq!(select(&both, &mut requalify).unwrap().unwrap().id, sibling.id);
    assert_eq!(requalify.failure.take().unwrap().to_string(), exhausted.to_string());
    assert_eq!(
        select(std::slice::from_ref(&sibling.id), &mut requalify).unwrap().unwrap().id,
        sibling.id
    );
    assert!(requalify.failure.is_none());
}

#[test]
fn replacement_world_rechecks_a_cached_denial_and_retries_admission_capacity() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publisher");
    let publisher = LocalStore::open(&path).unwrap();
    let session = lazy_session(&publisher, &path, Role::Session);
    let channel = crate::release_channel::ReleaseChannel::Public;
    let profile = directory.path().join("recipient");
    let store = Arc::new(LocalStore::open(&profile).unwrap());
    store
        .import_invitation_link(
            &publisher.invitation(&session.id, channel).unwrap(),
            &publisher.session_envelope(&session.id).unwrap(),
            channel,
        )
        .unwrap();
    store.complete_invitation(&session.id).unwrap();
    store.set_world_denied(&session, true).unwrap();
    store.remove_app(&session.app, true, false).unwrap();
    let expected = session.clone();
    let (runtime, endpoint, config) = testing::loopback_ap();
    let server = std::thread::spawn(move || {
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(12), async {
                let connection = endpoint.accept().await.unwrap().await.unwrap();
                let (mut auth, _auth_read) = connection.accept_bi().await.unwrap();
                auth.write_all(&testing::authentication_wire(
                    Frame::new(frame_type::HELLO, 0, [], [], []).unwrap(),
                ))
                .await
                .unwrap();
                let mut attempts = 0;
                let mut checked_world = false;
                while let Some((mut send, _read, frame)) =
                    testing::next_request_with_receipt(&connection).await
                {
                    let request = service::admit_request(
                        service::PROTOCOL,
                        &frame.body,
                        service::OPTIONAL_FEATURES,
                    )
                    .unwrap();
                    let mut error = None;
                    let data = match &request {
                        ServiceRequest::OpenSession { session_id, build_id, .. } => {
                            assert_eq!(
                                (session_id, build_id),
                                (&expected.id, &expected.resolved_build_id)
                            );
                            attempts += 1;
                            if attempts == 1 {
                                error = Some(initialization::AP_CAPACITY.to_owned());
                                None
                            } else {
                                Some(serde_json::json!({"session": expected}))
                            }
                        }
                        ServiceRequest::Describe { .. } => {
                            let mut description = service::ServiceDescription::baseline();
                            description.features =
                                service::OPTIONAL_FEATURES.iter().map(|v| (*v).into()).collect();
                            Some(serde_json::to_value(description).unwrap())
                        }
                        ServiceRequest::WorldReplica {
                            session_id,
                            volume_id,
                            request: crate::network::ap::operation::WorldReplicaRequest::Open,
                            ..
                        } => {
                            assert_eq!(attempts, 2);
                            assert_eq!(session_id, &expected.id);
                            assert_eq!(volume_id, &expected.root_volume.to_string());
                            checked_world = true;
                            Some(serde_json::json!({"volume": null}))
                        }
                        _ => panic!("World admission issued an unrelated request"),
                    };
                    let response = ServiceResponse {
                        timing: Default::default(),
                        ok: error.is_none(),
                        operation_id: request.operation_id().into(),
                        code: error.as_ref().map(|_| "operation_failed".into()),
                        error,
                        denial: None,
                        data,
                    };
                    send.write_all(
                        &Frame::new(
                            frame_type::DIRECT,
                            service::PROTOCOL,
                            SERVICE_DESTINATION,
                            SERVICE_DESTINATION,
                            serde_json::to_vec(&response).unwrap(),
                        )
                        .unwrap()
                        .encode()
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                    send.finish().unwrap();
                }
                assert!(checked_world);
            })
            .await
            .unwrap();
        })
    });
    let (mut remote, _completion) = connected_remote(&profile, &store, config);
    let shared = initialization::Source::WorldControls(session.replica_volume());
    let active = std::slice::from_ref(&session.id);
    let mut requalify =
        WorldRequalification { retries: &mut remote.initializations, failure: None };
    let select = |active: &[String], requalify: &mut WorldRequalification<'_>| {
        Remote::initialization_session(&store, session.root_volume, None, active, Some(requalify))
    };
    assert!(select(&[], &mut requalify).unwrap().is_none());
    assert!(!requalify.retries.tracked(shared));
    assert!(select(active, &mut requalify).unwrap().is_none());
    assert!(requalify.retries.scheduled(shared));
    assert!(store.world_denied(&session).unwrap());

    // A newly chosen route can hit capacity before its first World control
    // capture has created a retry slot. The admission itself must arm it.
    remote.initializations.forget(shared);
    let error = remote.sync_optional_world(&store, &session, true).unwrap_err();
    assert!(error.is::<initialization::Pending>(), "{error}");
    assert!(remote.initializations.scheduled(shared));
    std::thread::sleep(remote.initializations.wake_after(Instant::now()).unwrap());
    assert!(remote.retry_world_controls(&store, active, &mut Vec::new()).unwrap());
    assert!(store.world_denied(&session).unwrap());
    assert!(!remote.initializations.tracked(shared));
    remote.disconnect();
    server.join().unwrap();
}

#[test]
fn uncertain_world_registration_requires_its_original_envelope_and_registration() {
    let directory = tempfile::tempdir().unwrap();
    let store = LocalStore::open(directory.path()).unwrap();
    let session = lazy_session(&store, directory.path(), Role::Root);
    store.open_automatic_volume(&session.id, Role::Root).unwrap();
    let original = store
        .pending_operations()
        .unwrap()
        .into_iter()
        .find_map(|pending| match pending.operation {
            PendingKind::RegisterSession { envelope, .. } => Some(envelope),
            _ => None,
        })
        .unwrap();
    let response = |registered: &Session, envelope: &[u8]| {
        serde_json::json!({
            "session": registered,
            "envelope": crate::store::envelope_text(envelope),
        })
    };
    let matches =
        |data| Remote::matches_original_registration(&store, &session, &original, &data).unwrap();
    assert!(matches(response(&session, &original)));
    assert!(!matches(response(&session, &store.session_envelope(&session.id).unwrap())));
    let mut changed = session.clone();
    changed.resolved_build_id = crate::identifier::encode(&[42; 32]);
    assert!(!matches(response(&changed, &original)));
}

#[test]
fn first_use_after_registration_phase_precedes_remote_session_admission() {
    // Finish the real registration phase, then use World or Shared. Exercise each
    // later consumer against an AP that requires registration, rejects it on demand,
    // and preserves a genuine missing-record error after successful registration.
    for (consumer, role) in [
        ("listeners", Role::Root),
        ("session", Role::Root),
        ("resolution", Role::Root),
        ("files", Role::Root),
        ("owner", Role::Root),
        ("late-session", Role::Root),
        ("canceled-registration", Role::Root),
        ("world-conflict", Role::Root),
        ("unsupported-shared", Role::Session),
        ("invalid-shared", Role::Session),
        ("listeners", Role::Session),
        ("session", Role::Session),
        ("resolution", Role::Session),
    ] {
        for reject_registration in [false, true] {
            if reject_registration
                && matches!(
                    consumer,
                    "owner"
                        | "files"
                        | "late-session"
                        | "canceled-registration"
                        | "world-conflict"
                        | "unsupported-shared"
                        | "invalid-shared"
                )
            {
                continue;
            }
            let directory = tempfile::tempdir().unwrap();
            let store = Arc::new(LocalStore::open(directory.path()).unwrap());
            let session =
                (consumer != "late-session").then(|| lazy_session(&store, directory.path(), role));
            let expected = Arc::new(Mutex::new(session.clone()));
            let server_expected = expected.clone();
            let (hold, held) = std::sync::mpsc::sync_channel(1);
            let (release, released) = tokio::sync::oneshot::channel();
            let (runtime, endpoint, config) = testing::loopback_ap();
            let server = std::thread::spawn(move || {
                runtime.block_on(async move {
                    tokio::time::timeout(Duration::from_secs(10), async move {
                        let connection = endpoint.accept().await.unwrap().await.unwrap();
                        let (mut auth, auth_read) = connection.accept_bi().await.unwrap();
                        auth.write_all(&testing::authentication_wire(
                            Frame::new(frame_type::HELLO, 0, [], [], []).unwrap(),
                        ))
                        .await
                        .unwrap();
                        let mut streams = vec![(auth, auth_read)];
                        let mut registered = false;
                        let mut released = Some(released);
                        let mut requests = Vec::new();
                        // The previous service understands the Shared binding, but cannot
                        // interpret the Session participants subject in its index.
                        let features = if consumer == "unsupported-shared" {
                            &["shared-session.v1"][..]
                        } else {
                            service::OPTIONAL_FEATURES
                        };
                        while let Some((mut send, mut read, frame)) =
                            testing::next_request_with_receipt(&connection).await
                        {
                            let request =
                                service::admit_request(service::PROTOCOL, &frame.body, features)
                                    .unwrap();
                            let mut error = None;
                            let mut code = "operation_failed";
                            let mut data = None;
                            let name = match &request {
                                ServiceRequest::Describe { .. } => {
                                    assert_eq!(role, Role::Session, "World remains baseline");
                                    let mut description = service::ServiceDescription::baseline();
                                    description.features =
                                        features.iter().map(|feature| (*feature).into()).collect();
                                    data = Some(serde_json::to_value(description).unwrap());
                                    "describe"
                                }
                                ServiceRequest::UploadBuild { content_length, .. } => {
                                    assert!(*content_length < 65536);
                                    assert_eq!(
                                        read.read_to_end(65536).await.unwrap().len() as u64,
                                        *content_length
                                    );
                                    "upload"
                                }
                                ServiceRequest::RegisterVolume { volume_id, .. }
                                    if matches!(
                                        consumer,
                                        "unsupported-shared" | "world-conflict"
                                    ) && volume_id
                                        != &server_expected
                                            .lock()
                                            .unwrap()
                                            .as_ref()
                                            .unwrap()
                                            .replica_volume()
                                            .to_string() =>
                                {
                                    "baseline-volume"
                                }
                                ServiceRequest::RegisterSession {
                                    shared_volume_id: None, ..
                                } if consumer == "unsupported-shared" => "baseline-session",
                                ServiceRequest::RegisterSession { root_volume_id, .. }
                                    if consumer == "world-conflict"
                                        && root_volume_id
                                            != &server_expected
                                                .lock()
                                                .unwrap()
                                                .as_ref()
                                                .unwrap()
                                                .root_volume
                                                .to_string() =>
                                {
                                    "baseline-session"
                                }
                                ServiceRequest::RegisterVolume { volume_id, .. } => {
                                    assert_eq!(
                                        volume_id,
                                        &server_expected
                                            .lock()
                                            .unwrap()
                                            .as_ref()
                                            .unwrap()
                                            .replica_volume()
                                            .to_string()
                                    );
                                    "volume"
                                }
                                ServiceRequest::ProvisionReplica {
                                    volume_id,
                                    owner_account_id,
                                    ..
                                } => {
                                    assert_eq!(role, Role::Root);
                                    let expected = server_expected.lock().unwrap();
                                    let expected = expected.as_ref().unwrap();
                                    assert_eq!(volume_id, &expected.root_volume.to_string());
                                    assert_eq!(owner_account_id, &expected.creator.to_string());
                                    if consumer == "world-conflict" {
                                        error = Some("immutable provisioning differs");
                                        code = "operation_conflict";
                                    }
                                    "provision"
                                }
                                ServiceRequest::RegisterSession {
                                    root_volume_id,
                                    shared_volume_id,
                                    session_id,
                                    ..
                                } => {
                                    let expected = server_expected.lock().unwrap();
                                    let expected = expected.as_ref().unwrap();
                                    assert_eq!(root_volume_id, &expected.root_volume.to_string());
                                    assert_eq!(
                                        shared_volume_id,
                                        &expected.shared_volume.map(|id| id.to_string())
                                    );
                                    assert_eq!(session_id, &expected.id);
                                    if consumer == "invalid-shared" {
                                        error = Some("invalid AP operation request");
                                        code = "invalid_request";
                                    } else if reject_registration {
                                        error = Some("fixture registration rejected");
                                    } else {
                                        registered = true;
                                    }
                                    "register"
                                }
                                ServiceRequest::PeerListen { .. } => {
                                    if !registered {
                                        error = Some("registration not found");
                                    }
                                    "listen"
                                }
                                ServiceRequest::OpenSession { .. } => {
                                    // The service may genuinely lose a record even after
                                    // acknowledgment. That error must remain visible.
                                    error = Some("registration not found");
                                    "open"
                                }
                                ServiceRequest::ResolveSession { .. } => {
                                    error = Some("registration not found");
                                    "resolve"
                                }
                                other => panic!(
                                    "unexpected request kind: {:?}",
                                    std::mem::discriminant(other)
                                ),
                            };
                            assert!(requests.len() < 16);
                            requests.push(name);
                            let response = ServiceResponse {
                                timing: Default::default(),
                                ok: error.is_none(),
                                operation_id: request.operation_id().into(),
                                error: error.map(Into::into),
                                code: error.map(|_| code.into()),
                                denial: None,
                                data,
                            };
                            if consumer == "canceled-registration" && name == "register" {
                                hold.send(()).unwrap();
                                released.take().unwrap().await.unwrap();
                            }
                            send.write_all(
                                &Frame::new(
                                    frame_type::DIRECT,
                                    service::PROTOCOL,
                                    SERVICE_DESTINATION,
                                    SERVICE_DESTINATION,
                                    serde_json::to_vec(&response).unwrap(),
                                )
                                .unwrap()
                                .encode()
                                .unwrap(),
                            )
                            .await
                            .unwrap();
                            if name != "listen" || error.is_some() {
                                send.finish().unwrap();
                            }
                            streams.push((send, read));
                        }
                        requests
                    })
                    .await
                    .unwrap()
                })
            });
            let (mut remote, _completion) = connected_remote(directory.path(), &store, config);
            let mut state = Synchronization::new(
                &store,
                ClientScope::FullClient,
                crate::trace::Interval::new("replication.sync"),
            )
            .unwrap();
            assert!(state.volumes.is_empty());
            assert!(!state.advance(&mut remote, &store, &[]).unwrap());
            assert!(store.pending_operations().unwrap().is_empty());
            // This case creates and queues a genuinely new signed build/session
            // after the cut, so build_uploaded cannot skip its dependency upload.
            let session = session.unwrap_or_else(|| lazy_session(&store, directory.path(), role));
            *expected.lock().unwrap() = Some(session.clone());
            assert!(store.is_local_session(&session.id).unwrap());
            store.open_automatic_volume(&session.id, role).unwrap();
            assert_eq!(store.is_local_session(&session.id).unwrap(), role == Role::Session);
            let pending = store.pending_operations().unwrap().into_iter().find(|pending| matches!(
                &pending.operation, PendingKind::RegisterSession { session: pending, .. } if pending.id == session.id
            )).unwrap();
            let entry = crate::store::volume_index::EntryAddress {
                volume: session.replica_volume(),
                entry: crate::store::EntryId::from_bytes([8; 15]).unwrap(),
            };
            let access = Access::session_version(
                store.account().id,
                &session.id,
                &session.resolved_build_id,
            );
            store.kv_put(&access, entry, b"retained", b"local first use").unwrap();
            let unrelated = store.create_volume("Unrelated pending registration", true).unwrap();
            let sibling = (consumer != "listeners" && role == Role::Root).then(|| {
                store
                    .create_session_binding(SessionCreation {
                        app: session.app.clone(),
                        selector: session.selector.clone(),
                        resolved_build_id: session.resolved_build_id.clone(),
                        root_volume: session.root_volume,
                        user_volume: None,
                        sync_shared: false,
                    })
                    .unwrap()
            });
            if consumer == "world-conflict" {
                let ordinary = store.create_volume("Ordinary root", true).unwrap();
                let healthy = store
                    .create_session(
                        &session.app,
                        session.selector.clone(),
                        &session.resolved_build_id,
                        ordinary.id,
                    )
                    .unwrap();
                remote
                    .sync_registrations(
                        &store,
                        remote.connection.as_ref().unwrap(),
                        Some(&[session.root_volume, ordinary.id]),
                        WorldRegistrations::Defer,
                    )
                    .unwrap();
                let after = store.pending_operations().unwrap();
                assert!(after.contains(&pending));
                assert!(after.iter().all(|op| !matches!(&op.operation,
                    PendingKind::RegisterSession { session, .. } if session.id == healthy.id)));
            }
            let result = match consumer {
                "listeners" => {
                    assert!(!state.advance(&mut remote, &store, &[]).unwrap());
                    if state.first_error.is_none() {
                        assert!(!state.advance(&mut remote, &store, &[]).unwrap());
                    }
                    assert!(
                        state.synchronized.is_empty(),
                        "failed admission cannot authorize file sync"
                    );
                    state.first_error.take().map_or(Ok(()), Err)
                }
                "session" | "late-session" | "unsupported-shared" | "invalid-shared"
                | "world-conflict" => remote.sync_required_session(&store, &session),
                "canceled-registration" => {
                    let canceled = Arc::new(crate::engine::cancellation::Canceled::default());
                    remote.set_cancellation(Some(canceled.clone()));
                    std::thread::scope(|scope| {
                        let task = scope.spawn(|| remote.sync_required_session(&store, &session));
                        held.recv_timeout(Duration::from_secs(10)).unwrap();
                        assert!(store.pending_operations().unwrap().contains(&pending));
                        canceled.raise();
                        // An accepted durable registration still owns its ACK.
                        // Cancellation stops the following OpenSession, not this commit.
                        release.send(()).unwrap();
                        task.join().unwrap()
                    })
                }
                "resolution" => remote.resolve_session(&store, &session.id).map(|_| ()),
                "files" => {
                    remote.sync_blob_selected(&store, session.root_volume, std::iter::empty(), &[])
                }
                "owner" => {
                    remote.sync_owned_volume(&store, store.volume(session.root_volume).unwrap())
                }
                _ => unreachable!(),
            };
            if consumer == "canceled-registration" {
                assert!(result.as_ref().unwrap_err().is::<CanceledOperation>());
            }
            let error = result.err().map(|error| error.to_string());
            if consumer == "unsupported-shared" {
                let expected = "This session needs an updated sync service. Your local data has been kept. Try again after the service is updated.";
                assert_eq!(error.as_deref(), Some(expected));
                // The cached absent capability fails an explicit retry without
                // another discovery request or changing the retained operation.
                assert_eq!(
                    remote.sync_required_session(&store, &session).unwrap_err().to_string(),
                    expected
                );
                // The initial/reconnect pass continues with ordinary registrations
                // while both owner bootstrap and session access retain the Shared error.
                let root = store.create_volume("Baseline root", true).unwrap();
                let baseline = store
                    .create_session(
                        &session.app,
                        session.selector.clone(),
                        &session.resolved_build_id,
                        root.id,
                    )
                    .unwrap();
                let mut reconnect = Synchronization::new(
                    &store,
                    ClientScope::Provider(vec![root.id, session.replica_volume()]),
                    crate::trace::Interval::new("replication.sync"),
                )
                .unwrap();
                reconnect.registrations(&remote, &store).unwrap();
                assert!(matches!(reconnect.phase, Phase::Owned));
                assert_eq!(reconnect.volumes, [root.id]);
                let deferred = store.volume(session.replica_volume()).unwrap();
                assert_eq!(
                    reconnect.first_error.unwrap().to_string(),
                    format!(
                        "Couldn’t sync volume {:?} ({})\n{expected}",
                        deferred.name, deferred.id
                    )
                );
                assert!(store.pending_operations().unwrap().iter().all(|op| !matches!(
                    &op.operation, PendingKind::RegisterSession { session, .. } if session.id == baseline.id)));
                assert_eq!(
                    remote
                        .sync_owned_volume(&store, store.volume(session.replica_volume()).unwrap())
                        .unwrap_err()
                        .to_string(),
                    expected
                );
                // An owner first seen after registration is deferred by the
                // owner phase itself, allowing an unrelated publication to proceed.
                let mut late = BTreeSet::new();
                remote
                    .sync_registered_owners(&store, Some(&[session.replica_volume()]), &mut late)
                    .unwrap();
                assert_eq!(late, BTreeSet::from([session.replica_volume()]));
            }
            if reject_registration {
                // The backing registration succeeded. A rejected session must not
                // block owner-only file work or consume another session's intent.
                remote
                    .sync_blob_selected(&store, session.replica_volume(), std::iter::empty(), &[])
                    .unwrap();
            }
            // A selected dependency cannot publish an unrelated volume or bypass
            // the provider's existing concrete scope. Rejection retains its intent.
            *remote.scope.write() = ClientScope::Provider(vec![]);
            assert!(
                remote
                    .sync_registration_dependencies(&store, unrelated.id, None)
                    .unwrap_err()
                    .to_string()
                    .contains("outside client scope")
            );
            remote.disconnect();
            let mut requests = server.join().unwrap();
            if consumer == "world-conflict" {
                assert_eq!(requests.last(), Some(&"provision"));
                assert!(requests.contains(&"baseline-volume"));
                assert!(requests.contains(&"baseline-session"));
                requests.retain(|name| !matches!(*name, "baseline-volume" | "baseline-session"));
            }
            let session_admission = !matches!(consumer, "owner" | "files");
            let mut expected = if consumer == "late-session" {
                vec!["volume", "upload"]
            } else {
                vec!["upload", "volume"]
            };
            if role == Role::Session {
                expected.push("describe");
            }
            if session_admission && consumer != "unsupported-shared" {
                if role == Role::Root {
                    expected.push("provision");
                }
                if consumer != "world-conflict" {
                    expected.push("register");
                }
            }
            let expected_error = if reject_registration {
                Some("fixture registration rejected")
            } else {
                match consumer {
                    "listeners" => {
                        if role == Role::Root {
                            expected.push("listen");
                        }
                        expected.push("open");
                        Some("registration not found")
                    }
                    "session" | "late-session" => {
                        expected.push("open");
                        Some("registration not found")
                    }
                    "resolution" => {
                        expected.push("resolve");
                        Some("registration not found")
                    }
                    "unsupported-shared" => {
                        expected.extend(["baseline-volume", "baseline-session"]);
                        error.as_deref()
                    }
                    "invalid-shared" => Some("invalid AP operation request"),
                    "canceled-registration" => Some(CANCELED),
                    "world-conflict" => Some("immutable provisioning differs"),
                    "files" => None,
                    "owner" => Some("live replication is unavailable"),
                    _ => unreachable!(),
                }
            };
            assert_eq!(
                requests, expected,
                "{consumer}, {role:?}, reject={reject_registration}: {error:?}"
            );
            // Rejected registrations identify their own backing. The full sync
            // listener/session pass also retains its scope on admission failure.
            if reject_registration
                || matches!(consumer, "listeners" | "invalid-shared" | "world-conflict")
            {
                let volume = store.volume(session.replica_volume()).unwrap();
                let cause = expected_error.expect("this case rejects registration or admission");
                assert_eq!(
                    error.as_deref().unwrap(),
                    format!("Couldn’t sync volume {:?} ({})\n{cause}", volume.name, volume.id),
                    "{consumer}",
                );
            } else {
                assert_eq!(error.as_deref(), expected_error, "{consumer}");
            }
            let remaining = store.pending_operations().unwrap();
            let session_pending = reject_registration
                || !session_admission
                || matches!(consumer, "unsupported-shared" | "invalid-shared" | "world-conflict");
            assert_eq!(
                remaining.len(),
                1 + usize::from(sibling.is_some()) + usize::from(session_pending)
            );
            assert_eq!(remaining.contains(&pending), session_pending);
            if let Some(sibling) = sibling {
                assert!(remaining.iter().any(|op| matches!(&op.operation,
                    PendingKind::RegisterSession { session, .. } if session.id == sibling.id)));
            }
            assert!(remaining.iter().any(|pending| matches!(&pending.operation,
                PendingKind::RegisterVolume { volume } if volume.id == unrelated.id)));
            assert_eq!(store.session(&session.id).unwrap(), session);
            assert_eq!(
                store.kv_read(&access, entry, b"retained", 0, 64, None).unwrap().bytes,
                b"local first use"
            );
        }
    }
}
