//! Exercise the two lifetimes of a received deletion through the embedded ABI.
use super::*;
use crate::store::{
    Access, Id, LocalStore, PendingAccountRecord, RecoveryState,
    account::{Cipher, Record},
    volume_index::EntryAddress,
};
use std::time::{Duration, Instant};

fn received_deletion(store: &LocalStore, volume: Id) {
    let cipher = Cipher::new(store.account().id, &[7; 16]).unwrap();
    let record = Record::VolumeDeleted { volume, withdrawal_owner: None };
    let key = cipher.record_key(record.logical_key().unwrap().as_bytes()).unwrap();
    let clock = kvdb::Clock::from_u64(102);
    let ciphertext = cipher.seal(&key, clock, &record.encode().unwrap()).unwrap();
    store.stage_account_record(&PendingAccountRecord { key, clock, ciphertext }).unwrap().unwrap();
    assert!(store.adopt_account_record(&key).unwrap());
    assert!(store.volume_deleted(volume).unwrap());
}

fn await_removal(path: &std::path::Path) {
    let until = Instant::now() + Duration::from_secs(10);
    while path.exists() {
        assert!(Instant::now() < until, "volume backings still exist: {path:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn received_deletions_reclaim_on_activation_live_delivery_and_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let profile = CString::new(directory.path().to_str().unwrap()).unwrap();
    let files = |volume: Id| directory.path().join(crate::paths::VOLUMES).join(volume.to_string());
    let mut handle = std::ptr::null_mut();
    let open = |handle: &mut *mut IosEngine| {
        let response = unsafe { take(pb_ios_open(profile.as_ptr(), 0, handle)) };
        assert_eq!(response["ok"], true, "{response}");
    };
    open(&mut handle);
    assert!(unsafe { pb_ios_suspend(handle) }.is_null());
    let store = unsafe { &*handle }.0.lock().unwrap().engine.services.store.clone();
    store
        .save_recovery_state(&RecoveryState {
            secret: [7; 16],
            acknowledged: true,
            revision: 1,
            synchronized_digest: None,
            pending: None,
        })
        .unwrap();
    let owner = Access::owner(store.account().id);
    let mut targets = [
        store.create_volume("First", false).unwrap().id,
        store.create_volume("Second", false).unwrap().id,
    ];
    targets.sort_by_key(ToString::to_string);
    let [busy, ready] = targets;
    let unique = store.create_blob(&owner, busy, "held", b"leased by a reader").unwrap();
    let unique =
        store.blob_version(&owner, EntryAddress { volume: busy, entry: unique.id }, None).unwrap();
    let reader = store.lease_blob_version(&owner, &unique).unwrap();
    let shared = store.create_blob(&owner, ready, "shared", b"shared payload").unwrap();
    let shared =
        store.blob_version(&owner, EntryAddress { volume: ready, entry: shared.id }, None).unwrap();

    // The first intent is busy. The second must still progress after resume.
    for target in targets {
        received_deletion(&store, target);
        assert!(files(target).is_dir());
    }
    assert!(store.peer_blob_upload_pending(&shared).unwrap());
    assert_eq!(unsafe { take(pb_ios_resume(handle)) }["ok"], true);
    await_removal(&files(ready));
    assert!(!store.peer_blob_upload_pending(&shared).unwrap());
    assert!(files(busy).is_dir());
    assert!(store.peer_blob_upload_pending(&unique).unwrap());
    assert!(unsafe { pb_ios_suspend(handle) }.is_null());
    drop(reader);
    drop(store);
    unsafe { pb_ios_close(handle) };
    open(&mut handle);
    await_removal(&files(busy));
    let store = unsafe { &*handle }.0.lock().unwrap().engine.services.store.clone();
    assert!(!store.peer_blob_upload_pending(&unique).unwrap());
    assert!(store.volume(busy).is_err());
    // Live adoption wakes the idle worker without a host turn. A sibling
    // with identical content and an old, still-reversible mark stays readable.
    let trash = store.create_volume("Still restorable", false).unwrap().id;
    let kept = store.create_blob(&owner, trash, "shared", b"shared payload").unwrap();
    store.trash_volume_at(trash, 1).unwrap();
    let live = store.create_volume("Live delivery", false).unwrap().id;
    let entry = store.create_blob(&owner, live, "shared", b"shared payload").unwrap();
    let shared =
        store.blob_version(&owner, EntryAddress { volume: live, entry: entry.id }, None).unwrap();
    received_deletion(&store, live);
    await_removal(&files(live));
    assert!(!store.peer_blob_upload_pending(&shared).unwrap());
    assert_eq!(store.trash_since(trash).unwrap(), Some(1));
    assert_eq!(store.read_blob_entry(&owner, trash, kept.id).unwrap(), b"shared payload");
    drop(store);
    unsafe { pb_ios_close(handle) };
}

#[test]
fn file_provider_reopens_and_drains_its_own_profile() {
    let directory = tempfile::tempdir().unwrap();
    let profile = directory.path();
    let store = LocalStore::open(profile).unwrap();
    let volume = store.create_volume("Removed", false).unwrap().id;
    store
        .save_recovery_state(&RecoveryState {
            secret: [7; 16],
            acknowledged: true,
            revision: 1,
            synchronized_digest: None,
            pending: None,
        })
        .unwrap();
    received_deletion(&store, volume);
    let files = profile.join(crate::paths::VOLUMES).join(volume.to_string());
    assert!(files.is_dir());
    drop(store);
    let replica = crate::engine::file_provider::replica::Replica::open(profile, || {}).unwrap();
    await_removal(&files);
    drop(replica);
    assert!(LocalStore::open(profile).unwrap().volume_deleted(volume).unwrap());
}
