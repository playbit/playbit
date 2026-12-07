#![allow(
    clippy::unwrap_used,
    reason = "Tests exercise isolated synthetic profiles and exact replay."
)]
use super::*;
use crate::package::{AppIdentity, AutomaticVolumeRole as Role};

struct Worlds {
    directory: tempfile::TempDir,
    owner: LocalStore,
    other: LocalStore,
    volume: Volume,
    scope: AppScope,
    access: Access,
    log: EntryId,
}

impl Worlds {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let owner = LocalStore::open(directory.path().join("owner")).unwrap();
        let mut other = LocalStore::open(directory.path().join("other")).unwrap();
        other.bind_authenticated_account(owner.account.id).unwrap();
        let build = crate::identifier::encode(&[29; 32]);
        let app = AppIdentity { publisher: owner.account.id, app_id: "grocery-list".into() };
        let id = app.volume_id(Role::Root, None, None, None).unwrap();
        let declaration = crate::package::VolumeInitializers::from_json(
            playbit_test_fixtures::WORLD_LIST_VOLUMES,
        )
        .unwrap();
        let declaration = declaration.for_role(Role::Root);
        let binding = automatic::AutomaticBinding {
            app: app.clone(),
            role: Role::Root,
            session: None,
            build: build.clone(),
        };
        for store in [&owner, &other] {
            store
                .save_recovery_state(&RecoveryState {
                    secret: [3; 16],
                    acknowledged: true,
                    revision: 1,
                    synchronized_digest: None,
                    pending: None,
                })
                .unwrap();
            store.initialize_automatic(id, &binding, &declaration).unwrap();
        }
        let scope = AppScope::World {
            app: app.clone(),
            build: build.clone(),
            initialization: declaration.fingerprint().unwrap(),
        };
        let session = other
            .create_session_binding(SessionCreation {
                app,
                root_volume: id,
                selector: BuildSelector::Exact { build_id: build.clone() },
                resolved_build_id: build.clone(),
                sync_shared: false,
                user_volume: None,
            })
            .unwrap();
        let access = Access::session_version(other.account.id, &session.id, build);
        let log = declaration.databases[0].id;
        owner
            .bloblog_put(&Access::owner(owner.account.id), id, log, &[b"canonical".to_vec()])
            .unwrap();
        let volume = owner.volume(id).unwrap();
        Self { directory, owner, other, volume, scope, access, log }
    }

    fn stage(&self) -> ReceivedVolume {
        use volume_index::namespace::{receipt, source::cut};
        let id = self.volume.id;
        let keys = self.owner.credentials(id).unwrap();
        let mut stage =
            self.other.prepare_world_recovery(&self.volume, &keys, &self.scope).unwrap();
        let index = self.owner.db(id, DatabaseId::Index).unwrap();
        merge_index_replica(self.directory.path(), &index, &stage.metadata, kvdb::Lww, |_| Ok(()))
            .unwrap();
        let accepted = cut::accepted(&index.begin_read().unwrap()).unwrap();
        receipt::retain_fixture(&stage.metadata, None, &accepted).unwrap();
        let page = self
            .owner
            .bloblog_get(&Access::owner(self.owner.account.id), id, self.log, None)
            .unwrap();
        stage.receive_log_page(self.log, &page).unwrap();
        stage.finish_database(DatabaseId::Entry(self.log)).unwrap();
        stage.authority_qualified = true;
        stage
    }

    fn adopt(&self, stage: ReceivedVolume) -> Result<()> {
        self.other.adopt_world_recovery(
            &self.volume,
            &self.owner.credentials(self.volume.id)?,
            &self.scope,
            stage,
            || true,
        )
    }
}

