//! Native pending operations copy inputs before admission and validate poll outputs.
use super::{
    calls::{span, with_context},
    files::reference,
};
use crate::runtime::syscall::{self as rt, HostResult, file_ops};
use playbit_api::abi::{files, operations::Context, pending as abi};
fn operation(handle: abi::OperationHandle) -> HostResult<rt::OperationHandle> {
    Ok(rt::OperationHandle { generation: handle.generation(), slot: handle.slot() })
}
fn result(handle: rt::OperationHandle) -> abi::OperationHandle {
    abi::OperationHandle::new(handle.generation, handle.slot)
}
/// # Safety
/// Stable file inputs obey playbit/sys/abi.h.
pub(super) unsafe extern "C" fn pb_file_copy_begin(
    context: *mut Context,
    source: *const files::FileReference,
    destination: *const files::FileReference,
) -> i64 {
    // SAFETY: record spans are admitted before copying stable file references.
    unsafe {
        with_context(context, |state| {
            super::record::region(source, false)?;
            super::record::region(destination, false)?;
            let pending = file_ops::copy_begin(
                state,
                reference(super::record::read(source, true)?)?,
                reference(super::record::read(destination, true)?)?,
            )?;
            Ok((result(pending)).0 as i64)
        })
    }
}
/// # Safety
/// Context lifetime and thread ownership obey playbit/sys/abi.h.
pub(super) unsafe extern "C" fn pb_file_select_begin(context: *mut Context) -> i64 {
    // SAFETY: the current-thread context is validated before requesting selection.
    unsafe {
        with_context(context, |state| {
            let pending = file_ops::select_begin(state)?;
            Ok((result(pending)).0 as i64)
        })
    }
}

/// # Safety
/// Writable ID output obeys playbit/sys/abi.h.
pub(super) unsafe extern "C" fn pb_file_copy_poll(
    context: *mut Context,
    handle: abi::OperationHandle,
    output: *mut [u8; 15],
) -> i64 {
    // SAFETY: fixed output is admitted before consuming any result.
    unsafe {
        with_context(context, |state| {
            span(output, 1)?;
            output.write(file_ops::copy_poll(state, operation(handle)?)?);
            Ok(0)
        })
    }
}

/// # Safety
/// Writable selection output obeys playbit/sys/abi.h.
pub(super) unsafe extern "C" fn pb_file_select_poll(
    context: *mut Context,
    handle: abi::OperationHandle,
    output: *mut abi::Selection,
) -> i64 {
    // SAFETY: admit the entire result even when selection ultimately reports cancellation.
    unsafe {
        with_context(context, |state| {
            super::record::region(output, true)?;
            playbit_api::abi::record::clear_native(output)?;
            let selected = file_ops::select_poll(state, operation(handle)?)?;
            let mut value = abi::Selection::default();
            if let Some(file) = selected {
                value.present = 1;
                value.volume = playbit_api::abi::dispatch::pack_handle(
                    file.volume.generation,
                    file.volume.slot,
                );
                value.entry_id = file.entry_id;
            }
            super::record::write(output, value)?;
            Ok(0)
        })
    }
}
