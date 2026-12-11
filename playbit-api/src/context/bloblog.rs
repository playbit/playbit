//! Async append/read helpers borrow input and reuse caller-owned result storage.
use super::{Completion, Context, Error, status};
use crate::abi::{bloblog as ffi, data::EntryHandle, pending::OperationHandle};

impl Context<'_> {
    /// Queue a batch even while offline. The host saves its ID and payload and
    /// retries in order, including after the guest exits. Take the handle to
    /// wait for AP's durable receipt. A different ID identifies a new append.
    pub fn begin_bloblog_append(
        &mut self,
        entry: EntryHandle,
        append_id: &[u8; 16],
        blobs: &[&[u8]],
    ) -> Result<OperationHandle, Error> {
        if !entry.valid() {
            return Err(Error::InvalidArgument);
        }
        ffi::validate_lengths(blobs.iter().map(|blob| blob.len()))?;
        let inputs: Vec<_> = blobs
            .iter()
            .map(|blob| ffi::Blob {
                data: blob.as_ptr(),
                length: blob.len() as u64,
                ..Default::default()
            })
            .collect();
        // SAFETY: the context and borrowed input spans remain live and stable for this call.
        let result = unsafe {
            ffi::pb_bloblog_append_begin(
                self.raw.as_ptr(),
                entry.volume_handle(),
                entry.entry_id.as_ptr(),
                inputs.as_ptr(),
                blobs.len() as u64,
                core::mem::size_of::<ffi::Blob>() as u64,
                append_id.as_ptr(),
            )
        };
        super::pending::admitted(result)
    }

    /// Read after an opaque local cursor, or from the beginning with `None`.
    /// A cursor from another replica replays the log; deduplicate by entry ID.
    pub fn begin_bloblog_read(
        &mut self,
        entry: EntryHandle,
        cursor: Option<&str>,
    ) -> Result<OperationHandle, Error> {
        self.begin_bloblog_read_at(entry, cursor, 0)
    }

    /// Continue with the previous page's cursor and next_offset to resume inside a large entry.
    pub fn begin_bloblog_read_at(
        &mut self,
        entry: EntryHandle,
        cursor: Option<&str>,
        offset: u64,
    ) -> Result<OperationHandle, Error> {
        if !entry.valid() || (offset != 0 && cursor.is_none()) || offset > u64::from(u32::MAX) {
            return Err(Error::InvalidArgument);
        }
        if let Some(cursor) = cursor {
            ffi::cursor(cursor.as_bytes())?;
        }
        let cursor = cursor.unwrap_or_default();
        // SAFETY: entry/cursor stay borrowed until begin copies them.
        let result = unsafe {
            ffi::pb_bloblog_read_begin(
                self.raw.as_ptr(),
                entry.volume_handle(),
                entry.entry_id.as_ptr(),
                cursor.as_ptr(),
                cursor.len() as u64,
                offset,
            )
        };
        super::pending::admitted(result)
    }

    /// Returns a cursor before the appended batch in caller storage. A short
    /// buffer retains the receipt; retry take rather than repeating the append.
    pub fn take_bloblog_append<'a>(
        &mut self,
        handle: OperationHandle,
        bytes: &'a mut [u8],
    ) -> Result<Completion<&'a str>, Error> {
        let mut length = 0;
        // SAFETY: count and caller-owned output bytes are disjoint/live.
        let result = unsafe {
            ffi::pb_bloblog_append_take(
                self.raw.as_ptr(),
                handle,
                bytes.as_mut_ptr(),
                bytes.len() as u64,
                &mut length,
            )
        };
        if result == Error::WouldBlock as i64 {
            return Ok(Completion::Pending);
        }
        status(result)?;
        let length = usize::try_from(length).map_err(|_| Error::LimitExceeded)?;
        let bytes = bytes.get(..length).ok_or(Error::Internal)?;
        Ok(Completion::Ready(ffi::cursor(bytes)?))
    }

    /// Returns a bounded page borrowed from `bytes`. Retain its cursor even
    /// when empty; `more` means another page is available locally.
    pub fn take_bloblog_read<'a>(
        &mut self,
        handle: OperationHandle,
        bytes: &'a mut [u8],
    ) -> Result<Completion<ffi::Page<'a>>, Error> {
        self.take_bloblog_read_with_size(handle, bytes, &mut 0)
    }

    /// On BufferTooSmall, `length` holds the exact required byte count and the handle stays live.
    pub fn take_bloblog_read_with_size<'a>(
        &mut self,
        handle: OperationHandle,
        bytes: &'a mut [u8],
        length: &mut u64,
    ) -> Result<Completion<ffi::Page<'a>>, Error> {
        let result = self.bloblog_read_frame(handle, bytes, length);
        read_page(bytes, *length, result)
    }

    /// Grow caller storage once to the reported frame size. An allocation failure disposes the read.
    pub fn take_bloblog_read_growing<'a>(
        &mut self,
        handle: OperationHandle,
        bytes: &'a mut Vec<u8>,
    ) -> Result<Completion<ffi::Page<'a>>, Error> {
        let mut length = 0;
        let result = self.bloblog_read_frame(handle, bytes, &mut length);
        if result == Error::BufferTooSmall as i64 {
            let needed = usize::try_from(length).ok().filter(|&n| n > bytes.len());
            if let Some(needed) = needed
                && needed as u64 <= ffi::MAX_PAGE_BYTES
                && bytes.try_reserve_exact(needed - bytes.len()).is_ok()
            {
                bytes.resize(needed, 0);
                return self.take_bloblog_read(handle, bytes);
            }
            self.dispose_operation(handle)?;
            return Err(Error::LimitExceeded);
        }
        read_page(bytes, length, result)
    }

    fn bloblog_read_frame(
        &mut self,
        handle: OperationHandle,
        bytes: &mut [u8],
        length: &mut u64,
    ) -> i64 {
        // SAFETY: the caller's byte slice and count are live and disjoint.
        unsafe {
            ffi::pb_bloblog_read_take(
                self.raw.as_ptr(),
                handle,
                bytes.as_mut_ptr(),
                bytes.len() as u64,
                length,
            )
        }
    }
}

fn read_page(bytes: &[u8], length: u64, result: i64) -> Result<Completion<ffi::Page<'_>>, Error> {
    if result == Error::WouldBlock as i64 {
        return Ok(Completion::Pending);
    }
    status(result)?;
    let length = usize::try_from(length).map_err(|_| Error::LimitExceeded)?;
    Ok(Completion::Ready(ffi::decode_page(bytes.get(..length).ok_or(Error::Internal)?)?))
}