#[test]
fn replay_world_install_after_interruption_preserves_pending_session_and_reconciles_backings() {
    let worlds = Worlds::new();
    let keys = worlds.owner.credentials(worlds.volume.id).unwrap();
    // An older client could stage these records locally when AP had never
    // received the provisional session. The local tree survives the upgrade.
    let mut staged = Vec::new();
    while let Some(record) = worlds.other.pending_account_record(staged.last().copied()).unwrap() {
        worlds.other.stage_account_record(&record).unwrap().unwrap();
        staged.push(record.key);
    }
    assert_eq!(staged.len(), 2, "provisional World and session");
    let original =
        worlds.other.stored_session(worlds.access.session_id().unwrap()).unwrap().invitation;
    let channel = crate::release_channel::ReleaseChannel::Public;
    let link = original.link(channel);
    worlds.other.preview_invitation(&link, channel).unwrap();
    worlds.other.pause_invitation(&original.session.id, true).unwrap();
    let original_op = worlds
        .other
        .pending_operations()
        .unwrap()
        .into_iter()
        .find(|p| matches!(p.operation, PendingKind::RegisterSession { .. }))
        .unwrap();
    let other_volume = worlds.other.create_volume("Unrelated", true).unwrap();
    let unrelated = worlds.other.credentials(other_volume.id).unwrap();
    let pinned = worlds.other.db(worlds.volume.id, DatabaseId::Index).unwrap();
    assert!(matches!(worlds.adopt(worlds.stage()), Err(Error::LocalContention(_))));
    assert_eq!(
        worlds.other.credentials(worlds.volume.id).unwrap(),
        *original.replica_credentials().unwrap()
    );
    drop(pinned);
    let epoch = worlds.other.volume_operation(worlds.volume.id).unwrap().write_epoch.clone();
    let predecessor = epoch.snapshot().unwrap();
    STOP_AFTER_RETIRING.set(true);
    assert!(
        matches!(worlds.adopt(worlds.stage()), Err(Error::System(message)) if message == "interrupted World recovery")
    );
    assert!(epoch.snapshot().unwrap() > predecessor);
    drop(worlds.other);
    let restored = LocalStore::open(worlds.directory.path().join("other")).unwrap();
    assert_eq!(restored.credentials(worlds.volume.id).unwrap(), keys);
    restored.reconcile_account_records().unwrap();
    let tree = restored.account_replica().unwrap();
    let mut cursor = None;
    let mut corrected_count = 0;
    while let Some(record) = restored.pending_account_record(cursor).unwrap() {
        cursor = Some(record.key);
        if staged.contains(&record.key) {
            let snapshot = tree.begin_read().unwrap();
            let (clock, value) = snapshot.get_with_clock(&record.key).unwrap().unwrap();
            assert_eq!((clock, value.as_ref()), (record.clock, record.ciphertext.as_slice()));
            corrected_count += 1;
        }
    }
    assert_eq!(corrected_count, staged.len());
    assert_eq!(restored.credentials(other_volume.id).unwrap(), unrelated);
    let corrected =
        restored.stored_session(worlds.access.session_id().unwrap()).unwrap().invitation;
    assert_eq!(corrected.seed, original.seed);
    assert_eq!(corrected.session, original.session);
    let corrected_op = restored
        .pending_operations()
        .unwrap()
        .into_iter()
        .find(|p| matches!(p.operation, PendingKind::RegisterSession { .. }))
        .unwrap();
    let PendingKind::RegisterSession { envelope, .. } = original_op.operation else {
        unreachable!()
    };
    assert_eq!(restored.original_world_registration(&corrected_op).unwrap(), Some(envelope));
    assert!(matches!(
        restored.invitation(&corrected.session.id, channel),
        Err(Error::InvalidInput(Error::PENDING_WORLD_LINK))
    ));
    assert!(restored.retained_invitation(&corrected.session.id, channel).unwrap().is_none());
    restored.acknowledge_pending(&corrected_op).unwrap();
    assert!(restored.original_world_registration(&corrected_op).unwrap().is_none());
    assert!(restored.pending_invitation_paused(&corrected.session.id).unwrap());
    restored.preview_invitation(&link, channel).unwrap();
    assert_eq!(restored.import_invitation(&corrected.session.id).unwrap(), corrected.session);
    assert_eq!(
        restored
            .invitation(&corrected.session.id, crate::release_channel::ReleaseChannel::Public)
            .unwrap(),
        corrected.link(crate::release_channel::ReleaseChannel::Public),
    );
    assert_eq!(
        restored.resolve_entry(&worlds.access, worlds.volume.id, "docdb").unwrap().id,
        worlds.log
    );
    let entries =
        restored.bloblog_get(&worlds.access, worlds.volume.id, worlds.log, None).unwrap().entries;
    assert_eq!(
        entries.iter().map(|entry| entry.data.as_slice()).collect::<Vec<_>>(),
        [b"canonical".as_slice()]
    );
}

