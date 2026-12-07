#![allow(clippy::unwrap_used, reason = "Tests assert successful header fixtures.")]
use super::*;
use crate::store::volume_index::tests::write_large_birth;
use kvdb::{CreateOptions, Db, storage::mem::MemStorage};

const WALL: u64 = kvdb::clock::EPOCH_UNIX_SECS + 1000;

fn id(number: u64) -> EntryId {
    let mut bytes = [0; 15];
    bytes[7..].copy_from_slice(&number.to_be_bytes());
    EntryId::from_bytes(bytes).unwrap()
}

fn database() -> Db<MemStorage> {
    Db::create(MemStorage::new(), &CreateOptions::syncable([7; 32], 0)).unwrap()
}

fn birth(number: u64, kind: EntryKind) -> EntryInfo {
    EntryInfo {
        namespace: Default::default(),
        origin: crate::store::volume_index::namespace::Origin {
            installation: crate::store::Id::from_bytes([42; 16]),
            label: None,
        },
        initial_permissions: EntryAcl::Inherit,
        created_revision: id(1000 + number),
        name: format!("entries-{number:04}"),
        protocol: (!matches!(kind, EntryKind::Blob { .. })).then_some(DatabaseProtocol::Kvdb),
        kind,
    }
}

#[test]
fn identity_pages_keep_every_birth_and_pinned_retirement_with_exclusive_cursors() {
    let database = database();
    let mut tx = database.begin_write(WALL).unwrap();
    for number in 1..=130 {
        let mut birth = birth(number, EntryKind::KvDb {});
        if number == 8 {
            birth.protocol = Some(DatabaseProtocol::BlobLog);
        }
        create(&mut tx, id(number), &birth).unwrap();
    }
    // Delayed facts with no birth must never become catalog identities.
    tx.put(&meta_key(NAME, id(999)), b"pending").unwrap();
    tx.commit().unwrap();
    let pinned = IndexSnapshot::new(database.begin_read().unwrap());
    let mut tx = database.begin_write(WALL + 1).unwrap();
    retire(
        &mut tx,
        id(3),
        id(3000),
        &namespace::Origin { installation: Id::from_bytes([42; 16]), label: None },
    )
    .unwrap();
    tx.commit().unwrap();
    let mut tx = database.begin_write(WALL + 2).unwrap();
    create(&mut tx, id(131), &birth(131, EntryKind::KvDb {})).unwrap();
    tx.commit().unwrap();
    for limit in [1, 32, 64] {
        let mut after = None;
        let mut observed = Vec::new();
        loop {
            let page = pinned.headers(after, limit).unwrap();
            assert!(page.entries.len() <= limit);
            assert!(page.entries.iter().all(|header| !header.deleted));
            observed.extend(page.entries.iter().map(|header| header.id));
            let Some(next) = page.next else { break };
            assert_eq!(Some(next), observed.last().copied());
            after = Some(next);
        }
        assert_eq!(observed, (1..=130).map(id).collect::<Vec<_>>());
    }
    assert_eq!(pinned.header(id(8)).unwrap().protocol, Some(DatabaseProtocol::BlobLog));
    let current = IndexSnapshot::new(database.begin_read().unwrap());
    assert!(current.header(id(3)).unwrap().deleted);
    assert!(current.entry_policy(id(3)).is_err());
    assert_eq!(current.headers(Some(id(130)), 64).unwrap().entries[0].id, id(131));
    assert!(current.headers(None, 0).is_err());
    assert!(current.headers(None, 65).is_err());
    database.verify().unwrap();
}

#[test]
fn byte_bounded_header_pages_do_not_skip_large_births() {
    let database = database();
    let mut tx = database.begin_write(WALL).unwrap();
    for number in 1..=65 {
        write_large_birth(&mut tx, id(number), &birth(number, EntryKind::KvDb {}));
    }
    tx.commit().unwrap();
    let index = IndexSnapshot::new(database.begin_read().unwrap());
    let mut after = None;
    let mut observed = Vec::new();
    loop {
        let page = index.headers(after, 64).unwrap();
        assert!(!page.entries.is_empty());
        assert!(page.entries.len() < 64);

        observed.extend(page.entries.into_iter().map(|header| header.id));
        let Some(next) = page.next else { break };
        after = Some(next);
    }
    assert_eq!(observed, (1..=65).map(id).collect::<Vec<_>>());
}

