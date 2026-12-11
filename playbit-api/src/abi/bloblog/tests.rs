#![allow(clippy::unwrap_used, reason = "Tests assert exact bounded frame behavior.")]
use super::*;

#[test]
fn pages_round_trip_binary_entries_and_empty_progress() {
    // Borrowed decoding preserves every field and rejects every truncated frame.
    let entries = [
        Entry {
            log: [1; 15],
            id: [2; 16],
            clock: 3,
            nonce: [4; 16],
            total_length: 3,
            offset: 0,
            data: &[0, 255, 128],
        },
        Entry {
            log: [1; 15],
            id: [5; 16],
            clock: 6,
            nonce: [7; 16],
            total_length: 0,
            offset: 0,
            data: &[],
        },
    ];
    let mut bytes =
        vec![0; page_bytes(entries.iter().copied(), "opaque", true).unwrap() as usize + 1];
    let length = encode_page(&mut bytes, entries.into_iter(), "opaque", true).unwrap();
    let page = decode_page(&bytes[..length]).unwrap();
    assert_eq!(page.entries.collect::<Vec<_>>(), entries);
    assert_eq!(page.cursor, "opaque");
    assert!(page.more);
    for end in 0..length {
        assert!(decode_page(&bytes[..end]).is_err());
    }
    assert!(decode_page(&bytes[..length + 1]).is_err());
    let length = encode_page(&mut bytes, [].into_iter(), "retained", false).unwrap();
    let page = decode_page(&bytes[..length]).unwrap();
    assert_eq!(page.entries.len(), 0);
    assert_eq!(page.cursor, "retained");
    assert!(!page.more);
    assert!(encode_page(&mut bytes, [].into_iter(), "retained", true).is_err());
}

#[test]
fn count_and_payload_boundaries_are_independent_of_total_bytes() {
    // Check logical limits without allocating a 4 GiB payload.
    assert_eq!(validate_lengths(std::iter::repeat_n(MAX_BLOB_BYTES, MAX_BLOBS)), Ok(()));
    assert_eq!(validate_lengths(std::iter::repeat_n(0, MAX_BLOBS + 1)), Err(Error::LimitExceeded));
    assert_eq!(validate_lengths([]), Err(Error::InvalidArgument));
    if let Some(oversized) = MAX_BLOB_BYTES.checked_add(1) {
        assert_eq!(validate_lengths([oversized]), Err(Error::LimitExceeded));
    }
    let data = vec![1; PAGE_BYTES];
    let total_length = u64::from(u32::MAX);
    let entry = Entry {
        log: [1; 15],
        id: [2; 16],
        clock: 3,
        nonce: [4; 16],
        total_length,
        offset: 0,
        data: &data,
    };
    let cursor = "x".repeat(MAX_CURSOR_BYTES);
    let mut bytes = vec![0; MAX_PAGE_BYTES as usize];
    for offset in [0, PAGE_BYTES as u64, total_length - PAGE_BYTES as u64] {
        let entry = Entry { offset, ..entry };
        let end = offset + entry.data.len() as u64;
        let more = end < total_length;
        let size = encode_page(&mut bytes, [entry].into_iter(), &cursor, more).unwrap();
        let page = decode_page(&bytes[..size]).unwrap();
        assert_eq!(page.next_offset, if more { end } else { 0 });
        assert_eq!(page.entries.collect::<Vec<_>>(), [entry]);
    }
    let empty = Entry { total_length: 0, data: &[], ..entry };
    assert_eq!(page_bytes([entry, empty].into_iter(), &cursor, true), Err(Error::InvalidArgument));
    assert_eq!(page_bytes([empty, entry].into_iter(), &cursor, true), Err(Error::InvalidArgument));
    assert_eq!(page_bytes([entry].into_iter(), &cursor, false), Err(Error::InvalidArgument));
    assert!(
        page_bytes([Entry { offset: total_length, ..entry }].into_iter(), &cursor, true).is_err()
    );
    assert_eq!(
        page_bytes(std::iter::repeat_n(empty, PAGE_ENTRIES + 1), &cursor, false),
        Err(Error::LimitExceeded)
    );
    let mut short = [0xa5; 4];
    assert_eq!(
        encode_page(&mut short, [entry].into_iter(), &cursor, true),
        Err(Error::BufferTooSmall)
    );
    assert_eq!(short, [0xa5; 4]);
}
