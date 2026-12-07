//! Decode wasm32 C records field by field, never as native references or enums.
use super::layout::data::entry_handle as entry_layout;
use super::{Memory, Region};
use crate::runtime::host::HostResult;
use playbit_api::abi::data as abi;
use playbit_api::abi::syscall::Error as HostError;

pub(crate) fn entry_handle(
    memory: &mut Memory<'_>,
    pointer: u32,
    output: Option<Region>,
) -> HostResult<(abi::EntryHandle, Region)> {
    let region = memory.record(pointer, entry_layout::LAYOUT, true, output)?;
    let handle = abi::EntryHandle {
        volume: region.u64(memory.data, entry_layout::VOLUME),
        entry_id: region.read(memory.data, entry_layout::ENTRY_ID),
        reserved: region.read::<1>(memory.data, entry_layout::RESERVED)[0],
        ..abi::EntryHandle::default()
    };
    if !handle.valid() {
        return Err(HostError::InvalidArgument);
    }
    Ok((handle, region))
}

pub(crate) fn bloblog_blobs(
    memory: &mut Memory<'_>,
    pointer: u32,
    count: u32,
    stride: u32,
    output: Option<Region>,
) -> HostResult<Vec<Vec<u8>>> {
    use super::layout::bloblog::blob;
    use playbit_api::abi::bloblog as log;
    let records = memory.record_array(
        pointer,
        count,
        stride,
        blob::LAYOUT,
        true,
        log::MAX_BLOBS as u32,
        output,
    )?;
    log::validate_lengths((0..count as usize).map(|index| {
        records.slot(memory.data, index, stride).u32(memory.data, blob::LENGTH) as usize
    }))?;
    for index in 0..count as usize {
        let record = records.slot(memory.data, index, stride);
        memory.input(
            record.u32(memory.data, blob::DATA),
            record.u32(memory.data, blob::LENGTH),
            1,
            1,
            log::MAX_BLOB_BYTES as u32,
            output,
        )?;
    }
    let mut blobs = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        let record = records.slot(memory.data, index, stride);
        let bytes = memory.input(
            record.u32(memory.data, blob::DATA),
            record.u32(memory.data, blob::LENGTH),
            1,
            1,
            log::MAX_BLOB_BYTES as u32,
            output,
        )?;
        blobs.push(bytes.bytes(memory.data).to_vec());
    }
    Ok(blobs)
}
