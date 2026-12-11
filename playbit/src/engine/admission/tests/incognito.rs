//! Exercise the private data route through authenticated GUI IPC and a real CLI lease.
use super::*;
use crate::{
    engine::{incognito::Selection, session_instance::Context},
    runtime::host::{DataCall, DataOperation, DataResult},
    store::{
        Access, Id, PersonalVolumeGrant,
        volume_index::{EntryAddress, EntryKind},
    },
};

mod world_files;

#[test]
fn owner_socket_isolates_writable_and_read_only_mounts_and_retires_the_context() {
    let mut f = Fixture::new();
    let store = f.engine.services.store.clone();
    let owner = Access::owner(store.account().id);
    let volume = store.create_volume("Source", true).unwrap().id;
    let read_only = store.create_volume("Read only", false).unwrap().id;
    let source = store.create_database(&owner, volume, "values", EntryKind::KvDb {}).unwrap().id;
    let other = store.create_database(&owner, read_only, "values", EntryKind::KvDb {}).unwrap().id;
    let log = store.create_bloblog(&owner, volume, "log").unwrap().id;
    let original = store.create_blob(&owner, volume, "note", b"original").unwrap().id;
    let address = EntryAddress { volume, entry: source };
    store.kv_put(&owner, address, b"k", b"start").unwrap();
    let (lease, claim, path) = start(
        &mut f,
        vec![
            PersonalVolumeGrant { volume, write: true },
            PersonalVolumeGrant { volume: read_only, write: false },
        ],
    );
    let context = claim.context;
    let call = |f: &mut Fixture, op, mutation, volume, operation| {
        syscall(f, context, op, mutation, volume, operation)
    };
    let read = || DataOperation::KvRead {
        entry_id: *source.as_bytes(),
        key: b"k".to_vec(),
        offset: 0,
        limit: 8,
        root: None,
    };
    let put = |entry: crate::store::EntryId| DataOperation::KvPut {
        entry_id: *entry.as_bytes(),
        key: b"k".to_vec(),
        value: b"run".to_vec(),
    };
    store.kv_put(&owner, address, b"k", b"changed").unwrap();
    assert!(
        matches!(call(&mut f, 1, 0, volume, read()), Ok(DataResult::KvRead(chunk)) if chunk.bytes == b"start")
    );
    assert_eq!(call(&mut f, 2, 1, volume, put(source)), Ok(DataResult::KvWritten));
    assert!(
        matches!(call(&mut f, 3, 0, volume, read()), Ok(DataResult::KvRead(chunk)) if chunk.bytes == b"run")
    );
    assert_eq!(store.kv_read(&owner, address, b"k", 0, 8, None).unwrap().bytes, b"changed");
    let append_id = *Id::generate().unwrap().as_bytes();
    let append = |body: &[u8]| DataOperation::BloblogAppend {
        log: *log.as_bytes(),
        append_id,
        blobs: vec![body.to_vec()],
    };
    for (op, mutation) in [(4, 2), (5, 3)] {
        assert!(matches!(
            call(&mut f, op, mutation, volume, append(b"test")),
            Ok(DataResult::BloblogAppended(_))
        ));
    }
    assert_eq!(
        call(&mut f, 6, 4, volume, append(b"other")),
        Err(playbit_api::abi::syscall::Error::Conflict)
    );
    let page = DataOperation::BloblogReadChunk { log: *log.as_bytes(), cursor: None, offset: 0 };
    assert!(
        matches!(call(&mut f, 7, 0, volume, page), Ok(DataResult::BloblogFrame(frame)) if playbit_api::abi::bloblog::decode_page(&frame).unwrap().entries.next().unwrap().data == b"test")
    );
    assert!(store.bloblog_get(&owner, volume, log, None).unwrap().entries.is_empty());
    assert_eq!(
        call(&mut f, 8, 5, read_only, put(other)),
        Err(playbit_api::abi::syscall::Error::AccessDenied)
    );
    check_file_overlay(&mut f, context, volume, read_only);
    assert_eq!(store.read_blob_entry(&owner, volume, original).unwrap(), b"original");
    drop(lease);
    let deadline = Instant::now() + Duration::from_secs(10);
    while f.engine.session_instances.owns_context(context) || path.exists() {
        assert!(Instant::now() < deadline, "closed lease retired its private run");
        f.turn();
        std::thread::yield_now();
    }
    assert_eq!(
        call(&mut f, 9, 0, volume, read()),
        Err(playbit_api::abi::syscall::Error::StaleHandle)
    );
    check_retired_mount_requests(&mut f, claim.session.id, volume);
}