#[cfg(feature = "connected-engine")]
#[test]
fn corrected_vault_for_a_retained_session_requires_owner_capture_before_import() {
    let worlds = Worlds::new();
    let store = &worlds.other;
    let id = worlds.access.session_id().unwrap();
    let mut invitation = store.stored_session(id).unwrap().invitation;
    let canonical = worlds.owner.credentials(worlds.volume.id).unwrap();
    invitation.root_credentials = Some(canonical.clone());
    let catalog =
        recovery_catalog::RecoveryCatalog::invitation(store.account.id, invitation.clone())
            .unwrap()
            .with_scope(worlds.scope.clone());
    let missing_scope = encode(&catalog).unwrap();
    assert!(store.recovered_worlds(&missing_scope).is_err());
    let catalog = catalog.with_scope(store.session_scopes(id).unwrap().unwrap());
    let vault = encode(&catalog).unwrap();
    assert!(store.import_recovery_catalog(&vault, || true).is_err());
    let candidates = store.recovered_worlds(&vault).unwrap();
    let [candidate] = candidates.as_slice() else { panic!("expected one owner capture") };
    assert_eq!(candidate.volume.id, worlds.volume.id);
    assert_eq!(candidate.credentials, canonical);
    worlds.adopt(worlds.stage()).unwrap();
    assert!(store.import_recovery_catalog(&vault, || true).unwrap().is_some());
    assert_eq!(store.stored_session(id).unwrap().invitation, invitation);
}

#[test]
fn world_recovery_keeps_local_edits_and_refuses_unqualified_captures() {
    let worlds = Worlds::new();
    let mut stage = worlds.stage();
    stage.authority_qualified = false;
    assert!(matches!(worlds.adopt(stage), Err(Error::AccessDenied(_))));
    let previous = worlds.other.credentials(worlds.volume.id).unwrap();
    let stage = worlds.stage();
    worlds
        .other
        .bloblog_put(&worlds.access, worlds.volume.id, worlds.log, &[b"retained".to_vec()])
        .unwrap();
    assert!(matches!(worlds.adopt(stage), Err(Error::AccessDenied(_))));
    assert!(matches!(
        worlds.other.prepare_world_recovery(
            &worlds.volume,
            &worlds.owner.credentials(worlds.volume.id).unwrap(),
            &worlds.scope,
        ),
        Err(Error::AccessDenied(_))
    ));
    assert_eq!(worlds.other.credentials(worlds.volume.id).unwrap(), previous);
    assert_eq!(
        worlds
            .other
            .bloblog_get(&worlds.access, worlds.volume.id, worlds.log, None)
            .unwrap()
            .entries[0]
            .data,
        b"retained"
    );
}

