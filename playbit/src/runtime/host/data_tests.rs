#![allow(clippy::unwrap_used, reason = "Tests assert successful bounded fixture operations.")]
use super::*;

#[test]
fn kv_previews_fit_the_reserved_completion_and_reject_invalid_prefixes() {
    // Saturate all key and preview lengths so completion accounting covers the complete retained page.
    use crate::store::key_value::{Key, MAX_KEYS, MAX_STORED_BYTES, PREVIEW_BYTES, Page, Root};
    let call = DataCall {
        volume: [1; 16],
        operation: DataOperation::KvKeys {
            entry_id: [2; 15],
            after: None,
            root: None,
            limit: MAX_KEYS as u32,
        },
    };
    let keys: Vec<_> = (0..MAX_KEYS)
        .map(|index| {
            let mut bytes = vec![0x80; kvdb::KEY_SIZE_MAX];
            *bytes.last_mut().unwrap() = index as u8;
            Key { bytes, len_bytes: MAX_STORED_BYTES as u64, preview: vec![0xa5; PREVIEW_BYTES] }
        })
        .collect();
    let page = Page {
        next: Some(keys.last().unwrap().bytes.clone()),
        keys,
        root: Some(Root { level: 1, digest: [3; 32] }),
    };
    let result = DataResult::KvKeys(page.clone());
    call.validate_result(&result).unwrap();
    assert!(result.retained_bytes().unwrap() <= call.completion_bytes());
    for (preview, total) in [(vec![0; PREVIEW_BYTES + 1], MAX_STORED_BYTES as u64), (vec![0; 2], 1)]
    {
        let mut invalid = page.clone();
        invalid.keys[0].preview = preview;
        invalid.keys[0].len_bytes = total;
        assert_eq!(call.validate_result(&DataResult::KvKeys(invalid)), Err(HostError::Internal));
    }
}

#[test]
fn kv_preview_json_is_additive_and_guest_frame_bytes_are_unchanged() {
    // Freeze the guest frame: internal value previews must never become ABI bytes.
    use crate::store::key_value::{Key, MAX_STORED_BYTES, Page, Root};
    let page = Page {
        keys: vec![Key {
            bytes: vec![0, 0xff],
            len_bytes: MAX_STORED_BYTES as u64,
            preview: vec![0x42; 128],
        }],
        next: None,
        root: Some(Root { level: 7, digest: [0x91; 32] }),
    };
    let result = DataResult::KvKeys(page.clone());
    let mut frame = vec![0xcc; result.kv_output_bytes().unwrap()];
    assert_eq!(result.encode_kv(&mut frame).unwrap(), frame.len());
    let mut expected = vec![1, 7];
    expected.extend_from_slice(&[0x91; 32]);
    expected.extend_from_slice(&[1, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0xff]);
    assert_eq!(frame, expected);
    let mut without = page.clone();
    without.keys[0].preview.clear();
    let without = DataResult::KvKeys(without);
    let mut other_frame = vec![0; without.kv_output_bytes().unwrap()];
    without.encode_kv(&mut other_frame).unwrap();
    assert_eq!(frame, other_frame);
    #[cfg(feature = "app-host")]
    {
        let mut legacy = serde_json::to_value(&page).unwrap();
        assert_eq!(legacy["keys"][0]["preview"].as_array().unwrap().len(), 128);
        legacy["keys"][0].as_object_mut().unwrap().remove("preview");
        let decoded: Page = serde_json::from_value(legacy).unwrap();
        assert!(decoded.keys[0].preview.is_empty());
    }
}

#[test]
fn only_the_exact_typed_mutation_acknowledgment_is_a_receipt() {
    // Exercise the result-to-kind mapping which the scalar predicate proof
    // abstracts. Written is intentionally shared by both write and commit.
    for (result, kind) in [
        (DataResult::Written, DataKind::FileWrite),
        (DataResult::FileTransfer { transfer: [2; 16] }, DataKind::FileTransferStart),
        (DataResult::FileTransferred { offset: 3 }, DataKind::FileTransferChunk),
    ] {
        for raw in 8..=28 {
            let expected = DataKind::from_raw(raw).unwrap();
            assert_eq!(
                result.is_receipt(expected),
                expected == kind
                    || (kind == DataKind::FileWrite && expected == DataKind::FileTransferCommit)
            );
        }
    }
    assert!(
        !DataResult::File(FileChunk { total_bytes: 1, bytes: vec![7] })
            .is_receipt(DataKind::FileWrite)
    );
    assert!(
        DataResult::BloblogAppended(
            crate::store::bloblog::Cursor::parse(&format!(
                "1/{}/{}/{}/0/{}",
                crate::store::Id::from_bytes([0; 16]),
                crate::store::EntryId::from_bytes([1; 15]).unwrap(),
                crate::identifier::encode(&[0; 8]),
                crate::store::Id::from_bytes([1; 16]),
            ))
            .unwrap()
        )
        .is_receipt(DataKind::BloblogAppend)
    );
    #[cfg(feature = "connected-engine")]
    assert!(!DataResult::ChannelCompleted.is_receipt(DataKind::ChannelCommand));
}

