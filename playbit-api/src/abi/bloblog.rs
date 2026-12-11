//! Bounded append inputs and borrowed log pages. C records borrow caller memory;
//! page frames contain no pointers and use little-endian integers.
use super::syscall::{Error, Reader, Writer};

pub const MAX_BLOBS: usize = u16::MAX as usize;
pub const MAX_BLOB_BYTES: usize = u32::MAX as usize;
pub const MAX_CURSOR_BYTES: usize = 104;
pub const ENTRY_HEADER_BYTES: usize = 79;
pub const PAGE_ENTRIES: usize = 128;
pub const PAGE_BYTES: usize = 64 * 1024;
pub const MAX_PAGE_BYTES: u64 =
    (17 + MAX_CURSOR_BYTES + PAGE_BYTES + PAGE_ENTRIES * ENTRY_HEADER_BYTES) as u64;

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct Blob {
    pub size: u64,
    pub written: u64,
    pub data: *const u8,
    pub length: u64,
}

super::record::record!(Blob, 32, u64, { data: *const u8, length: u64 });

impl Default for Blob {
    fn default() -> Self {
        Self {
            size: core::mem::size_of::<Self>() as u64,
            written: 0,
            data: core::ptr::null(),
            length: 0,
        }
    }
}

#[cfg(test)]
mod tests;

pub fn validate_lengths(lengths: impl IntoIterator<Item = usize>) -> Result<(), Error> {
    let mut count = 0;
    for length in lengths {
        if count == MAX_BLOBS || u32::try_from(length).is_err() {
            return Err(Error::LimitExceeded);
        }
        count += 1;
    }
    if count == 0 {
        return Err(Error::InvalidArgument);
    }
    Ok(())
}

/// Cursors are opaque, replica-local positions. Only the host interprets them.
pub fn cursor(bytes: &[u8]) -> Result<&str, Error> {
    if bytes.is_empty() || bytes.len() > MAX_CURSOR_BYTES || !bytes.is_ascii() {
        return Err(Error::InvalidArgument);
    }
    core::str::from_utf8(bytes).map_err(|_| Error::InvalidArgument)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry<'a> {
    pub log: [u8; 15],
    pub id: [u8; 16],
    /// Origin clock, not the local arrival position used by the cursor.
    pub clock: u64,
    pub nonce: [u8; 16],
    pub total_length: u64,
    pub offset: u64,
    pub data: &'a [u8],
}

impl Entry<'_> {
    pub fn complete(&self) -> bool {
        self.offset == 0 && self.data.len() as u64 == self.total_length
    }
}

fn page_shape<'a>(
    entries: impl Iterator<Item = Result<Entry<'a>, Error>>,
    position: &str,
    more: bool,
) -> Result<(usize, u64, u64), Error> {
    cursor(position.as_bytes())?;
    let mut count = 0;
    let mut payload = 0;
    let mut fragmented = false;
    let mut next_offset = 0;
    for entry in entries {
        let entry = entry?;
        if count == PAGE_ENTRIES || entry.data.len() > PAGE_BYTES - payload {
            return Err(Error::LimitExceeded);
        }
        let end =
            entry.offset.checked_add(entry.data.len() as u64).ok_or(Error::InvalidArgument)?;
        if entry.log == [0; 15]
            || !(1..=u64::MAX - 2).contains(&entry.clock)
            || entry.total_length > MAX_BLOB_BYTES as u64
            || end > entry.total_length
            || (entry.data.is_empty() && entry.total_length != 0)
            || fragmented
            || (!entry.complete() && count != 0)
        {
            return Err(Error::InvalidArgument);
        }
        fragmented = !entry.complete();
        next_offset = if end < entry.total_length { end } else { 0 };
        count += 1;
        payload += entry.data.len();
    }
    if (more && count == 0) || (next_offset != 0 && !more) {
        return Err(Error::InvalidArgument);
    }
    Ok((count, (17 + position.len() + count * ENTRY_HEADER_BYTES + payload) as u64, next_offset))
}

pub fn page_bytes<'a>(
    entries: impl Iterator<Item = Entry<'a>>,
    cursor: &str,
    more: bool,
) -> Result<u64, Error> {
    page_shape(entries.map(Ok), cursor, more).map(|(_, bytes, _)| bytes)
}

pub fn encode_page<'a>(
    output: &mut [u8],
    entries: impl Iterator<Item = Entry<'a>> + Clone,
    cursor: &str,
    more: bool,
) -> Result<usize, Error> {
    let (count, length, _) = page_shape(entries.clone().map(Ok), cursor, more)?;
    let length = usize::try_from(length).map_err(|_| Error::BufferTooSmall)?;
    if output.len() < length {
        return Err(Error::BufferTooSmall);
    }
    let mut writer = Writer::from_frame(&mut output[..length]);
    writer.u64(cursor.len() as u64)?;
    writer.put(cursor.as_bytes())?;
    writer.bool(more)?;
    writer.u64(count as u64)?;
    for entry in entries {
        writer.put(&entry.log)?;
        writer.id(entry.id)?;
        writer.u64(entry.clock)?;
        writer.id(entry.nonce)?;
        writer.u64(entry.total_length)?;
        writer.u64(entry.offset)?;
        writer.u64(entry.data.len() as u64)?;
        writer.put(entry.data)?;
    }
    assert_eq!(writer.position(), length, "page shape matches its encoding");
    Ok(length)
}