fn check_retired_mount_requests(f: &mut Fixture, session: String, volume: Id) {
    let source = f.engine.services.store.clone();
    source
        .save_recovery_state(&crate::store::RecoveryState {
            secret: [7; 16],
            acknowledged: true,
            revision: 1,
            synchronized_digest: None,
            pending: None,
        })
        .unwrap();
    assert!(source.pending_account_record(None).unwrap().is_none());
    let grants = vec![PersonalVolumeGrant { volume, write: true }];
    for request in [
        Request::SelectPersonalVolumes { session: session.clone(), grants: grants.clone() },
        Request::AddPersonalVolumes { session: session.clone(), grants },
    ] {
        assert!(matches!(f.exchange(request), Reply::Error { .. }));
        assert_eq!(source.personal_volume_grants(&session).unwrap(), None);
        assert!(source.pending_account_record(None).unwrap().is_none());
    }
}

fn check_file_overlay(f: &mut Fixture, context: Context, volume: Id, read_only: Id) {
    use super::files::{call, exchange, file};
    use crate::{
        engine::file_service,
        runtime::host::files::{Action, Output, PUBLISHED},
    };
    use playbit_api::abi::files::{FILE_READ, FILE_WRITE};
    let mut sequence = 0;
    let root = file(
        exchange(f, context, &mut sequence, file_service::Request::VolumeRoot { volume }).unwrap(),
    );
    let open = |mode| Action::Open { path: b"note".to_vec(), mode };
    let writer = file(call(f, context, &mut sequence, root, open(FILE_WRITE)).unwrap());
    call(
        f,
        context,
        &mut sequence,
        writer,
        Action::Write { offset: 0, bytes: b"private!".to_vec() },
    )
    .unwrap();
    assert!(matches!(
        call(f, context, &mut sequence, writer, Action::Close { flags: 0 }),
        Ok(Output::Close { error: 0, publication: PUBLISHED, .. })
    ));
    let reader = file(call(f, context, &mut sequence, root, open(FILE_READ)).unwrap());
    assert_eq!(
        call(f, context, &mut sequence, reader, Action::Read { offset: 0, length: 16 }).unwrap(),
        Output::Read { bytes: b"private!".to_vec() }
    );
    let limited = file(
        exchange(
            f,
            context,
            &mut sequence,
            file_service::Request::VolumeRoot { volume: read_only },
        )
        .unwrap(),
    );
    assert_eq!(
        call(f, context, &mut sequence, limited, open(FILE_WRITE)),
        Err(playbit_api::abi::syscall::Error::AccessDenied)
    );
}

#[test]
fn private_volume_chooser_lists_large_catalog_with_run_grants() {
    let mut f = Fixture::new();
    let store = f.engine.services.store.clone();
    for index in 0..128 {
        store.create_volume(&format!("{index:0256}"), false).unwrap();
    }
    let catalog = store.personal_volumes().unwrap();
    assert_eq!(catalog.len(), 128);
    let initial = vec![PersonalVolumeGrant { volume: catalog[0].id, write: false }];
    let (_lease, claim, _) = start(&mut f, initial.clone());
    let session_id = claim.session.id;
    let Reply::PersonalVolumes { session, volumes, grants } =
        f.exchange(Request::PersonalVolumes { session: session_id.clone() })
    else {
        panic!("expected the complete private-run volume chooser");
    };
    assert_eq!(session, session_id);
    assert_eq!(volumes, catalog);
    assert_eq!(grants, Some(initial));
    assert!(store.personal_volume_grants(&session).unwrap().is_none());
}

