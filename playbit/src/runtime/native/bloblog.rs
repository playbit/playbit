//! Bloblog pointer admission precedes owned work; take never repeats storage I/O.
use super::{
    calls::{span, with_context},
    data::{disjoint, input},
    record,
};
use crate::runtime::{
    host::DataOperation,
    syscall::{self as rt, pending_data},
};
use playbit_api::abi::{bloblog as abi, data, operations::Context, pending::OperationHandle};

/// # Safety
/// Stable descriptors and payloads obey playbit/sys/abi.h.
pub(super) unsafe fn append_begin(
    context: *mut Context,
    volume: data::VolumeHandle,
    log: *const u8,
    blobs: *const abi::Blob,
    count: u64,
    stride: u64,
    append_id: *const u8,
) -> i64 {
    // SAFETY: every input range is admitted before copying or queue admission.
    unsafe {
        with_context(context, |state| {
            span(log, 15)?;
            span(append_id, 16)?;
            let count = u32::try_from(count).map_err(|_| rt::HostError::LimitExceeded)?;
            let stride = u32::try_from(stride).map_err(|_| rt::HostError::LimitExceeded)?;
            let append_id = append_id.cast::<[u8; 16]>().read();
            record::input_span(blobs, count, stride, abi::MAX_BLOBS)?;
            let entry = data::EntryHandle {
                volume: volume.0,
                entry_id: log.cast::<[u8; 15]>().read(),
                ..Default::default()
            };
            pending_data::admit_entry(state, entry, rt::Opcode::BloblogAppendBegin)?;
            let blobs = record::inputs(blobs, count, stride, abi::MAX_BLOBS)?;
            if blobs.iter().any(|blob| blob.length > abi::MAX_BLOB_BYTES as u64) {
                return Err(rt::HostError::LimitExceeded);
            }
            let lengths = blobs.iter().map(|blob| blob.length as usize);
            abi::validate_lengths(lengths.clone())?;
            crate::runtime::host::DataCall::admit_bloblog_copy(
                lengths,
                crate::runtime::host::MAX_RETAINED_DATA_BYTES
                    .saturating_sub(state.pending_data_bytes),
            )?;
            for blob in &blobs {
                span(blob.data, blob.length as usize)?;
            }
            let blobs = blobs
                .iter()
                .map(|blob| {
                    input(blob.data, blob.length as usize, abi::MAX_BLOB_BYTES).map(<[u8]>::to_vec)
                })
                .collect::<rt::HostResult<Vec<_>>>()?;
            let handle = pending_data::begin_entry(
                state,
                entry,
                DataOperation::BloblogAppend { log: entry.entry_id, append_id, blobs },
                rt::Opcode::BloblogAppendBegin,
            )?;
            Ok((OperationHandle::new(handle.generation, handle.slot)).0 as i64)
        })
    }
}

/// # Safety
/// Stable log ID and cursor inputs obey playbit/sys/abi.h.
pub(super) unsafe fn read_begin(
    context: *mut Context,
    volume: data::VolumeHandle,
    log: *const u8,
    cursor: *const u8,
    length: u64,
    offset: u64,
) -> i64 {
    // SAFETY: copied inputs never retain a guest pointer after return.
    unsafe {
        with_context(context, |state| {
            span(log, 15)?;
            let length = usize::try_from(length).map_err(|_| rt::HostError::LimitExceeded)?;
            span(cursor, length)?;
            let entry = data::EntryHandle {
                volume: volume.0,
                entry_id: log.cast::<[u8; 15]>().read(),
                ..Default::default()
            };
            pending_data::admit_entry(state, entry, rt::Opcode::BloblogReadBegin)?;
            let bytes = input(cursor, length, abi::MAX_CURSOR_BYTES)?;
            let cursor = if bytes.is_empty() {
                None
            } else {
                Some(
                    crate::store::bloblog::Cursor::parse(abi::cursor(bytes)?)
                        .map_err(|_| rt::HostError::InvalidArgument)?,
                )
            };
            let handle = pending_data::begin_entry(
                state,
                entry,
                DataOperation::BloblogReadChunk { log: entry.entry_id, cursor, offset },
                rt::Opcode::BloblogReadBegin,
            )?;
            Ok((OperationHandle::new(handle.generation, handle.slot)).0 as i64)
        })
    }
}

/// # Safety
/// Disjoint caller-owned count and output bytes obey playbit/sys/abi.h.
pub(super) unsafe fn take(
    context: *mut Context,
    pending: OperationHandle,
    opcode: rt::Opcode,
    output: *mut u8,
    capacity: u64,
    count: *mut u64,
) -> i64 {
    // SAFETY: admission precedes inspection or consumption of the completion.
    unsafe {
        with_context(context, |state| {
            let handle =
                rt::OperationHandle { generation: pending.generation(), slot: pending.slot() };
            pending_data::admit_take(state, handle, opcode)?;
            let count_span = span(count, 1)?;
            let capacity = usize::try_from(capacity).map_err(|_| rt::HostError::LimitExceeded)?;
            if opcode == rt::Opcode::BloblogAppendTake && capacity > abi::MAX_CURSOR_BYTES {
                return Err(rt::HostError::LimitExceeded);
            }
            disjoint(&[count_span, span(output, capacity)?])?;
            pending_data::take(state, handle, opcode, |_, result| {
                let frame = result.bloblog_bytes()?;
                let length = frame.len() as u64;
                count.write(length);
                if length > capacity as u64 {
                    return Err(rt::HostError::BufferTooSmall);
                }
                // SAFETY: admitted capacity fits the nonempty cursor/page frame.
                std::slice::from_raw_parts_mut(output, frame.len()).copy_from_slice(frame);
                Ok(0)
            })
        })
    }
}
