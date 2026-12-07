//! Reopen old PBR sources alongside current volume entries without rewriting either store.
#![allow(clippy::unwrap_used, reason = "Tests exercise a fixed pre-removal format fixture.")]
use super::*;
use crate::store::{
    DatabaseId, EntryId,
    volume_index::{self, DatabaseProtocol, EntryAddress, EntryChange, EntryKind},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};

#[test]
fn former_object_database_reads_and_replicates_but_refuses_raw_edits() {
    let fixture: serde_json::Value =
        serde_json::from_slice(include_bytes!("../../../tests/fixtures/retired-object-entry.json"))
            .unwrap();
    let bytes = |field: &str| STANDARD.decode(fixture[field].as_str().unwrap()).unwrap();
    let entry = EntryId::parse(fixture["entry"].as_str().unwrap()).unwrap();
    let birth = bytes("birth");
    let fact = bytes("type_fact");
    let history = bytes("schema_history");
    let value = bytes("value");
    let key = bytes("key");
    // This is the record an older writer emits when it retires the fixture object.
    let retired_key = format!("retired/{}", Id::from_bytes([1; 16]));
    let read_only = |result: Result<()>| {
        assert!(matches!(result, Err(Error::Unsupported("former object databases are read-only"))));
    };
    let mut fact_key = vec![3, 9];
    fact_key.extend_from_slice(entry.as_bytes());
    fact_key.extend_from_slice(&[0x84; 16]);
    let revision = EntryId::from_bytes([0x85; 15]).unwrap();
    let mut history_key = vec![3, 3];
    history_key.extend_from_slice(entry.as_bytes());
    history_key.extend_from_slice(revision.as_bytes());
    let birth_clock = fixture["birth_clock"].as_u64().unwrap();
    let value_clock = kvdb::Clock::from_u64(fixture["value_clock"].as_u64().unwrap());
    let (dir, store, _peer_dir, peer, volume, owner, _) = tests::received::pair();
    let volume = volume.id;
    let sibling = store.create_database(&owner, volume, "other", EntryKind::KvDb {}).unwrap().id;
    let address = EntryAddress { volume, entry };
    let other = EntryAddress { volume, entry: sibling };
    store.kv_put(&owner, other, b"neighbor", b"retained").unwrap();
    {
        let db = store.entry_backing(volume, entry, true).unwrap();
        let mut backing = db.begin_write(now_unix_secs()).unwrap();
        backing.put_with_clock(&key, &value, value_clock).unwrap();
        backing.commit().unwrap();
        let index = store.db(volume, DatabaseId::Index).unwrap();
        let mut tx = index.begin_write(now_unix_secs()).unwrap();
        tx.put_with_clock(
            &volume_index::entry_key(entry),
            &birth,
            kvdb::Clock::from_u64(birth_clock),
        )
        .unwrap();
        let next = kvdb::Clock::from_u64(birth_clock + 1);
        tx.put_with_clock(&fact_key, &fact, next).unwrap();
        tx.put_with_clock(&history_key, &history, next).unwrap();
        volume_index::repair(&mut tx.local_indexes(), &[entry]).unwrap();
        volume_index::namespace::source::cut::retain_accepted(&mut tx.local_indexes()).unwrap();
        volume_index::mark_backing_ready(&mut tx, entry).unwrap();
        tx.commit().unwrap();
    }
    drop(store);
    let reader = Access::owner(Id::from_bytes([1; 16]));
    let denied = Access::owner(Id::from_bytes([23; 16]));
    for pass in 0..2 {
        let store = LocalStore::open(dir.path()).unwrap();
        let entry_info = store.entry_details(&reader, volume, entry).unwrap();
        assert_eq!(entry_info.entry.id, entry);
        assert_eq!(entry_info.entry.info.kind, EntryKind::KvDb {});
        assert_eq!(entry_info.entry.info.protocol, Some(DatabaseProtocol::Kvdb));
        assert!(entry_info.readable && entry_info.writable && entry_info.kv_read_only);
        let original = store.kv_read(&reader, address, &key, 0, 4096, None).unwrap();
        assert_eq!(original.bytes, value);
        let listed = store.kv_keys(&reader, address, None, None, 64).unwrap();
        assert!(listed.keys.iter().any(|item| item.bytes == key));
        read_only(store.kv_put(&reader, address, &key, b"replacement"));
        read_only(store.kv_insert(&reader, address, b"new", b"insert"));
        read_only(store.kv_delete(&reader, address, &key));
        assert!(matches!(
            store.kv_rename(&reader, address, &key, b"renamed", original.root, &value),
            Err(Error::Unsupported("former object databases are read-only"))
        ));
        assert_eq!(
            store.kv_read(&reader, address, &key, 0, 4096, None).unwrap().root,
            original.root,
        );
        assert!(store.kv_read(&denied, address, &key, 0, 4096, None).is_err());
        assert!(store.kv_put(&denied, address, b"new", b"denied").is_err());
        assert_eq!(
            store.kv_read(&owner, other, b"neighbor", 0, 64, None).unwrap().bytes,
            b"retained"
        );
        let index = store.db(volume, DatabaseId::Index).unwrap();
        let snapshot = volume_index::IndexSnapshot::new(index.begin_read().unwrap());
        let old = snapshot.revision(entry, revision).unwrap();
        assert_eq!(old.creation.as_slice(), bytes("creation_digest"));
        assert_eq!(old.change, EntryChange::LegacySchema {});
        let tx = index.begin_read().unwrap();
        for (key, data) in [
            (volume_index::entry_key(entry).as_slice(), &birth),
            (&fact_key, &fact),
            (&history_key, &history),
        ] {
            assert_eq!(tx.get(key).unwrap().unwrap().as_ref(), data.as_slice());
        }
        if pass == 0 {
            let mut redefined_type = fact_key.clone();
            // The birth declares this type as Todo. The retained fact names Archive.
            redefined_type[17..].copy_from_slice(&[1; 16]);
            let mut pending = index.begin_write(now_unix_secs()).unwrap();
            pending.put(&redefined_type, &fact).unwrap();
            assert!(matches!(
                volume_index::repair(&mut pending.local_indexes(), &[entry]),
                Err(Error::AccessDenied("established type meaning changed"))
            ));
            drop(pending);
            assert!(index.begin_read().unwrap().get(&redefined_type).unwrap().is_none());

            let replica = DatabaseId::Entry(entry);
            let stage = tests::received::receive(&store, &peer, volume);
            peer.adopt_received_volume(&reader, &stage).unwrap();
            assert_eq!(peer.kv_read(&reader, address, &key, 0, 4096, None).unwrap().bytes, value);
            let origin = store.entry_backing(volume, entry, false).unwrap();
            let mut update = origin
                .begin_write_with_delta(now_unix_secs(), crate::store::MAX_REPLICA_DELTA_BYTES)
                .unwrap();
            update.put(retired_key.as_bytes(), &[1]).unwrap();
            let kvdb::sync::CommittedDelta::Bytes(delta) = update.commit_with_delta().unwrap()
            else {
                panic!("expected a bounded legacy update");
            };
            assert!(peer.merge_received_delta(&denied, volume, replica, &delta).is_err());
            assert_eq!(
                peer.merge_received_delta(&reader, volume, replica, &delta).unwrap().applied,
                1
            );
            assert_eq!(
                peer.kv_read(&reader, address, retired_key.as_bytes(), 0, 64, None).unwrap().bytes,
                [1]
            );
            assert_eq!(
                peer.replica_root(volume, replica).unwrap(),
                store.replica_root(volume, replica).unwrap()
            );
            let index = peer.db(volume, DatabaseId::Index).unwrap();
            let tx = index.begin_read().unwrap();
            let (clock, raw) = tx.get_with_clock(&volume_index::entry_key(entry)).unwrap().unwrap();
            assert_eq!(clock.as_u64(), birth_clock);
            assert_eq!(raw.as_ref(), birth.as_slice());
            drop(raw);
            let snapshot = volume_index::IndexSnapshot::new(tx);
            assert_eq!(snapshot.revision(entry, revision).unwrap(), old);
        } else {
            assert_eq!(
                store.kv_read(&reader, address, retired_key.as_bytes(), 0, 64, None).unwrap().bytes,
                [1]
            );
        }
    }
}