#[cfg(feature = "connected-engine")]
#[test]
fn channel_contract_bounds_payloads_batches_and_completion_storage() {
    use crate::{
        engine::session_channels::{EVENT_LIMIT, Event},
        session_channel::MAX_MESSAGE_BYTES as SESSION_MESSAGE_LIMIT,
        store::Id,
    };
    let id = Id::from_bytes([81; 16]).to_string();
    let send = DataCall {
        volume: [82; 16],
        operation: DataOperation::ChannelCommand {
            instance: [1; 16],
            name: "test".into(),
            action: 1,
            data: vec![7; SESSION_MESSAGE_LIMIT],
        },
    };
    assert!(!send.operation.tool_only());
    assert!(send.operation.network());
    assert!(!send.operation.is_mutation());
    assert_eq!(send.operation.rights(), VolumeRights::READ);
    send.operation.validate().unwrap();
    assert_eq!(
        DataOperation::ChannelCommand {
            instance: [1; 16],
            name: "test".into(),
            action: 1,
            data: vec![0; SESSION_MESSAGE_LIMIT + 1]
        }
        .validate(),
        Err(HostError::LimitExceeded)
    );
    let sent = DataResult::ChannelCompleted;
    send.validate_result(&sent).unwrap();
    assert!(sent.retained_bytes().unwrap() <= send.completion_bytes());
    let read = DataCall {
        volume: [82; 16],
        operation: DataOperation::ChannelEvents { instance: [1; 16] },
    };
    let page = vec![
        Event::Message {
            channel: "test".into(),
            sender: crate::session_channel::Participant {
                account_id: id.clone(),
                device_id: id.clone(),
                instance_id: id.clone(),
                build_id: crate::identifier::encode(&[1; 32])
            },
            message_id: id,
            data: vec![7; 512]
        };
        EVENT_LIMIT
    ];
    let result = DataResult::ChannelEvents(page.clone());
    read.validate_result(&result).unwrap();
    assert!(result.retained_bytes().unwrap() <= read.completion_bytes());
    let bytes =
        crate::engine::ipc::codec::encode(&result, crate::engine::ipc::codec::MAX_ARCHIVE).unwrap();
    let decoded = rkyv::api::low::from_bytes::<DataResult, rkyv::rancor::Error>(&bytes).unwrap();
    assert_eq!(decoded, result);
    let mut too_many = page;
    too_many.push(Event::Presence { participants: vec![] });
    assert!(read.validate_result(&DataResult::ChannelEvents(too_many)).is_err());
}