#[test]
fn recovering_a_world_leaves_its_peer_only_database_unready_until_peer_delivery() {
    use crate::store::object_contract::{Grant, Principal, Subject};
    use crate::store::volume_index::{EntryAddress, EntryKind};
    let worlds = Worlds::new();
    let volume = worlds.volume.id;
    let owner = Access::owner(worlds.volume.owner);
    let entry =
        worlds.owner.create_database(&owner, volume, "private", EntryKind::KvDb {}).unwrap();
    let address = EntryAddress { volume, entry: entry.id };
    worlds.owner.kv_put(&owner, address, b"key", b"peer contents").unwrap();
    let permissions = EntryAcl::Replace(Acl {
        grants: vec![Grant {
            subject: Subject::Principal(Principal::Human(owner.account)),
            permissions: vec![Permission::Read],
        }],
    });
    worlds.owner.set_entry_permissions(&owner, volume, entry.id, permissions).unwrap();
    // The AP capture carries both headers and only the hosted seed's backing.
    worlds.adopt(worlds.stage()).unwrap();
    let entry = worlds.other.resolve_entry(&owner, volume, "private").unwrap();
    assert_eq!(entry.id, address.entry);
    let details = worlds.other.entry_details(&owner, volume, entry.id).unwrap();
    assert!(details.readable && !details.backing_ready);
    assert!(
        !worlds
            .other
            .path
            .join(crate::paths::VOLUMES)
            .join(volume.to_string())
            .join(DatabaseId::Entry(entry.id).file_name())
            .exists()
    );
    let peer = crate::store::local::tests::received::receive(&worlds.owner, &worlds.other, volume);
    worlds.other.adopt_received_volume(&worlds.access, &peer).unwrap();
    assert!(worlds.other.entry_details(&owner, volume, entry.id).unwrap().backing_ready);
    assert_eq!(
        worlds.other.kv_read(&owner, address, b"key", 0, 64, None).unwrap().bytes,
        b"peer contents"
    );
}

