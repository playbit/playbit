//! Admit fixed outputs before starting work or consuming a completion.
use super::{StoreData, call, files::reference};
use crate::runtime::linear_memory::layout::{files::file_reference, pending::selection};
use crate::runtime::syscall::{OperationHandle, file_ops};
use wasmtime::Caller;

pub(super) fn copy_begin(caller: Caller<'_, impl StoreData>, source: u32, destination: u32) -> i64 {
    call(caller, |state, memory| {
        let source = memory.record(source, file_reference::LAYOUT, true, None)?;
        let destination = memory.record(destination, file_reference::LAYOUT, true, None)?;
        let handle = file_ops::copy_begin(
            state,
            reference(memory.data, source)?,
            reference(memory.data, destination)?,
        )?;
        Ok(playbit_api::abi::dispatch::pack_handle(handle.generation, handle.slot) as i64)
    })
}
pub(super) fn select_begin(caller: Caller<'_, impl StoreData>) -> i64 {
    call(caller, |state, _memory| {
        let handle = file_ops::select_begin(state)?;
        Ok(playbit_api::abi::dispatch::pack_handle(handle.generation, handle.slot) as i64)
    })
}

pub(super) fn copy_poll(
    caller: Caller<'_, impl StoreData>,
    generation: u32,
    slot: u32,
    output: u32,
) -> i64 {
    call(caller, |state, memory| {
        let output = memory.admit(output, 1, 15, 1, 1)?;
        let id = file_ops::copy_poll(state, OperationHandle { generation, slot })?;
        output.write(memory.data, 0, &id);
        Ok(0)
    })
}

pub(super) fn select_poll(
    caller: Caller<'_, impl StoreData>,
    generation: u32,
    slot: u32,
    output: u32,
) -> i64 {
    call(caller, |state, memory| {
        let output = memory.record(output, selection::LAYOUT, false, None)?;
        output.clear(memory.data);
        let selected = file_ops::select_poll(state, OperationHandle { generation, slot })?;
        output.initialize(memory.data, selection::LAYOUT);
        if let Some(file) = selected {
            output.write(memory.data, selection::PRESENT, &1_u32.to_le_bytes());
            let volume =
                playbit_api::abi::dispatch::pack_handle(file.volume.generation, file.volume.slot);
            output.write(memory.data, selection::VOLUME, &volume.to_le_bytes());
            output.write(memory.data, selection::ENTRY_ID, &file.entry_id);
        }
        output.publish(memory.data, selection::LAYOUT);
        Ok(0)
    })
}