#[test]
fn later_mount_and_build_changes_preserve_the_private_copy() {
    use crate::engine::{reply::DeveloperReply, session_instance::ReconstructionTarget};
    let mut f = Fixture::new();
    let store = f.engine.services.store.clone();
    let owner = Access::owner(store.account().id);
    let volume = store.create_volume("Later mount", false).unwrap().id;
    let entry = store.create_database(&owner, volume, "values", EntryKind::KvDb {}).unwrap().id;
    let address = EntryAddress { volume, entry };
    let (_lease, claim, _) = start(&mut f, vec![]);
    let context = claim.context;
    let session = claim.session.id;
    store.kv_put(&owner, address, b"k", b"at mount").unwrap();
    let grant = PersonalVolumeGrant { volume, write: true };
    assert!(matches!(
        f.exchange(Request::AddPersonalVolumes { session: session.clone(), grants: vec![grant] }),
        Reply::PersonalVolumesSelected { personal_volumes_selected: true }
    ));
    store.kv_put(&owner, address, b"k", b"new source").unwrap();
    let read = || DataOperation::KvRead {
        entry_id: *entry.as_bytes(),
        key: b"k".to_vec(),
        offset: 0,
        limit: 16,
        root: None,
    };
    let get = |f: &mut Fixture, ctx, op| {
        let Ok(DataResult::KvRead(chunk)) = syscall(f, ctx, op, 0, volume, read()) else {
            panic!("expected private value")
        };
        chunk.bytes
    };
    assert_eq!(get(&mut f, context, 1), b"at mount");
    let put = DataOperation::KvPut {
        entry_id: *entry.as_bytes(),
        key: b"k".to_vec(),
        value: b"private edit".to_vec(),
    };
    assert_eq!(syscall(&mut f, context, 2, 1, volume, put), Ok(DataResult::KvWritten));
    let unknown = Id::generate().unwrap();
    let bad_selection = f.exchange(Request::SelectPersonalVolumes {
        session: session.clone(),
        grants: vec![PersonalVolumeGrant { volume: unknown, write: true }],
    });
    assert!(matches!(bad_selection, Reply::Error { .. }));
    assert_eq!(get(&mut f, context, 3), b"private edit");
    let bundle = f._directory.path().join("reload.pbapp");
    std::fs::write(&bundle, b"not a package").unwrap();
    let update = || Request::UpdateIncognito { instance: context.instance, bundle: bundle.clone() };
    assert!(matches!(f.exchange(update()), Reply::Error { .. }));
    assert_eq!(get(&mut f, context, 4), b"private edit");
    let next = crate::package::signature::testing::signed(
        &store,
        crate::engine::tests::counted_button_package(false),
    )
    .unwrap();
    let build = next.id().unwrap();
    assert_ne!(build, claim.instance.build);
    std::fs::write(&bundle, next.to_bytes().unwrap()).unwrap();
    assert!(
        matches!(f.exchange(update()),Reply::Developer(DeveloperReply::Updated {resolved_build_id:Some(id),..}) if id == build)
    );
    let Reply::InstanceAdmission(replacement) = f.exchange(Request::InstanceReconstruct {
        context,
        target: Box::new(ReconstructionTarget { incarnation: context.incarnation, build }),
    }) else {
        panic!("expected a new authenticated generation")
    };
    assert_eq!(session, replacement.session.id);
    assert_eq!(get(&mut f, replacement.context, 1), b"private edit");
    assert_eq!(store.kv_read(&owner, address, b"k", 0, 16, None).unwrap().bytes, b"new source");
}