#[test]
fn malformed_and_oversized_births_fail_header_queries() {
    for bytes in [
        b"{}".to_vec(),
        vec![b'x'; MAX_ENTRY_RECORD_BYTES + 1],
        [b" ".as_slice(), &birth(1, EntryKind::KvDb {}).canonical().unwrap()].concat(),
    ] {
        let database = database();
        let mut tx = database.begin_write(WALL).unwrap();
        tx.put(&entry_key(id(1)), &bytes).unwrap();
        tx.commit().unwrap();
        let index = IndexSnapshot::new(database.begin_read().unwrap());
        assert!(index.header(id(1)).is_err());
        assert!(index.headers(None, 64).is_err());
    }
    let database = database();
    let mut tx = database.begin_write(WALL).unwrap();
    tx.put(&[ENTRY_ID_BYTE, 7], b"{}").unwrap();
    tx.commit().unwrap();
    assert!(IndexSnapshot::new(database.begin_read().unwrap()).headers(None, 64).is_err());
}

#[test]
fn pending_births_advance_header_pages_without_granting_app_access() {
    use crate::store::{DatabaseId, DatabasePolicy, ReplicaReader};
    let database = database();
    let owner = Id::from_bytes([2; 16]);
    MetadataPolicy::new(
        Volume {
            id: Id::from_bytes([1; 16]),
            owner,
            name: "Catalog".into(),
            personal: true,
            share_key_with_service: true,
        },
        Acl::default(),
    )
    .unwrap()
    .write(&database, WALL)
    .unwrap();
    let mut tx = database.begin_write(WALL + 1).unwrap();
    create(&mut tx, id(65), &birth(65, EntryKind::KvDb {})).unwrap();
    for number in 1..=64 {
        let mut pending = birth(number, EntryKind::KvDb {});
        pending.namespace.observed = vec![id(9000)];
        tx.put(&entry_key(id(number)), &pending.canonical().unwrap()).unwrap();
    }
    namespace::source::cut::project(&tx).unwrap().write_current(&mut tx.local_indexes()).unwrap();
    tx.commit().unwrap();
    let snapshot = IndexSnapshot::new(database.begin_read().unwrap());
    let page = snapshot.headers(None, 64).unwrap();
    assert!(page.entries.is_empty());
    assert_eq!(page.next, Some(id(64)));
    let next = snapshot.headers(page.next, 64).unwrap();
    assert_eq!(next.entries.iter().map(|entry| entry.id).collect::<Vec<_>>(), [id(65)]);
    assert_eq!(next.next, None);
    let sources = snapshot.source_headers(None, 64).unwrap();
    assert_eq!(sources.entries.len(), 64);
    assert_eq!(sources.next, Some(id(64)));
    assert!(matches!(snapshot.header(id(1)), Err(Error::NotFound(_))));
    assert!(matches!(
        DatabasePolicy::read(&database, DatabaseId::Entry(id(1))),
        Err(Error::NotFound(_))
    ));
    let incoming = DatabasePolicy::read_source(&database, DatabaseId::Entry(id(1))).unwrap();
    incoming.authorize_reader(ReplicaReader::Participant(owner)).unwrap();
    assert!(
        incoming.authorize_reader(ReplicaReader::Participant(Id::from_bytes([3; 16]))).is_err()
    );
}

#[test]
fn header_page_byte_budget_includes_qualified_deletion_sources() {
    let database = database();
    let mut tx = database.begin_write(WALL).unwrap();
    create(&mut tx, id(1), &birth(1, EntryKind::KvDb {})).unwrap();
    tx.commit().unwrap();
    let mut tx = database.begin_write(WALL + 1).unwrap();
    retire(&mut tx, id(1), id(2000), &birth(1, EntryKind::KvDb {}).origin).unwrap();
    tx.commit().unwrap();
    let snapshot = IndexSnapshot::new(database.begin_read().unwrap());
    let birth_bytes = snapshot.tx.get(&entry_key(id(1))).unwrap().unwrap().len();
    let identity = current::Identity::read(&snapshot.tx, id(1)).unwrap().unwrap();
    let bytes = identity.source_bytes();
    assert!(bytes > birth_bytes);
    assert!(snapshot.page_header(id(1), false, bytes - 1).unwrap().is_none());
    let (header, charged) = snapshot.page_header(id(1), false, bytes).unwrap().unwrap();
    assert!(header.unwrap().deleted);
    assert_eq!(charged, bytes);
}