fn read_bytes<'a>(reader: &mut Reader<'a>, maximum: usize) -> Result<&'a [u8], Error> {
    let length = usize::try_from(reader.u64()?).map_err(|_| Error::LimitExceeded)?;
    if length > maximum {
        return Err(Error::LimitExceeded);
    }
    reader.take(length)
}

fn read_entry<'a>(reader: &mut Reader<'a>) -> Result<Entry<'a>, Error> {
    Ok(Entry {
        log: reader.take(15)?.try_into().map_err(|_| Error::Internal)?,
        id: reader.id()?,
        clock: reader.u64()?,
        nonce: reader.id()?,
        total_length: reader.u64()?,
        offset: reader.u64()?,
        data: read_bytes(reader, PAGE_BYTES)?,
    })
}

#[derive(Clone, Debug)]
pub struct Entries<'a> {
    bytes: &'a [u8],
    remaining: usize,
}
impl<'a> Iterator for Entries<'a> {
    type Item = Entry<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let mut reader = Reader::from_frame(self.bytes);
        let entry = read_entry(&mut reader).expect("decode_page validated every entry");
        self.bytes = reader.remaining();
        self.remaining -= 1;
        Some(entry)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}
impl ExactSizeIterator for Entries<'_> {}

#[derive(Clone, Debug)]
pub struct Page<'a> {
    pub entries: Entries<'a>,
    pub cursor: &'a str,
    pub more: bool,
    /// Pass this offset with the cursor to read the next page. Zero starts the next entry.
    pub next_offset: u64,
}

// fuzz: abi_reader
pub fn decode_page(bytes: &[u8]) -> Result<Page<'_>, Error> {
    if bytes.len() as u64 > MAX_PAGE_BYTES {
        return Err(Error::LimitExceeded);
    }
    let mut reader = Reader::from_frame(bytes);
    let cursor = cursor(read_bytes(&mut reader, MAX_CURSOR_BYTES)?)?;
    let more = reader.bool()?;
    let count = reader.u64()?;
    if count > PAGE_ENTRIES as u64 {
        return Err(Error::LimitExceeded);
    }
    let entries = Entries { bytes: reader.remaining(), remaining: count as usize };
    let fields = (0..count).map(|_| read_entry(&mut reader));
    let (_, _, next_offset) = page_shape(fields, cursor, more)?;
    reader.finish()?;
    Ok(Page { entries, cursor, more, next_offset })
}

/// # Safety
/// Context and stable borrowed inputs obey playbit/sys/abi.h.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar bloblog syscall boundary.")]
pub unsafe fn pb_bloblog_append_begin(
    context: *mut super::operations::Context,
    volume: super::data::VolumeHandle,
    log: *const u8,
    blobs: *const Blob,
    count: u64,
    stride: u64,
    append_id: *const u8,
) -> i64 {
    // SAFETY: all borrowed regions remain live and stable until return.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::BloblogAppendBegin as u32,
            [
                volume.0,
                log as usize as u64,
                blobs as usize as u64,
                count,
                stride,
                append_id as usize as u64,
            ],
        )
    }
}

/// # Safety
/// Context and stable borrowed inputs obey playbit/sys/abi.h.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar bloblog syscall boundary.")]
pub unsafe fn pb_bloblog_read_begin(
    context: *mut super::operations::Context,
    volume: super::data::VolumeHandle,
    log: *const u8,
    cursor: *const u8,
    length: u64,
    offset: u64,
) -> i64 {
    // SAFETY: the host copies the bounded borrowed cursor before returning.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::BloblogReadBegin as u32,
            [volume.0, log as usize as u64, cursor as usize as u64, length, offset, 0],
        )
    }
}

/// # Safety
/// Context and disjoint caller-owned count/bytes obey playbit/sys/abi.h.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar bloblog syscall boundary.")]
pub unsafe fn pb_bloblog_append_take(
    context: *mut super::operations::Context,
    handle: super::pending::OperationHandle,
    output: *mut u8,
    capacity: u64,
    count: *mut u64,
) -> i64 {
    // SAFETY: the caller owns the live context and writable regions.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::BloblogAppendTake as u32,
            [handle.0, output as usize as u64, capacity, count as usize as u64, 0, 0],
        )
    }
}

/// # Safety
/// Context and disjoint caller-owned count/bytes obey playbit/sys/abi.h.
#[inline]
#[allow(unsafe_code, reason = "Typed lowering to the scalar bloblog syscall boundary.")]
pub unsafe fn pb_bloblog_read_take(
    context: *mut super::operations::Context,
    handle: super::pending::OperationHandle,
    output: *mut u8,
    capacity: u64,
    count: *mut u64,
) -> i64 {
    // SAFETY: the caller owns the live context and writable regions.
    unsafe {
        super::invocation::invoke(
            context,
            super::syscall::Opcode::BloblogReadTake as u32,
            [handle.0, output as usize as u64, capacity, count as usize as u64, 0, 0],
        )
    }
}