#[test]
fn dispatched_mount_finishes_after_the_edit_socket_closes() {
    let mut f = Fixture::new();
    let source = f.engine.services.store.clone();
    let volume = source.create_volume("Later mount", false).unwrap().id;
    let owner = Access::owner(source.account().id);
    let entry = source.create_database(&owner, volume, "values", EntryKind::KvDb {}).unwrap().id;
    source.kv_put(&owner, EntryAddress { volume, entry }, b"k", b"captured").unwrap();
    let (lease, claim, _) = start(&mut f, vec![]);
    let session = claim.session.id;
    let grant = PersonalVolumeGrant { volume, write: false };
    let request =
        || Request::AddPersonalVolumes { session: session.clone(), grants: vec![grant.clone()] };
    let mut editor = f.client();
    ipc::write(&mut editor, &encode_request(&request()).unwrap()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let has_editor = |f: &Fixture| {
        f.queue.pending.iter().any(|pending| matches!(pending.state, State::IncognitoEdit(_)))
    };
    while !has_editor(&f) {
        assert!(Instant::now() < deadline, "mount request was dispatched");
        f.turn();
    }
    // Drive socket EOF before the next engine completion, even for a very fast capture.
    drop(editor);
    while has_editor(&f) {
        let timeout = deadline.checked_duration_since(Instant::now()).unwrap();
        let mut budget = TURN_BYTES;
        f.queue.poll_io(&mut f.engine, Some(timeout), &mut budget).unwrap();
    }
    assert!(matches!(f.engine.start_incognito_edit(request(), &lease),
        Err(error) if error.to_string().contains("already in progress")));
    let context = claim.context;
    let revision = f.engine.session_instances.mount_revision(context.instance);
    while f.engine.session_instances.mount_revision(context.instance) == revision {
        assert!(Instant::now() < deadline, "run published the disconnected editor's mount");
        f.turn();
    }
    let read = DataOperation::KvRead {
        entry_id: *entry.as_bytes(),
        key: b"k".to_vec(),
        offset: 0,
        limit: 16,
        root: None,
    };
    assert!(matches!(syscall(&mut f, context, 1, 0, volume, read),
        Ok(DataResult::KvRead(chunk)) if chunk.bytes == b"captured"));
    assert!(matches!(
        f.exchange(Request::SelectPersonalVolumes { session, grants: vec![] }),
        Reply::PersonalVolumesSelected { personal_volumes_selected: true }
    ));
}

#[test]
fn personal_grants_cannot_duplicate_an_automatic_user_override() {
    let mut f = Fixture::new();
    let source = f.engine.services.store.clone();
    let user = source.create_volume("User override", false).unwrap().id;
    let candidate = source.create_volume("Additional", false).unwrap().id;
    let previous = source.create_volume("Selected", false).unwrap().id;
    let owner = Access::owner(source.account().id);
    let entry = source.create_database(&owner, user, "notes", EntryKind::KvDb {}).unwrap().id;
    source.kv_put(&owner, EntryAddress { volume: user, entry }, b"k", b"notes").unwrap();
    let grants = vec![
        PersonalVolumeGrant { volume: candidate, write: false },
        PersonalVolumeGrant { volume: user, write: true },
    ];
    let rejected = launch(&mut f, Some(user), grants.clone());
    assert!(matches!(next_run_event(&mut f, &rejected),
        Reply::Error { error } if error.contains("already an automatic mount")));
    drop(rejected);

    let retained = vec![PersonalVolumeGrant { volume: previous, write: false }];
    let lease = launch(&mut f, Some(user), retained.clone());
    let Reply::IncognitoReady { instance, session, .. } = next_run_event(&mut f, &lease) else {
        panic!("expected a prepared run with a User override");
    };
    let Reply::InstanceAdmission(claim) =
        f.exchange(Request::InstanceClaim { instance: instance.id })
    else {
        panic!("expected a live private instance");
    };
    let revision = f.engine.session_instances.mount_revision(instance.id);
    for request in [
        Request::AddPersonalVolumes { session: session.id.clone(), grants: grants.clone() },
        Request::SelectPersonalVolumes { session: session.id.clone(), grants },
    ] {
        assert!(matches!(f.exchange(request),
            Reply::Error { error } if error.contains("already an automatic mount")));
        let private = &f.engine.incognito.services(&session.id).unwrap().store;
        assert_eq!(private.personal_volume_grants(&session.id).unwrap().as_ref(), Some(&retained));
        assert!(matches!(private.volume(candidate), Err(crate::store::Error::NotFound(_))));
        assert_eq!(f.engine.session_instances.mount_revision(instance.id), revision);
    }
    let read = DataOperation::KvRead {
        entry_id: *entry.as_bytes(),
        key: b"k".to_vec(),
        offset: 0,
        limit: 16,
        root: None,
    };
    assert!(matches!(syscall(&mut f, claim.context, 1, 0, user, read),
        Ok(DataResult::KvRead(chunk)) if chunk.bytes == b"notes"));
}

fn launch(f: &mut Fixture, user: Option<Id>, grants: Vec<PersonalVolumeGrant>) -> UnixStream {
    let package = crate::package::signature::testing::signed(
        &f.engine.services.store,
        crate::engine::tests::button_package(),
    )
    .unwrap();
    launch_package(f, &package, user, grants)
}

fn launch_package(
    f: &Fixture,
    package: &crate::package::Package,
    user: Option<Id>,
    grants: Vec<PersonalVolumeGrant>,
) -> UnixStream {
    let path = f._directory.path().join("dev.pbapp");
    std::fs::write(&path, package.to_bytes().unwrap()).unwrap();
    let mut lease = f.client();
    lease.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let request = Request::StartIncognito {
        selector: Box::new(Selection::Bundle(path)),
        root: None,
        user,
        grants,
    };
    ipc::write(&mut lease, &encode_request(&request).unwrap()).unwrap();
    lease
}

fn prepare(
    f: &mut Fixture,
    grants: Vec<PersonalVolumeGrant>,
) -> (UnixStream, Id, std::path::PathBuf) {
    let lease = launch(f, None, grants);
    let Reply::IncognitoReady { instance, session, path, .. } = next_run_event(f, &lease) else {
        panic!("expected a prepared run");
    };
    assert!(f.engine.services.store.session(&session.id).is_err());
    assert_eq!(path.file_name().unwrap().to_str().unwrap(), instance.id.to_string());
    (lease, instance.id, path)
}

fn next_run_event(f: &mut Fixture, lease: &UnixStream) -> Reply {
    let mut reader = lease.try_clone().unwrap();
    let ready = std::thread::spawn(move || {
        loop {
            let bytes = ipc::read(&mut reader).unwrap();
            match rkyv::api::low::from_bytes::<Reply, rkyv::rancor::Error>(&bytes).unwrap() {
                Reply::IncognitoProgress { .. } => {}
                reply => break reply,
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready.is_finished() {
        assert!(Instant::now() < deadline, "expected a private run event");
        f.turn();
        std::thread::yield_now();
    }
    ready.join().unwrap()
}

fn start(
    f: &mut Fixture,
    grants: Vec<PersonalVolumeGrant>,
) -> (UnixStream, crate::engine::session_instance::Admission, std::path::PathBuf) {
    let (lease, id, path) = prepare(f, grants);
    let Reply::InstanceAdmission(claim) = f.exchange(Request::InstanceClaim { instance: id })
    else {
        panic!("private instance must be claimable");
    };
    assert!(claim.session_reference.is_none());
    assert!(matches!(next_run_event(f, &lease), Reply::IncognitoClaimed));
    (lease, claim, path)
}

#[test]
fn unclaimed_launch_ends_without_confirming_startup() {
    let mut f = Fixture::new();
    let (lease, instance, _) = prepare(&mut f, vec![]);
    let incarnation = f.engine.session_instances.incarnation();
    assert!(matches!(
        f.exchange(Request::InstanceLaunchFailed { instance, incarnation }),
        Reply::Instance(_)
    ));
    assert!(matches!(next_run_event(&mut f, &lease), Reply::IncognitoEnded));
}

#[test]
fn lifetime_observer_acknowledges_admission_before_reporting_retirement() {
    let mut f = Fixture::new();
    let (lease, claim, _) = start(&mut f, vec![]);
    let instance = claim.instance.id;
    let mut watcher = f.client();
    let request = || Request::WaitIncognitoEnd { instance };
    ipc::write(&mut watcher, &encode_request(&request()).unwrap()).unwrap();
    assert!(
        matches!(next_run_event(&mut f, &watcher), Reply::IncognitoWatching { instance: id } if id == instance)
    );
    assert!(matches!(f.exchange(request()), Reply::Error { .. }));
    drop(lease);
    assert!(matches!(next_run_event(&mut f, &watcher), Reply::IncognitoEnded));
}

fn syscall(
    f: &mut Fixture,
    context: Context,
    op: u64,
    mutation: u64,
    volume: Id,
    operation: DataOperation,
) -> crate::runtime::host::HostResult<DataResult> {
    let data = DataCall { volume: *volume.as_bytes(), operation };
    let Reply::Syscall(out) = f.exchange(Request::Syscall {
        context: context.into(),
        operation: op,
        mutation,
        call: Box::new(data.clone()),
    }) else {
        panic!("expected syscall result")
    };
    out.take(context, op, mutation, &data)
}