#[test]
fn backup_replaces_only_proven_world_keys_and_preserves_other_devices_capabilities() {
    use serde_json::Value;
    let worlds = Worlds::new();
    let store = &worlds.other;
    let stale = store.recovery_catalog().unwrap();
    assert!(!store.has_superseded_recovery_credentials().unwrap());
    worlds.adopt(worlds.stage()).unwrap();
    drop(worlds.other);
    let store = LocalStore::open(worlds.directory.path().join("other")).unwrap();
    let corrected = store.normalize_recovery_backup(&stale).unwrap().unwrap();
    assert!(corrected == store.recovery_catalog().unwrap());
    assert!(store.normalize_recovery_backup(&corrected).unwrap().is_none());
    assert!(store.import_recovery_catalog(&stale, || true).is_err());
    let mut wrong: Value = serde_json::from_slice(&stale).unwrap();
    let fake = serde_json::to_value([23u8; 32]).unwrap();
    wrong["volumes"][0]["credentials"]["database_key"] = fake.clone();
    wrong["invitations"][0]["root_credentials"]["database_key"] = fake;
    assert!(store.normalize_recovery_backup(&encode(&wrong).unwrap()).is_err());

    let mut wrong: Value = serde_json::from_slice(&stale).unwrap();
    wrong["scopes"].as_array_mut().unwrap().retain(|scope| scope["kind"] != "session");
    assert!(store.normalize_recovery_backup(&encode(&wrong).unwrap()).is_err());
    let mut wrong: Value = serde_json::from_slice(&stale).unwrap();
    let authority = &mut wrong["invitations"][0]["session"]["update_authority"];
    *authority = if *authority == "creator" { "app" } else { "creator" }.into();
    assert!(store.normalize_recovery_backup(&encode(&wrong).unwrap()).is_err());

    worlds.owner.create_volume("Only latest", true).unwrap();
    let latest = worlds.owner.recovery_catalog().unwrap();
    let from_pending = worlds.owner.create_volume("Only pending", true).unwrap();
    let mut pending: Value = serde_json::from_slice(&corrected).unwrap();
    let other: Value = serde_json::from_slice(&worlds.owner.recovery_catalog().unwrap()).unwrap();
    let only = other["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["volume"]["id"] == serde_json::json!(from_pending.id))
        .unwrap();
    pending["volumes"].as_array_mut().unwrap().push(only.clone());
    store.create_volume("Only local", true).unwrap();
    let merged = store
        .merge_recovery_catalog_with_pending(Some(&latest), &encode(&pending).unwrap())
        .unwrap();
    let value: Value = serde_json::from_slice(&merged).unwrap();
    let names: Vec<_> = value["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["volume"]["name"].as_str().unwrap())
        .collect();
    for expected in ["Only pending", "Only latest", "Only local"] {
        assert!(names.contains(&expected));
    }
    store.delete_volume(worlds.volume.id).unwrap();
    assert!(store.has_superseded_recovery_credentials().unwrap());
    let cleaned = store.normalize_recovery_backup(&stale).unwrap().unwrap();
    let clean: Value = serde_json::from_slice(&cleaned).unwrap();
    for key in ["volumes", "invitations"] {
        assert!(clean[key].as_array().unwrap().is_empty());
    }
    assert!(clean.get("scopes").is_none());
    assert!(store.normalize_recovery_backup(&cleaned).unwrap().is_none());
    // A lost receipt may leave different former keys in the pending upload
    // and in AP's current vault. The tombstone retires both before comparison.
    let merged = store.merge_recovery_catalog_with_pending(Some(&latest), &stale).unwrap();
    let clean: Value = serde_json::from_slice(&merged).unwrap();
    assert_eq!(clean["volumes"].as_array().unwrap().len(), 2);
    assert!(
        clean["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["volume"]["id"] != serde_json::json!(worlds.volume.id))
    );
    assert!(clean["invitations"].as_array().unwrap().is_empty());
    assert!(clean.get("scopes").is_none());
}

#[test]
fn canceling_or_refusing_world_credentials_preserves_profile_compatibility() {
    let worlds = Worlds::new();
    let previous = worlds.other.credentials(worlds.volume.id).unwrap();
    let operations = worlds.other.pending_operations().unwrap();
    let profile_format = || {
        let header = fs::read(worlds.other.path.join(profile_format::FILE)).unwrap();
        let metadata = worlds.other.metadata.begin_read().unwrap();
        let descriptor = metadata.get(profile::format::KEY).unwrap().unwrap().to_vec();
        (header, descriptor)
    };
    let original_format = profile_format();
    let canceled = worlds.other.adopt_world_recovery(
        &worlds.volume,
        &worlds.owner.credentials(worlds.volume.id).unwrap(),
        &worlds.scope,
        worlds.stage(),
        || false,
    );
    assert!(matches!(canceled, Err(Error::System(reason)) if reason == "World recovery canceled"));
    assert_eq!(profile_format(), original_format);
    assert!(worlds.other.credentials(worlds.volume.id).unwrap() == previous);
    assert_eq!(worlds.other.pending_operations().unwrap(), operations);
    assert!(!worlds.other.metadata.begin_read().unwrap().has(INSTALL).unwrap());

    let session = worlds.other.session(worlds.access.session_id().unwrap()).unwrap();
    assert!(worlds.other.record_session_denial(&session, "revoked").unwrap());
    assert!(matches!(
        worlds.adopt(worlds.stage()),
        Err(Error::AccessDenied(
            "World session credential recovery requires its original owner binding"
        ))
    ));
    assert_eq!(profile_format(), original_format);
    assert!(worlds.other.credentials(worlds.volume.id).unwrap() == previous);
    assert_eq!(worlds.other.pending_operations().unwrap(), operations);
    assert!(!worlds.other.metadata.begin_read().unwrap().has(INSTALL).unwrap());
}

#[test]
fn retry_interrupted_world_install_while_open_preserves_the_later_session_state() {
    let worlds = Worlds::new();
    worlds
        .owner
        .label_volume(&Access::owner(worlds.volume.owner), worlds.volume.id, "Renamed by publisher")
        .unwrap();
    let names = worlds.other.volume_names_generation();
    STOP_AFTER_RETIRING.set(true);
    assert!(matches!(worlds.adopt(worlds.stage()), Err(Error::System(_))));
    std::thread::scope(|scope| {
        let first = scope.spawn(|| worlds.other.resume_world_recovery());
        worlds.other.resume_world_recovery().unwrap();
        first.join().unwrap().unwrap();
    });
    let keys = worlds.owner.credentials(worlds.volume.id).unwrap();
    assert_eq!(worlds.other.volume(worlds.volume.id).unwrap().name, "Renamed by publisher");
    assert_eq!(worlds.other.volume_names_generation(), names + 1);
    assert_eq!(worlds.other.credentials(worlds.volume.id).unwrap(), keys);
    let session = worlds.access.session_id().unwrap();
    let operation = worlds.other.pending_operations().unwrap().into_iter().find(|op| {
        matches!(&op.operation, PendingKind::RegisterSession { session: registered, .. } if registered.id == session)
    }).unwrap();
    worlds.other.acknowledge_pending(&operation).unwrap();
    worlds.other.resume_world_recovery().unwrap();
    assert!(
        worlds.other.invitation(session, crate::release_channel::ReleaseChannel::Public).is_ok()
    );
}

#[test]
fn original_world_link_is_retired_only_for_the_confirmed_immutable_envelope() {
    let channel = crate::release_channel::ReleaseChannel::Public;
    for acknowledged_before_repair in [true, false] {
        let worlds = Worlds::new();
        let store = &worlds.other;
        let session = worlds.access.session_id().unwrap();
        let seed = store.session_seed(session).unwrap();
        assert!(store.invitation(session, channel).is_ok());
        let pending = || {
            store.pending_operations().unwrap().into_iter().find(|row| {
            matches!(&row.operation, PendingKind::RegisterSession { session: registered, .. } if registered.id == session)
        }).unwrap()
        };
        if acknowledged_before_repair {
            store.acknowledge_pending(&pending()).unwrap();
        }
        worlds.adopt(worlds.stage()).unwrap();
        if !acknowledged_before_repair {
            let registration = pending();
            let evidence = store.original_world_registration(&registration).unwrap().unwrap();
            assert!(store.finish_pending_registration(&registration, Some(b"unrelated")).is_err());
            assert!(matches!(
                store.invitation(session, channel),
                Err(Error::InvalidInput(Error::PENDING_WORLD_LINK))
            ));
            assert!(store.retained_invitation(session, channel).unwrap().is_none());
            store.finish_pending_registration(&registration, Some(&evidence)).unwrap();
        }
        drop(worlds.other);
        let reopened = LocalStore::open(worlds.directory.path().join("other")).unwrap();
        assert!(
            matches!(reopened.invitation(session, channel), Err(Error::InvalidInput(message)) if message.contains("Start a new session"))
        );
        assert_eq!(reopened.retained_invitation(session, channel).unwrap(), None);
        assert_eq!(reopened.session_seed(session).unwrap(), seed);
    }
}

#[cfg(feature = "app-host")]
#[test]
fn a_stale_link_does_not_prevent_opening_or_reading_an_embedded_guest_frame() {
    use crate::engine::{Engine, Request as EngineRequest};
    use crate::ui::embedded::{EmbeddedOwner, Reply, Request};
    let directory = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(directory.path()).unwrap();
    let root = engine.services.store.create_volume("Local", false).unwrap();
    let session = engine.create_session(crate::engine::tests::button_package(), root.id).unwrap();
    // Start with the exact marker that qualified World recovery committed.
    let mut tx = engine.services.store.metadata.begin_write(now_unix_secs()).unwrap();
    tx.put(WorldLink::key(&session.id).as_bytes(), &encode(&WorldLink::Stale).unwrap()).unwrap();
    tx.commit().unwrap();
    let error = engine
        .dispatch_reply(EngineRequest::Invitation { session: session.id.clone() })
        .unwrap_err();
    assert!(error.to_string().contains("Start a new session to share this World"));
    let mut owner = EmbeddedOwner::new();
    owner.submit(1, Request::Open { session: session.id.clone() }).unwrap();
    let Reply::Opened { instance, .. } =
        owner.advance(&mut engine, false, true, true).response.unwrap().1.unwrap()
    else {
        panic!("expected an open guest")
    };
    owner.submit(2, Request::Frame { instance }).unwrap();
    let Reply::Frame(frame) =
        owner.advance(&mut engine, false, true, true).response.unwrap().1.unwrap()
    else {
        panic!("expected a guest frame")
    };
    assert_eq!(frame.session, session);
    assert!(frame.invitation.is_none());
    assert!(!frame.view.is_empty());
}
