//! Exercise ordinary store operations against real private backing files.
#![allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
use super::*;
use crate::store::{DatabaseId, volume_index::EntryKind};

struct Resident;
impl IncognitoPreparation for Resident {
    fn progress(&self, _: Id, _: u64) -> Result<()> {
        Ok(())
    }
    fn fetch_blob(&self, _: &Access, _: &BlobVersion, _: &mut fs::File) -> Result<()> {
        Err(Error::NotFound("fixture snapshot body"))
    }
}

fn open_run(source: &Arc<LocalStore>) -> LocalStore {
    let path = crate::paths::private_directory(&source.path, "staging/incognito")
        .unwrap()
        .join(Id::generate().unwrap().to_string());
    fs::create_dir(&path).unwrap();
    source.open_incognito(&path).unwrap()
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
#[test]
fn captured_bloblog_append_ids_keep_their_payload_and_batch_length() {
    use crate::store::bloblog::{ApReceipt, append_entries};

    let profile = tempfile::tempdir().unwrap();
    let source = Arc::new(LocalStore::open(profile.path()).unwrap());
    let access = Access::owner(source.account.id);
    let volume = source.create_volume("Logs", true).unwrap().id;
    let log = source.create_bloblog(&access, volume, "Events").unwrap().id;
    let append = Id::generate().unwrap();
    let batch = vec![vec![1], vec![2]];
    let entries = append_entries(access.account, volume, log, append, &batch).unwrap();
    source.bloblog_receive_ap(&access, volume, log, &entries, ApReceipt::Batch).unwrap();
    let private = open_run(&source);
    source.capture_incognito_mounts(&private, &[volume], &Resident).unwrap();

    for conflicting in [vec![vec![3], vec![2]], vec![vec![1]], vec![vec![1], vec![2], vec![3]]] {
        assert!(matches!(
            private.incognito_bloblog_append(&access, volume, log, append, &conflicting),
            Err(Error::AlreadyExists(_))
        ));
    }
    private.incognito_bloblog_append(&access, volume, log, append, &batch).unwrap();
    assert_eq!(private.bloblog_get(&access, volume, log, None).unwrap().entries, entries);
    let later = Id::generate().unwrap();
    let ordinary = append_entries(access.account, volume, log, later, &[vec![4]]).unwrap();
    source.bloblog_receive(&access, volume, log, &ordinary).unwrap();
    let private_batch = [vec![5]];
    for _ in 0..2 {
        private.incognito_bloblog_append(&access, volume, log, later, &private_batch).unwrap();
    }
    let local = append_entries(access.account, volume, log, later, &private_batch).unwrap();
    assert_eq!(
        private.bloblog_get(&access, volume, log, None).unwrap().entries,
        [entries.as_slice(), local.as_slice()].concat()
    );
    assert_eq!(
        source.bloblog_get(&access, volume, log, None).unwrap().entries,
        [entries.as_slice(), ordinary.as_slice()].concat()
    );
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
#[test]
fn a_capture_between_ap_pages_cannot_accept_a_truncated_bloblog_append() {
    use crate::store::bloblog::{ApReceipt, Cursor, Log, MAX_BLOBS, Page, append_entries};

    let profile = tempfile::tempdir().unwrap();
    let source = Arc::new(LocalStore::open(profile.path()).unwrap());
    let access = Access::owner(source.account.id);
    let volume = source.create_volume("Paged", true).unwrap().id;
    let log = source.create_bloblog(&access, volume, "Events").unwrap().id;
    let db = create_replica(&profile.path().join("ap"), [7; 32], CACHE_BYTES).unwrap();
    let ap = Log { database: &db, volume, entry: log, encryption_key: None, now: now_unix_secs() };
    let old = append_entries(
        access.account,
        volume,
        log,
        Id::generate().unwrap(),
        &vec![vec![0]; MAX_BLOBS - 1],
    )
    .unwrap();
    ap.apply(&old, false).unwrap();
    let append = Id::generate().unwrap();
    let batch = [vec![1], vec![2]];
    let entries = append_entries(access.account, volume, log, append, &batch).unwrap();
    ap.apply(&entries, false).unwrap();
    let first = ap.get(None).unwrap();
    let second = ap.get(Some(&first.cursor)).unwrap();
    assert!(first.more && !second.more);
    assert_eq!(first.entries.last(), entries.first());
    assert_eq!(second.entries, entries[1..]);
    let receive = |after: Option<&Cursor>, page: &Page| {
        source
            .bloblog_receive_ap(
                &access,
                volume,
                log,
                &page.entries,
                ApReceipt::Page { after, cursor: &page.cursor, more: page.more },
            )
            .unwrap();
    };
    let capture = || {
        let run = open_run(&source);
        source.capture_incognito_mounts(&run, &[volume], &Resident).unwrap();
        run
    };
    receive(None, &first);
    let partial = capture();
    let retry = |run: &LocalStore, blobs: &[Vec<u8>]| {
        run.incognito_bloblog_append(&access, volume, log, append, blobs)
    };
    for blobs in [&batch[..1], &batch[..]] {
        assert!(matches!(retry(&partial, blobs), Err(Error::Unavailable(_))));
    }
    assert!(matches!(retry(&partial, &[vec![3]]), Err(Error::AlreadyExists(_))));
    receive(Some(&first.cursor), &second);
    let complete = capture();
    assert!(matches!(retry(&complete, &batch[..1]), Err(Error::AlreadyExists(_))));
    retry(&complete, &batch).unwrap();
    assert!(matches!(retry(&partial, &batch[..1]), Err(Error::Unavailable(_))));
}

#[test]
fn isolated_bindings_read_their_own_edits_and_enforce_current_source_authority() {
    use crate::store::object_contract::{Grant, Principal, Subject};
    let profile = tempfile::tempdir().unwrap();
    let source = Arc::new(LocalStore::open(profile.path()).unwrap());
    let package = Package::new(
        "incognito".into(),
        "Incognito".into(),
        b"\0asm\x01\0\0\0".to_vec(),
        Default::default(),
    )
    .unwrap();
    let package = publisher::install_test_package(&source, package).unwrap();
    let app = package.identity().unwrap().clone();
    let root = source.open_app_volume(&app, Role::Root).unwrap().id;
    let owner = Access::owner(source.account.id);
    let volume = source.create_volume("Selected", true).unwrap().id;
    let entry = source.create_database(&owner, volume, "notes", EntryKind::KvDb {}).unwrap().id;
    let address = EntryAddress { volume, entry };
    source.kv_put(&owner, address, b"item", b"initial").unwrap();
    let private = open_run(&source);
    let build = package.id().unwrap();
    let request = SessionCreation {
        app,
        selector: BuildSelector::Exact { build_id: build.clone() },
        resolved_build_id: build.clone(),
        root_volume: root,
        user_volume: None,
        sync_shared: true,
    };
    let grant = PersonalVolumeGrant { volume, write: true };
    let session = source
        .prepare_incognito(
            &private,
            request.clone(),
            &package,
            std::slice::from_ref(&grant),
            &Resident,
        )
        .unwrap();
    let access = Access::session_version(source.account.id, &session.id, &build);
    let second = open_run(&source);
    let another =
        source.prepare_incognito(&second, request, &package, &[grant], &Resident).unwrap();
    let other_access = Access::session_version(source.account.id, &another.id, &build);
    assert_ne!(session.id, another.id);
    private.kv_put(&access, address, b"item", b"private").unwrap();
    source.kv_put(&owner, address, b"item", b"source").unwrap();
    assert_eq!(private.kv_read(&access, address, b"item", 0, 32, None).unwrap().bytes, b"private");
    assert_eq!(
        second.kv_read(&other_access, address, b"item", 0, 32, None).unwrap().bytes,
        b"initial"
    );
    assert_eq!(source.kv_read(&owner, address, b"item", 0, 32, None).unwrap().bytes, b"source");
    source
        .set_entry_permissions(
            &owner,
            volume,
            entry,
            EntryAcl::Replace(Acl {
                grants: vec![Grant {
                    subject: Subject::Principal(Principal::Human(owner.account)),
                    permissions: vec![Permission::Read],
                }],
            }),
        )
        .unwrap();
    assert!(matches!(
        private.kv_put(&access, address, b"item", b"denied"),
        Err(Error::AccessDenied(_))
    ));
    assert_eq!(private.kv_read(&access, address, b"item", 0, 32, None).unwrap().bytes, b"private");
    source.set_entry_permissions(&owner, volume, entry, EntryAcl::Inherit).unwrap();
    source.remove_entry(&owner, volume, entry).unwrap();
    assert_eq!(private.resolve_entry(&access, volume, "notes").unwrap().id, entry);
    assert_eq!(private.kv_read(&access, address, b"item", 0, 32, None).unwrap().bytes, b"private");
    for name in ["database", "file"] {
        let created = if name == "database" {
            let id = private.create_database(&access, volume, name, EntryKind::KvDb {}).unwrap().id;
            let address = EntryAddress { volume, entry: id };
            private.kv_put(&access, address, b"private", b"first").unwrap();
            private.kv_put(&access, address, b"private", b"second").unwrap();
            assert_eq!(
                private.kv_read(&access, address, b"private", 0, 32, None).unwrap().bytes,
                b"second"
            );
            id
        } else {
            let id = private.create_blob(&access, volume, name, b"first").unwrap().id;
            private.write_blob(&access, volume, id, b"second").unwrap();
            assert_eq!(private.read_blob_entry(&access, volume, id).unwrap(), b"second");
            id
        };
        assert!(source.entry(&owner, volume, created).is_err());
        private.rename_entry(&access, volume, created, "renamed").unwrap();
        assert_eq!(private.resolve_entry(&access, volume, "renamed").unwrap().id, created);
        private.remove_entry(&access, volume, created).unwrap();
        assert!(private.resolve_entry(&access, volume, "renamed").is_err());
    }
    assert!(!private.has_pending_entry_blob_uploads().unwrap());
    let shared = private.open_automatic_volume(&session.id, Role::Session).unwrap();
    assert_eq!(session.shared_volume, Some(shared.id));
    assert!(source.volume(shared.id).is_err());
    assert!(private.pending_operations().unwrap().is_empty());
    assert!(private.session_reference(&session.id).is_err());
    assert!(source.session(&session.id).is_err());
    assert!(private.recovery_catalog().is_err());
    let updated = Package::new(
        "incognito".into(),
        "Updated".into(),
        b"\0asm\x01\0\0\0".to_vec(),
        Default::default(),
    )
    .unwrap();
    let updated = publisher::install_test_package(&source, updated).unwrap();
    let new_session = source.update_incognito_build(&private, &session, &updated).unwrap();
    assert_ne!(new_session.resolved_build_id, session.resolved_build_id);
    assert_eq!(new_session.id, session.id);
    assert!(source.update_incognito_build(&private, &session, &package).is_err());
    assert_eq!(private.session(&session.id).unwrap(), new_session);
    let updated_access =
        Access::session_version(source.account.id, &session.id, &new_session.resolved_build_id);
    assert_eq!(
        private.kv_read(&updated_access, address, b"item", 0, 32, None).unwrap().bytes,
        b"private"
    );
    // A warm identity verification still rejects a retained record with a different seed.
    let mut changed = private.local_session(&session.id).unwrap().unwrap();
    changed.seed[0] ^= 1;
    put(&private.metadata, format!("local-session/{}", session.id).as_bytes(), &changed).unwrap();
    assert!(matches!(private.session(&session.id), Err(Error::Corrupt(_))));
    let path = private.path.clone();
    drop(private);
    assert!(!path.exists());
    assert_eq!(
        second.kv_read(&other_access, address, b"item", 0, 32, None).unwrap().bytes,
        b"initial"
    );
}

#[test]
fn preparation_downloads_verified_missing_versions_and_cleans_failed_attempts() {
    use std::cell::Cell;
    struct Fetch<'a> {
        bytes: &'a [u8],
        cancel_after: Option<u64>,
        progress: Cell<u64>,
        fetches: Cell<usize>,
    }
    impl IncognitoPreparation for Fetch<'_> {
        fn progress(&self, _: Id, bytes: u64) -> Result<()> {
            let total = self.progress.get() + bytes;
            self.progress.set(total);
            if self.cancel_after.is_some_and(|limit| total > limit) {
                return Err(Error::System("cancelled".into()));
            }
            Ok(())
        }
        fn fetch_blob(&self, _: &Access, _: &BlobVersion, target: &mut fs::File) -> Result<()> {
            self.fetches.set(self.fetches.get() + 1);
            target.write_all(self.bytes).map_err(io)
        }
    }
    let profile = tempfile::tempdir().unwrap();
    let source = Arc::new(LocalStore::open(profile.path()).unwrap());
    let owner = Access::owner(source.account.id);
    let first = source.create_volume("First mount", true).unwrap().id;
    let database = source.create_database(&owner, first, "notes", EntryKind::KvDb {}).unwrap().id;
    let note = EntryAddress { volume: first, entry: database };
    source.kv_put(&owner, note, b"item", b"old").unwrap();
    let volume = source.create_volume("Files", true).unwrap().id;
    let entry = source.create_blob(&owner, volume, "file", b"before").unwrap().id;
    let address = EntryAddress { volume, entry };
    let version = source.blob_version(&owner, address, None).unwrap();
    source.acknowledge_blob_version(&owner, &version).unwrap();
    source.evict_blobs(0).unwrap();
    let source_index = source.db(volume, DatabaseId::Index).unwrap();
    let mut tx = source_index.begin_write(now_unix_secs()).unwrap();
    crate::store::volume_index::quarantine_backing(&mut tx.local_indexes(), entry).unwrap();
    tx.commit().unwrap();
    assert!(source.read_blob_version(&owner, &version).is_err());
    let private = open_run(&source);
    let bad = Fetch {
        bytes: b"wrong!",
        cancel_after: None,
        progress: Cell::new(0),
        fetches: Cell::new(0),
    };
    assert!(matches!(
        source.capture_incognito_mounts(&private, &[first, volume], &bad),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(bad.fetches.get(), 1);
    assert!(private.volume(first).is_err());
    assert!(private.volume(volume).is_err());
    source.kv_put(&owner, note, b"item", b"new").unwrap();
    let cancelled = Fetch {
        bytes: b"before",
        cancel_after: Some(1),
        progress: Cell::new(0),
        fetches: Cell::new(0),
    };
    assert!(matches!(
        source.capture_incognito_mounts(&private, &[volume], &cancelled),
        Err(Error::System(_))
    ));
    assert_eq!(fs::read_dir(private.path.join("staging/snapshots")).unwrap().count(), 0);
    assert!(!source.path.join("staging/snapshots").exists());
    assert!(!private.path.join(crate::paths::VOLUMES).join(volume.to_string()).exists());
    let good = Fetch {
        bytes: b"before",
        cancel_after: None,
        progress: Cell::new(0),
        fetches: Cell::new(0),
    };
    source.capture_incognito_mounts(&private, &[first, volume], &good).unwrap();
    assert_eq!(good.fetches.get(), 1);
    assert_eq!(private.kv_read(&owner, note, b"item", 0, 3, None).unwrap().bytes, b"new");
    let private_index = private.db(volume, DatabaseId::Index).unwrap();
    assert!(IndexSnapshot::new(private_index.begin_read().unwrap()).backing_ready(entry).unwrap());
    assert!(!IndexSnapshot::new(source_index.begin_read().unwrap()).backing_ready(entry).unwrap());
    private.write_blob(&owner, volume, entry, b"after").unwrap();
    assert_eq!(private.read_blob_version(&owner, &version).unwrap(), b"before");
    assert_eq!(private.read_blob_entry(&owner, volume, entry).unwrap(), b"after");
    assert!(source.read_blob_version(&owner, &version).is_err());
    assert_eq!(source.blob_version(&owner, address, None).unwrap(), version);
    assert!(!private.replication_supported(volume).unwrap());
    assert_ne!(replica_root(&private_index).unwrap(), replica_root(&source_index).unwrap());
}

#[test]
fn run_directory_accepts_profile_aliases_and_restart_reclaims_abandoned_data() {
    let profile = tempfile::tempdir().unwrap();
    let real = profile.path().join("profile");
    let alias = profile.path().join("alias");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let source = Arc::new(LocalStore::open(&alias).unwrap());
    crate::paths::private_directory(&source.path, "staging/incognito").unwrap();
    let owned = alias.join("staging/incognito").join(Id::generate().unwrap().to_string());
    fs::create_dir(&owned).unwrap();
    let private = source.open_incognito(&owned).unwrap();
    let path = private.path.clone();
    assert_eq!(owned.canonicalize().unwrap(), path);
    drop(private);
    assert!(!path.exists());
    let abandoned = alias.join("staging/incognito").join(Id::generate().unwrap().to_string());
    fs::create_dir(&abandoned).unwrap();
    fs::write(abandoned.join("abandoned"), b"partial capture").unwrap();
    let original = source.create_volume("Keep", true).unwrap();
    drop(source);
    let reopened = LocalStore::open(&alias).unwrap();
    assert!(!abandoned.exists());
    assert_eq!(reopened.volume(original.id).unwrap(), original);
}

#[test]
fn rebuild_uses_the_root_owners_current_build_provision() {
    let profiles = tempfile::tempdir().unwrap();
    let source = Arc::new(LocalStore::open(profiles.path().join("developer")).unwrap());
    let publisher = LocalStore::open(profiles.path().join("publisher")).unwrap();
    let owner = Access::owner(publisher.account.id);
    let root = publisher.create_volume("Shared root", true).unwrap().id;
    publisher.grant_volume(&owner, root, source.account.id, true).unwrap();
    let package = |name: &str| {
        let package = Package::new(
            "provision".into(),
            name.into(),
            b"\0asm\x01\0\0\0".to_vec(),
            Default::default(),
        )
        .unwrap();
        publisher::install_test_package(&source, package).unwrap()
    };
    let old = package("Initial");
    let build = old.id().unwrap();
    let selector = BuildSelector::Exact { build_id: build.clone() };
    let app = old.identity().unwrap().clone();
    publisher.provision_version(&owner, root, &build).unwrap();
    let sharing_app =
        crate::package::AppIdentity { publisher: publisher.account.id, app_id: "sharing".into() };
    let original = publisher.create_session(&sharing_app, selector.clone(), &build, root).unwrap();
    let channel = crate::release_channel::ReleaseChannel::Public;
    source
        .import_invitation_link(
            &publisher.invitation(&original.id, channel).unwrap(),
            &publisher.session_envelope(&original.id).unwrap(),
            channel,
        )
        .unwrap();
    crate::store::local::tests::sync_volume(&publisher, &source, root);
    let private = open_run(&source);
    let request = SessionCreation {
        app,
        selector,
        resolved_build_id: build,
        root_volume: root,
        user_volume: None,
        sync_shared: false,
    };
    let session = source.prepare_incognito(&private, request, &old, &[], &Resident).unwrap();
    let updated = package("Updated");
    assert!(source.update_incognito_build(&private, &session, &updated).is_err());
    assert_eq!(private.session(&session.id).unwrap(), session);
    let build = updated.id().unwrap();
    publisher.provision_version(&owner, root, &build).unwrap();
    crate::store::local::tests::sync_volume(&publisher, &source, root);
    let session = source.update_incognito_build(&private, &session, &updated).unwrap();
    let access = Access::session_version(source.account.id, &session.id, &build);
    assert!(private.entries(&access, root, None, 64).unwrap().entries.is_empty());
}

fn install_publisher_build(publisher: &LocalStore, recipient: &LocalStore, name: &str) -> Package {
    let package = Package::new(
        "world-test".into(),
        name.into(),
        b"\0asm\x01\0\0\0".to_vec(),
        Default::default(),
    )
    .unwrap();
    let package = publisher::install_test_package(publisher, package).unwrap();
    let now = now_unix_secs();
    let status = publisher.package_publisher_status(&package, now).unwrap();
    recipient.cache_publisher_status(status.claims.issuer, &status.to_bytes(), now).unwrap();
    let builds = recipient.path.join(crate::paths::BUILDS);
    fs::create_dir_all(&builds).unwrap();
    fs::write(builds.join(package.id().unwrap()), package.to_bytes().unwrap()).unwrap();
    package
}

fn share_publisher_world(
    publisher: &LocalStore,
    recipient: &LocalStore,
    package: &Package,
) -> SessionCreation {
    let app = package.identity().unwrap().clone();
    let build = package.id().unwrap();
    let selector = BuildSelector::Exact { build_id: build.clone() };
    let owner = Access::owner(publisher.account.id);
    let world = publisher.open_app_volume(&app, Role::Root).unwrap().id;
    publisher.grant_volume(&owner, world, recipient.account.id, true).unwrap();
    publisher.provision_version(&owner, world, &build).unwrap();
    let invitation = publisher.create_session(&app, selector.clone(), &build, world).unwrap();
    let channel = crate::release_channel::ReleaseChannel::Public;
    recipient
        .import_invitation_link(
            &publisher.invitation(&invitation.id, channel).unwrap(),
            &publisher.session_envelope(&invitation.id).unwrap(),
            channel,
        )
        .unwrap();
    crate::store::local::tests::sync_volume(publisher, recipient, world);
    SessionCreation {
        app,
        selector,
        resolved_build_id: build,
        root_volume: world,
        user_volume: None,
        sync_shared: true,
    }
}

fn check_world_and_local_scopes(store: &LocalStore, session: &Session, world_available: bool) {
    let access = Access::session_version(store.account.id, &session.id, &session.resolved_build_id);
    let world = session.root_volume;
    assert_eq!(store.open_automatic_volume(&session.id, Role::Root).is_ok(), world_available);
    assert_eq!(store.entries(&access, world, None, 8).is_ok(), world_available);
    store.admit_binding(&access, world).unwrap(); // session control
    #[cfg(all(not(target_os = "ios"), feature = "process"))]
    {
        store.admit_file_binding(&access, session, world).unwrap(); // retained File session control
        assert_eq!(store.file_binding_policy(&access, session, world).is_ok(), world_available);
    }
    for role in [Role::Session, Role::User] {
        let volume = store.open_automatic_volume(&session.id, role).unwrap().id;
        store.materialize_automatic_access(&access, volume).unwrap();
        let name = Id::generate().unwrap().to_string();
        let entry = store.create_blob(&access, volume, &name, b"created").unwrap().id;
        store.write_blob(&access, volume, entry, b"changed").unwrap();
        assert_eq!(store.read_blob_entry(&access, volume, entry).unwrap(), b"changed");
        #[cfg(all(not(target_os = "ios"), feature = "process"))]
        store.file_binding_policy(&access, session, volume).unwrap();
    }
}

#[test]
fn publisher_world_authority_leaves_ordinary_and_private_local_scopes_available() {
    let profiles = tempfile::tempdir().unwrap();
    let publisher = LocalStore::open(profiles.path().join("publisher")).unwrap();
    let source = Arc::new(LocalStore::open(profiles.path().join("developer")).unwrap());
    let package = install_publisher_build(&publisher, &source, "Initial");
    let request = share_publisher_world(&publisher, &source, &package);
    let world = request.root_volume;
    let ordinary = source.bind_automatic_session(request.clone(), None, Some(&package)).unwrap();
    check_world_and_local_scopes(&source, &ordinary, true);
    let private = open_run(&source);
    let session =
        source.prepare_incognito(&private, request.clone(), &package, &[], &Resident).unwrap();
    check_world_and_local_scopes(&private, &session, true);

    let owner = Access::owner(publisher.account.id);
    // Advertising the File root on the engine thread must not wait for a source writer.
    let gate = source.volume_operation(world).unwrap();
    let (ready, inspected) = std::sync::mpsc::sync_channel(1);
    let initial = std::thread::scope(|scope| {
        let writer = gate.lock_for_publication().unwrap();
        scope.spawn(|| ready.send(private.incognito_world_file_epoch(&session)).unwrap());
        let result = inspected.recv_timeout(std::time::Duration::from_secs(5));
        drop(writer);
        result.expect("World metadata available during source publication").unwrap()
    });
    let other = crate::identifier::encode(&[0x37; 32]);
    publisher.provision_version(&owner, world, &other).unwrap();
    crate::store::local::tests::sync_volume(&publisher, &source, world);
    assert_eq!(private.incognito_world_file_epoch(&session).unwrap(), initial);
    let original_file =
        Access::session_version(source.account.id, &session.id, &session.resolved_build_id)
            .with_personal_incarnation(world, initial);
    publisher.set_permissions(&owner, world, Acl::default()).unwrap();
    publisher.grant_volume(&owner, world, source.account.id, true).unwrap();
    crate::store::local::tests::sync_volume(&publisher, &source, world);
    assert_ne!(private.incognito_world_file_epoch(&session).unwrap(), initial);
    assert!(matches!(private.entries(&original_file, world, None, 8), Err(Error::AccessDenied(_))));

    let updated = install_publisher_build(&publisher, &source, "Unprovisioned");
    let build = updated.id().unwrap();
    source.select_development_build(&ordinary, &build).unwrap();
    let ordinary = source.session(&ordinary.id).unwrap();
    let session = source.update_incognito_build(&private, &session, &updated).unwrap();
    check_world_and_local_scopes(&source, &ordinary, false);
    check_world_and_local_scopes(&private, &session, false);

    let unprovisioned = private.incognito_world_file_epoch(&session).unwrap();
    publisher.provision_version(&owner, world, &build).unwrap();
    crate::store::local::tests::sync_volume(&publisher, &source, world);
    assert_ne!(private.incognito_world_file_epoch(&session).unwrap(), unprovisioned);
    check_world_and_local_scopes(&private, &session, true);
    let mut observed = None;
    private.refresh_incognito_authority(&mut observed).unwrap();
    let before = private.delivery_revision();
    publisher.revoke(&owner, world, source.account.id, "World revoked").unwrap();
    crate::store::local::tests::sync_volume(&publisher, &source, world);
    // The fixture merges directly. Record the same scoped notification as a received commit.
    source.changes.observed_database_changed(world, DatabaseId::Revocations);
    private.refresh_incognito_authority(&mut observed).unwrap();
    assert!(private.delivery_snapshot_revision(before, &[world]).1.is_some());
    assert!(private.delivery_snapshot_revision(before, &[session.replica_volume()]).1.is_none());
    check_world_and_local_scopes(&source, &ordinary, false);
    check_world_and_local_scopes(&private, &session, false);

    let later = open_run(&source);
    let session = source.prepare_incognito(&later, request, &package, &[], &Resident).unwrap();
    assert_eq!(later.incognito_world_file_epoch(&session).unwrap(), Id::from_bytes([0; 16]));
    check_world_and_local_scopes(&later, &session, false);
}