#[test]
fn bloblog_contract_bounds_identity_scope_and_completion_storage() {
    use crate::store::{Access, LocalStore, bloblog};
    use std::sync::{Arc, atomic::AtomicBool};
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(LocalStore::open(directory.path()).unwrap());
    let volume = store.create_volume("Tool log", true).unwrap().id;
    let access = Access::owner(store.account().id);
    let log = store.create_bloblog(&access, volume, "activity").unwrap().id;
    let blobs = vec![vec![], vec![7; 65_537]];
    let append = DataCall {
        volume: *volume.as_bytes(),
        operation: DataOperation::BloblogAppend {
            append_id: [1; 16],
            log: *log.as_bytes(),
            blobs: blobs.clone(),
        },
    };
    assert!(!append.operation.tool_only());
    assert!(append.operation.is_mutation());
    assert_eq!(append.operation.rights(), VolumeRights::WRITE);
    append.operation.validate().unwrap();
    let cursor = store.bloblog_put(&access, volume, log, &blobs).unwrap();
    let acknowledged = DataResult::BloblogAppended(cursor.clone());
    append.validate_result(&acknowledged).unwrap();
    assert!(acknowledged.retained_bytes().unwrap() <= append.completion_bytes());
    let read = DataCall {
        volume: *volume.as_bytes(),
        operation: DataOperation::BloblogRead { log: *log.as_bytes(), cursor: None },
    };
    assert!(!read.operation.tool_only());
    assert!(!read.operation.is_mutation());
    let inspect = DataCall {
        volume: read.volume,
        operation: DataOperation::InspectBloblog {
            log: *log.as_bytes(),
            cursor: Some(cursor.clone()),
        },
    };
    assert!(inspect.operation.tool_only());
    assert_eq!(inspect.operation.rights(), read.operation.rights());
    inspect.validate_result(&DataResult::BloblogCachedEnd).unwrap();
    assert_eq!(read.validate_result(&DataResult::BloblogCachedEnd), Err(HostError::Internal));
    let page = store.bloblog_get(&access, volume, log, None).unwrap();
    let valid = DataResult::BloblogPage(page.clone());
    read.validate_result(&valid).unwrap();
    assert!(valid.retained_bytes().unwrap() <= read.completion_bytes());
    assert_eq!(valid.completion_growth(read.completion_bytes()).unwrap(), 0);
    let mut wrong = read.clone();
    wrong.volume = [92; 16];
    assert_eq!(wrong.validate_result(&valid), Err(HostError::Internal));
    let mut wrong_volume = append.clone();
    wrong_volume.volume = [92; 16];
    assert_eq!(wrong_volume.validate_result(&acknowledged), Err(HostError::Internal));
    let mut wrong_log = append.clone();
    wrong_log.operation =
        DataOperation::BloblogAppend { append_id: [1; 16], log: [93; 15], blobs: vec![vec![]] };
    assert_eq!(wrong_log.validate_result(&acknowledged), Err(HostError::Internal));
    assert!(page.more);
    let mut corrupt = store.bloblog_get(&access, volume, log, Some(&page.cursor)).unwrap();
    assert!(!corrupt.more);
    corrupt.entries[0].data[0] ^= 1;
    assert!(read.validate_result(&DataResult::BloblogPage(corrupt)).is_err());
    for invalid in [vec![], vec![vec![]; bloblog::MAX_BLOBS + 1]] {
        assert!(
            DataOperation::BloblogAppend {
                append_id: [1; 16],
                log: *log.as_bytes(),
                blobs: invalid
            }
            .validate()
            .is_err()
        );
    }
    let mut host = crate::engine::data_host::DataHost {
        store,
        access,
        changed: Arc::new(AtomicBool::new(false)),
    };
    assert_eq!(append.execute(&mut host), Err(HostError::Unavailable));
    assert!(!host.changed.load(std::sync::atomic::Ordering::Acquire));
    let DataResult::BloblogPage(page) = read.execute(&mut host).unwrap() else { panic!() };
    assert_eq!(page.entries.len(), 1);
    assert!(page.more);
}
#[test]
fn malformed_data_inputs_are_rejected_before_dispatch() {
    assert_eq!(
        DataOperation::FileRead { entry_id: [5; 15], offset: u64::MAX, limit: 1 }.validate(),
        Err(HostError::InvalidArgument)
    );
}

#[cfg(feature = "app-host")]
#[test]
fn data_api_identifiers_use_canonical_text() {
    let call = DataCall {
        volume: [1; 16],
        operation: DataOperation::KvDelete { entry_id: [5; 15], key: vec![2] },
    };
    let json = serde_json::to_value(&call).unwrap();
    assert_eq!(json["volume"], crate::identifier::encode(&[1; 16]));
    assert_eq!(json["operation"]["KvDelete"]["entry_id"], crate::identifier::encode(&[5; 15]));
    assert_eq!(serde_json::from_value::<DataCall>(json).unwrap(), call);
    let result = DataResult::EntryResolved([4; 15]);
    assert_eq!(
        serde_json::to_value(&result).unwrap()["EntryResolved"],
        crate::identifier::encode(&[4; 15])
    );
}

#[cfg(feature = "app-host")]
#[test]
fn data_calls_and_results_use_the_landed_binary_codec() {
    use crate::engine::ipc::codec;
    let call = DataCall {
        volume: [1; 16],
        operation: DataOperation::KvPut { entry_id: [5; 15], key: vec![1], value: vec![2] },
    };
    let encoded = codec::encode(&call, codec::MAX_ARCHIVE).unwrap();
    let archive = codec::access::<ArchivedDataCall>(&encoded).unwrap();
    let decoded: DataCall = rkyv::api::low::deserialize::<_, rkyv::rancor::Error>(archive).unwrap();
    assert_eq!(decoded, call);
    let result = DataResult::KvWritten;
    let encoded = codec::encode(&result, codec::MAX_ARCHIVE).unwrap();
    let archive = codec::access::<ArchivedDataResult>(&encoded).unwrap();
    let decoded: DataResult =
        rkyv::api::low::deserialize::<_, rkyv::rancor::Error>(archive).unwrap();
    assert_eq!(decoded, result);
}
