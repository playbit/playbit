//! Typed app data conversions, selected with an app runtime.
use super::super::host::*;
use super::error;
use crate::store::Id as StoreId;
use playbit_api::abi::syscall::Id;

pub(crate) fn sid(id: Id) -> StoreId {
    StoreId::from_bytes(id)
}
pub(crate) fn database_address(
    address: crate::runtime::host::EntryAddress,
) -> HostResult<crate::store::volume_index::EntryAddress> {
    Ok(crate::store::volume_index::EntryAddress {
        volume: sid(address.volume_id),
        entry: crate::store::EntryId::from_bytes(address.entry_id).map_err(error)?,
    })
}
