use super::*;

fn word(memory: &mut [u8], offset: usize, value: u32) {
    memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
#[test]
fn offsets_counts_alignment_and_empty_spans_are_checked_without_overflow() {
    assert_eq!(span(0, u32::MAX, 0, 56, 8, 0), Ok(Region { start: 0, end: 0 }));
    assert_eq!(span(64, 8, 1, 56, 8, 1), Ok(Region { start: 8, end: 64 }));
    for (pointer, count, stride) in
        [(0, 1, 1), (3, 1, 8), (8, 2, 56), (u32::MAX, u32::MAX, u32::MAX)]
    {
        assert_eq!(span(64, pointer, count, stride, 8, u32::MAX), Err(HostError::InvalidArgument));
    }
    assert_eq!(span(64, 8, 2, 1, 1, 1), Err(HostError::LimitExceeded));
    let a = span(64, 8, 16, 1, 1, 16).expect("a");
    let b = span(64, 24, 16, 1, 1, 16).expect("b");
    assert!(!a.overlaps(b));
    assert!(a.overlaps(span(64, 23, 1, 1, 1, 1).expect("overlap")));
    assert!(!a.overlaps(span(0, 8, 0, 1, 1, 0).expect("empty")));
}

#[test]
fn record_prefixes_default_missing_fields_and_reject_semantic_extension_tails() {
    let layout = record::Layout {
        minimum: 12,
        size: 16,
        alignment: 4,
        fields: &[(0, 4), (4, 4), (8, 4), (12, 4)],
    };
    let mut data = [0; 40];
    word(&mut data, 8, 12);
    word(&mut data, 16, 7);
    let mut memory = Memory { data: &mut data, fuel: None };
    let old = memory.record(8, layout, true, None).expect("old allocation");
    assert_eq!(old.u32(memory.data, 8), 7);
    assert_eq!(old.field::<4>(memory.data, 12), [0; 4]);
    word(memory.data, 8, 14);
    assert_eq!(memory.record(8, layout, true, None), Err(HostError::InvalidArgument));
    word(memory.data, 8, 24);
    assert!(memory.record(8, layout, true, None).is_ok());
    memory.data[31] = 1;
    assert_eq!(memory.record(8, layout, true, None), Err(HostError::Unsupported));
    // Output extensions belong to the caller and are never interpreted as input.
    let future = memory.record(8, layout, false, None).expect("future output allocation");
    future.initialize(memory.data, layout);
    future.publish(memory.data, layout);
    assert_eq!(future.u32(memory.data, 0), 24);
    assert_eq!(future.u32(memory.data, 4), 16);
    assert_eq!(memory.data[31], 1);
    word(memory.data, 8, 8);
    assert_eq!(memory.record(8, layout, false, None), Err(HostError::BufferTooSmall));
}

#[test]
fn record_arrays_admit_every_caller_slot_before_writes_and_preserve_stride_gaps() {
    use layout::data::range;
    let mut data = [0xa5; 128];
    word(&mut data, 32, 16);
    word(&mut data, 56, 20);
    let before = data;
    let mut memory = Memory { data: &mut data, fuel: None };
    let array =
        memory.record_array(32, 2, 24, range::LAYOUT, false, 2, None).expect("caller slots");
    let first = array.slot(memory.data, 0, 24);
    let second = array.slot(memory.data, 1, 24);
    first.initialize(memory.data, range::LAYOUT);
    first.publish(memory.data, range::LAYOUT);
    second.clear(memory.data);
    assert_eq!(first.u32(memory.data, 0), 16);
    assert_eq!(first.u32(memory.data, 4), 16);
    assert_eq!(second.u32(memory.data, 0), 20);
    assert_eq!(second.u32(memory.data, 4), 0);
    assert_eq!(&memory.data[48..56], &before[48..56]);
    assert_eq!(&memory.data[72..80], &before[72..80]);
    word(memory.data, 56, 28);
    let before = memory.data.to_vec();
    assert_eq!(
        memory.record_array(32, 2, 24, range::LAYOUT, false, 2, None),
        Err(HostError::InvalidArgument)
    );
    assert_eq!(memory.data, before);
}
