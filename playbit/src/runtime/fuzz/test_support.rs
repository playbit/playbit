//! Deterministic sandbox state and memory validators for operation fuzzing.
//! No filesystem, network or native presentation is available to this host.
use super::*;
#[cfg(feature = "wasm-runtime")]
mod operations;
#[cfg(feature = "wasm-runtime")]
pub use operations::wasm_operations;

/// Fuzz the replacement scalar ABI's nested input decoder without a VM or host.
/// The first 24 bytes select blob offset/count/stride, output offset/presence and fuel;
/// the remaining bytes are linear memory. Successful decoded tags stay bounded.
pub fn wasm32_memory(bytes: &[u8]) {
    use crate::runtime::linear_memory::{Memory, input};
    if bytes.len() < 24 || bytes.len() > 2 * abi::MAX_DATA_BYTES {
        return;
    }
    let word = |offset| u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("header"));
    let mut data = bytes[24..].to_vec();
    let mut memory = Memory { data: &mut data, fuel: Some(u64::from(word(20))) };
    let output = if word(16) != 0 {
        match memory.admit(word(12), 1, 16, 1, 1) {
            Ok(output) => Some(output),
            Err(_) => return,
        }
    } else {
        None
    };
    if let Ok(blobs) = input::bloblog_blobs(
        &mut memory,
        word(0),
        word(4),
        word(8),
        output,
        crate::runtime::host::MAX_RETAINED_DATA_BYTES,
    ) {
        use playbit_api::abi::bloblog;
        assert!(blobs.len() <= bloblog::MAX_BLOBS);
        assert!(blobs.iter().all(|blob| blob.len() <= bloblog::MAX_BLOB_BYTES));
    }
    assert_eq!(data, bytes[24..], "input decoding never writes guest memory");
}

/// Fuzz the volume list descriptor and all three output-array admissions.
/// Output writes consume checked semantic host results, qualified separately.
pub fn wasm32_outputs(bytes: &[u8]) {
    use crate::runtime::linear_memory::{
        Memory, disjoint,
        layout::data::{range, volume, volumes},
        output::Buffer,
    };
    if bytes.len() < 24 || bytes.len() > 2 * abi::MAX_DATA_BYTES {
        return;
    }
    let pointer = u32::from_le_bytes(bytes[..4].try_into().expect("header"));
    let fuel = u32::from_le_bytes(bytes[20..24].try_into().expect("fuel"));
    let mut data = bytes[24..].to_vec();
    let mut memory = Memory { data: &mut data, fuel: Some(u64::from(fuel)) };
    let result = (|| -> HostResult<()> {
        let descriptor = memory.record(pointer, volumes::LAYOUT, false, None)?;
        let records = Buffer::records(
            &mut memory,
            descriptor.sub(volumes::VOLUMES_DATA, 16),
            volume::LAYOUT,
            abi::MAX_VOLUMES as u32,
        )?;
        let tags = Buffer::records(
            &mut memory,
            descriptor.sub(volumes::TAGS_DATA, 16),
            range::LAYOUT,
            abi::MAX_VOLUMES as u32 * 64,
        )?;
        let bytes = Buffer::admit(
            &mut memory,
            descriptor.sub(volumes::BYTES_DATA, 12),
            1,
            1,
            abi::MAX_DATA_BYTES as u32,
        )?;
        disjoint(&[descriptor, records.data, tags.data, bytes.data])?;
        assert!(records.capacity <= abi::MAX_VOLUMES as u32);
        assert!(tags.capacity <= abi::MAX_VOLUMES as u32 * 64);
        assert!(bytes.capacity as usize <= abi::MAX_DATA_BYTES);
        records.count(memory.data, 1);
        tags.count(memory.data, 1);
        bytes.count(memory.data, 1);
        Ok(())
    })();
    let mut expected = bytes[24..].to_vec();
    if result.is_ok() {
        for offset in [volumes::VOLUMES_COUNT, volumes::TAGS_COUNT, volumes::BYTES_COUNT] {
            let start = pointer as usize + offset;
            expected[start..start + 4].copy_from_slice(&1_u32.to_le_bytes());
        }
    }
    assert_eq!(data, expected, "only admitted result counts may change");
}
