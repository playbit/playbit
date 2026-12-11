//! Large bloblog payloads use a private Unix stream attached to the ordinary
//! authenticated request or receipt. Closing either owner cancels the transfer.
#[cfg(all(not(target_os = "ios"), feature = "process"))]
use crate::runtime::host::DataOperation;
use crate::{engine::Result, store::bloblog};
use rustix::net::{
    self, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, AsRawFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

pub(crate) fn send(
    stream: &UnixStream,
    bytes: &[u8],
    attachment: &UnixStream,
) -> io::Result<usize> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let descriptors = [attachment.as_fd()];
    assert!(control.push(SendAncillaryMessage::ScmRights(&descriptors)));
    Ok(net::sendmsg(stream, &[IoSlice::new(bytes)], &mut control, SendFlags::empty())?)
}

pub(crate) fn receive(
    stream: &UnixStream,
    bytes: &mut [u8],
) -> io::Result<(usize, Option<UnixStream>)> {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message =
        net::recvmsg(stream, &mut [IoSliceMut::new(bytes)], &mut control, RecvFlags::empty())?;
    let mut descriptors = control
        .drain()
        .filter_map(|message| match message {
            RecvAncillaryMessage::ScmRights(descriptors) => Some(descriptors),
            _ => None,
        })
        .flatten();
    let attachment = descriptors.next();
    if message.flags.contains(ReturnFlags::CTRUNC) || descriptors.next().is_some() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected IPC descriptors"));
    }
    if let Some(fd) = attachment {
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
        let socket = UnixStream::from(fd);
        if net::sockopt::socket_type(&socket)? != net::SocketType::STREAM
            || socket.peer_addr()?.as_pathname().is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a private Unix stream",
            ));
        }
        socket.set_read_timeout(Some(Duration::from_secs(30)))?;
        socket.set_write_timeout(Some(Duration::from_secs(30)))?;
        Ok((message.bytes, Some(socket)))
    } else {
        Ok((message.bytes, None))
    }
}

pub(crate) fn large(lengths: impl Iterator<Item = usize>) -> bool {
    lengths.fold(4usize, |size, bytes| {
        size.saturating_add(bloblog::ENTRY_HEADER_BYTES).saturating_add(bytes)
    }) > super::codec::MAX_MESSAGE / 2
}

fn read_payload(reader: &mut UnixStream, length: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).map_err(io::Error::other)?;
    bytes.resize(length, 0);
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn finish(reader: &mut UnixStream) -> Result<()> {
    if reader.read(&mut [0])? != 0 {
        return Err("trailing IPC bloblog bytes".into());
    }
    Ok(())
}

fn await_reader(writer: &mut UnixStream, transferred: UnixStream) -> io::Result<()> {
    // Darwin can disconnect an in-flight socket if its last local descriptor closes
    // before the receiving process takes ownership.
    writer.set_read_timeout(Some(Duration::from_secs(30)))?;
    writer.set_write_timeout(Some(Duration::from_secs(30)))?;
    let mut ready = [0];
    writer.read_exact(&mut ready)?;
    drop(transferred);
    if ready != [1] {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid IPC bloblog reader"));
    }
    Ok(())
}

