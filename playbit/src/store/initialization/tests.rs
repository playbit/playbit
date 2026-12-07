#![allow(clippy::unwrap_used, reason = "Tests assert fixture setup and expected outcomes.")]
use super::*;
use kvdb::{CreateOptions, storage::mem::MemStorage};
const OWNER: Id = Id::from_bytes([9; 16]);

fn declaration() -> RootInitialization {
    crate::package::VolumeInitializers::from_json(include_bytes!(
        "../../../../guests/scorekeeper/playbit-volumes.json"
    ))
    .unwrap()
    .for_role(crate::package::AutomaticVolumeRole::Session)
}
fn database() -> Db<MemStorage> {
    Db::create(MemStorage::new(), &CreateOptions::syncable([7; 32], 1)).unwrap()
}
#[test]
fn initializer_never_overwrites_an_existing_backing() {
    let entry = declaration().databases.remove(0);
    let database = database();
    entry.prepare_backing(&database, OWNER, 1).unwrap();
    let mut tx = database.begin_write(2).unwrap();
    tx.put(b"existing", b"keep").unwrap();
    tx.commit().unwrap();
    let hash = database.begin_read().unwrap().root_hash().unwrap();
    assert!(matches!(entry.prepare_backing(&database, OWNER, 2), Err(Error::AlreadyExists(_))));
    assert_eq!(database.begin_read().unwrap().root_hash().unwrap(), hash);
}

#[test]
fn declaration_rejects_duplicate_ids_names_and_unbounded_content() {
    let mut root = declaration();
    let entry = root.databases[0].clone();
    root.databases.push(entry);
    assert!(matches!(root.fingerprint(), Err(Error::InvalidInput(_))));
    root.databases[1].id = EntryId::from_bytes([12; 15]).unwrap();
    assert!(matches!(root.fingerprint(), Err(Error::InvalidInput(_))));
    root.databases[1].name = "other".into();
    root.fingerprint().unwrap();
    assert!(matches!(
        RootInitialization::from_json(&vec![b' '; MAX_ROOT_INITIALIZATION_BYTES + 1]),
        Err(Error::LimitExceeded)
    ));
}

#[test]
fn independent_blob_seeds_share_entry_identity_name_and_size_bounds() {
    let mut root = declaration();
    let blob = InitialBlob {
        id: root.databases[0].id,
        name: "note.txt".into(),
        bytes: b"Independent seed".to_vec(),
    };
    root.blobs.push(blob);
    assert!(matches!(root.fingerprint(), Err(Error::InvalidInput(_))));
    root.blobs[0].id = EntryId::from_bytes([31; 15]).unwrap();
    root.blobs[0].name = root.databases[0].name.clone();
    assert!(matches!(root.fingerprint(), Err(Error::InvalidInput(_))));
    root.blobs[0].name = "note.txt".into();
    root.fingerprint().unwrap();
    root.blobs[0].bytes = vec![0; MAX_ROOT_INITIALIZATION_BYTES];
    assert!(matches!(root.fingerprint(), Err(Error::LimitExceeded)));
}

#[test]
fn prepared_backing_receipt_binds_seed_owner_and_source_root() {
    let entry = declaration().databases.remove(0);
    let database = database();
    assert!(!entry.backing_prepared(&database, OWNER).unwrap());
    entry.prepare_backing(&database, OWNER, 1).unwrap();
    assert!(entry.backing_prepared(&database, OWNER).unwrap());
    assert!(entry.backing_prepared(&database, Id::from_bytes([8; 16])).is_err());
    let mut changed = entry.clone();
    changed.name = "other".into();
    assert!(changed.backing_prepared(&database, OWNER).is_err());
    let mut tx = database.begin_write(2).unwrap();
    tx.put(b"unexpected", b"changed after preparation").unwrap();
    tx.commit().unwrap();
    assert!(entry.backing_prepared(&database, OWNER).is_err());
}