#[allow(unsafe_code, reason = "poll borrows initialized descriptors for the duration of the call.")]
pub(crate) fn write_append(
    mut writer: UnixStream,
    transferred: UnixStream,
    control: &UnixStream,
    blobs: &[Vec<u8>],
) -> Result<()> {
    bloblog::validate_blobs(blobs)?;
    writer.write_all(&(blobs.len() as u16).to_le_bytes())?;
    let total: u64 = blobs.iter().map(|blob| blob.len() as u64).sum();
    writer.write_all(&total.to_le_bytes())?;

    // Admission can reject on the control socket without ever opening the attachment.
    let mut fds = [control, &writer].map(|fd| libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let wait = deadline.saturating_duration_since(Instant::now()).as_millis() as i32;
        // SAFETY: both initialized descriptors stay borrowed through this poll.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, wait) };
        if ready > 0 {
            break;
        }
        if ready == 0 {
            return Err(io::Error::from(io::ErrorKind::TimedOut).into());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
    if fds[0].revents != 0 {
        return Ok(());
    }
    await_reader(&mut writer, transferred)?;
    for blob in blobs {
        writer.write_all(&(blob.len() as u32).to_le_bytes())?;
        writer.write_all(blob)?;
    }
    Ok(())
}

#[cfg(all(not(target_os = "ios"), feature = "process"))]
pub(crate) fn read_append(
    mut reader: UnixStream,
    operation: &mut DataOperation,
    reserve: impl FnOnce(usize) -> crate::runtime::host::HostResult<()>,
) -> crate::runtime::host::HostResult<()> {
    use playbit_api::abi::syscall::Error as HostError;
    let DataOperation::BloblogAppend { blobs, .. } = operation else {
        return Err(HostError::InvalidArgument);
    };
    let invalid = |_| HostError::InvalidArgument;
    let mut count = [0; 2];
    let mut total = [0; 8];
    reader.read_exact(&mut count).map_err(invalid)?;
    reader.read_exact(&mut total).map_err(invalid)?;
    let count = u16::from_le_bytes(count) as usize;
    let mut left =
        usize::try_from(u64::from_le_bytes(total)).map_err(|_| HostError::LimitExceeded)?;
    if count == 0 || !blobs.is_empty() {
        return Err(HostError::InvalidArgument);
    }
    reserve(left.checked_add(count * size_of::<Vec<u8>>()).ok_or(HostError::LimitExceeded)?)?;
    blobs.try_reserve_exact(count).map_err(|_| HostError::LimitExceeded)?;
    reader.write_all(&[1]).map_err(invalid)?;
    for _ in 0..count {
        let mut length = [0; 4];
        reader.read_exact(&mut length).map_err(invalid)?;
        let length = u32::from_le_bytes(length) as usize;
        left = left.checked_sub(length).ok_or(HostError::InvalidArgument)?;
        blobs.push(read_payload(&mut reader, length).map_err(invalid)?);
    }
    if left != 0 {
        return Err(HostError::InvalidArgument);
    }
    finish(&mut reader).map_err(|_| HostError::InvalidArgument)
}

#[cfg(all(not(target_os = "ios"), feature = "process"))]
pub(in crate::engine) fn send_page(
    entries: Vec<bloblog::Entry>,
    credit: std::sync::Arc<crate::engine::service_call::executor::Reservation>,
) -> Result<UnixStream> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static WRITERS: AtomicUsize = AtomicUsize::new(0);
    struct Permit;
    impl Drop for Permit {
        fn drop(&mut self) {
            WRITERS.fetch_sub(1, Ordering::Release);
        }
    }
    WRITERS
        .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
            (count < bloblog::MAX_CONCURRENT_UPLOADS).then_some(count + 1)
        })
        .map_err(|_| "IPC bloblog readers are busy")?;
    let permit = Permit;
    let (mut writer, reader) = UnixStream::pair()?;
    let transferred = reader.try_clone()?;
    std::thread::Builder::new().name("bloblog-ipc-page".into()).spawn(
        move || -> io::Result<()> {
            let _permit = permit;
            let _credit = credit;
            await_reader(&mut writer, transferred)?;
            writer.write_all(&(entries.len() as u32).to_le_bytes())?;
            for entry in entries {
                let header = bloblog::EntryHeader::from_entry(&entry).map_err(io::Error::other)?;
                writer.write_all(&header.encode())?;
                writer.write_all(&entry.data)?;
            }
            Ok(())
        },
    )?;
    Ok(reader)
}

pub(super) fn read_page(mut reader: UnixStream) -> Result<Vec<bloblog::Entry>> {
    reader.write_all(&[1])?;
    let mut count = [0; 4];
    reader.read_exact(&mut count)?;
    let count = u32::from_le_bytes(count) as usize;
    if !(1..=bloblog::PAGE_ENTRIES).contains(&count) {
        return Err("invalid IPC bloblog page count".into());
    }
    let mut available = if count == 1 {
        crate::runtime::host::MAX_RETAINED_DATA_BYTES - size_of::<bloblog::Entry>()
    } else {
        bloblog::PAGE_BYTES - 4 - count * bloblog::ENTRY_HEADER_BYTES
    };
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let mut header = [0; bloblog::ENTRY_HEADER_BYTES];
        reader.read_exact(&mut header)?;
        let header = bloblog::EntryHeader::decode(&header)?;
        let length = header.length as usize;
        available =
            available.checked_sub(length).ok_or("IPC bloblog page exceeds memory credit")?;
        entries.push(header.entry(read_payload(&mut reader, length)?));
    }
    finish(&mut reader)?;
    bloblog::encoded_len(&entries)?;
    Ok(entries)
}
