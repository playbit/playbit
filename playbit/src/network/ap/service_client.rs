//! Typed service requests and multiplexed data frames on an existing AP connection.
use crate::network::ap::{
    ApConnection, ApReceiveStream, ApSendStream, ApStream, Frame, frame_type, operation::*,
};

use crate::store::bloblog;

use super::service;
pub use super::service::Result;

#[derive(Debug)]
pub(crate) struct SharedServiceUpgradeRequired;
impl std::fmt::Display for SharedServiceUpgradeRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(service::SHARED_SERVICE_UPGRADE_REQUIRED)
    }
}
impl std::error::Error for SharedServiceUpgradeRequired {}

pub async fn begin(connection: &ApConnection, request: &ServiceRequest) -> Result<ApStream> {
    begin_with_features(connection, request, service::required_features(request)).await
}

pub(crate) async fn require_features(
    connection: &ApConnection,
    required_features: &[&str],
) -> Result<()> {
    service::validate_features(required_features)?;
    if required_features.is_empty() {
        return Ok(());
    }
    let description = connection.describe().await?;
    if let Some(feature) = required_features
        .iter()
        .copied()
        .find(|name| !description.features.iter().any(|supported| supported == name))
    {
        if service::SHARED_REGISTRATION_FEATURES.contains(&feature) {
            return Err(SharedServiceUpgradeRequired.into());
        }
        return Err("required AP feature is unavailable".into());
    }
    Ok(())
}

pub async fn begin_with_features(
    connection: &ApConnection,
    request: &ServiceRequest,
    required_features: &[&str],
) -> Result<ApStream> {
    require_features(connection, required_features).await?;
    let optional_operation = match request {
        ServiceRequest::RegisterFileProviderAccountPush { .. } => {
            Some(("register_file_provider_account_push", "account File Provider push"))
        }
        ServiceRequest::InvalidateFileProviderAccountPush { .. } => {
            Some(("invalidate_file_provider_account_push", "account File Provider push"))
        }
        ServiceRequest::SetAppBuildNotes { .. } => {
            Some(("set_app_build_notes", "editing release notes"))
        }
        _ => None,
    };
    if let Some((operation, label)) = optional_operation {
        let description = connection.describe().await?;
        if !description.operations.iter().any(|supported| supported == operation) {
            return Err(format!("{label} is unavailable on this AP server").into());
        }
    }
    let _timing = crate::trace::Interval::new("ap.request_send");
    let frame = service::request_with_features(request, required_features)?;
    let mut stream = connection.open_stream().await?;
    stream.send(&frame).await?;
    Ok(stream)
}

pub async fn response(stream: &mut ApStream, operation_id: &str) -> Result<ServiceResponse> {
    let _timing = crate::trace::Interval::new("ap.response_wait");
    service::response(stream.answer().await?, operation_id)
}

pub(crate) async fn request_response(
    stream: &mut ApStream,
    request: &ServiceRequest,
) -> Result<ServiceResponse> {
    // AP charges escaped notes or encoded history rows. The wire body also
    // includes timing, the service envelope, app identity or page cursor, and JSON punctuation.
    const OVERHEAD: usize = super::timing::MAX_ENCODED_BYTES + 1024;
    let limit = match request {
        // One current encrypted account envelope in unpadded base64url.
        ServiceRequest::CompareAccountRecord { .. } => {
            crate::store::account::MAX_ENVELOPE_BYTES.div_ceil(3) * 4 + OVERHEAD
        }
        ServiceRequest::GetApp { .. } | ServiceRequest::SetAppBuildNotes { .. } => {
            MAX_APP_NOTES_BYTES + OVERHEAD
        }
        ServiceRequest::ListAppBuilds { .. } => APP_BUILD_PAGE_BYTES + OVERHEAD,
        _ => return response(stream, request.operation_id()).await,
    };
    let _timing = crate::trace::Interval::new("ap.response_wait");
    service::response(stream.answer_with_body_limit(limit).await?, request.operation_id())
}

/// Observe readiness on the existing AP connection; no periodic freshness reads.
pub async fn watch_invitation(
    connection: &ApConnection,
    request: &ServiceRequest,
) -> Result<ApStream> {
    if !matches!(request, ServiceRequest::WatchInvitation { .. }) {
        return Err("invitation subscription requires WatchInvitation".into());
    }
    tokio::time::timeout(connection.response_timeout(), async {
        let mut stream = begin(connection, request).await?;
        service::response(stream.receive_with_body_limit(4096).await?, request.operation_id())?;
        Ok(stream)
    })
    .await
    .map_err(|_| crate::network::ap::ClientError::ResponseTimeout)?
}

pub async fn receive_invitation(stream: &mut ApStream) -> Result<InvitationStatus> {
    let body = service::data(stream.receive_with_body_limit(4096).await?)?;
    Ok(serde_json::from_slice(&body)?)
}

struct PageReader<'a> {
    stream: &'a mut ApStream,
    frame: Vec<u8>,
    offset: usize,
}

impl PageReader<'_> {
    async fn bytes(&mut self, length: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        while bytes.len() < length {
            if self.offset == self.frame.len() {
                let frame = self.stream.answer().await?;
                if frame.flags != 0 {
                    return Err("truncated bloblog page".into());
                }
                self.frame = service::data(frame)?;
                if self.frame.is_empty() {
                    return Err("empty bloblog page frame".into());
                }
                self.offset = 0;
            }
            let n = (length - bytes.len()).min(self.frame.len() - self.offset);
            if n > bytes.capacity() - bytes.len() {
                // Grow only as data arrives, up to the admitted entry length.
                let capacity = bytes.capacity().saturating_mul(2).max(bytes.len() + n).min(length);
                bytes.try_reserve_exact(capacity - bytes.len())?;
            }
            bytes.extend_from_slice(&self.frame[self.offset..self.offset + n]);
            self.offset += n;
        }
        Ok(bytes)
    }

    async fn entries(
        mut self,
        scratch: Option<&std::path::Path>,
    ) -> Result<(Vec<bloblog::Entry>, Option<bloblog::StagedEntry>)> {
        let count =
            u32::from_le_bytes(self.bytes(4).await?.try_into().expect("count width")) as usize;
        if !(1..=bloblog::PAGE_ENTRIES).contains(&count) {
            return Err("invalid bloblog page count".into());
        }
        let mut staged = None;
        let mut entries = Vec::with_capacity(count);
        let mut encoded = 4u64;
        for _ in 0..count {
            let bytes = self.bytes(bloblog::ENTRY_HEADER_BYTES).await?;
            let header = bloblog::EntryHeader::decode(
                bytes.as_slice().try_into().expect("entry header width"),
            )?;
            encoded += bloblog::ENTRY_HEADER_BYTES as u64 + u64::from(header.length);
            if count > 1 && encoded > bloblog::PAGE_BYTES as u64 {
                return Err("invalid bloblog page length".into());
            }
            if let Some(directory) = scratch
                && header.length as usize > bloblog::PAGE_BYTES
            {
                staged = Some(self.stage(directory, header).await?);
            } else {
                entries.push(header.entry(self.bytes(header.length as usize).await?));
            }
        }
        if self.offset != self.frame.len() {
            return Err("trailing bloblog page bytes".into());
        }
        bloblog::encoded_len(&entries)?;
        Ok((entries, staged))
    }

    async fn stage(
        &mut self,
        directory: &std::path::Path,
        header: bloblog::EntryHeader,
    ) -> Result<bloblog::StagedEntry> {
        let directory = directory.to_owned();
        let (send, mut receive) = tokio::sync::mpsc::channel(1);
        let writer = tokio::task::spawn_blocking(move || {
            bloblog::StagedEntry::receive(
                &directory,
                header,
                std::iter::from_fn(|| receive.blocking_recv()),
            )
        });
        let mut remaining = header.length as usize;
        while remaining != 0 {
            let size = remaining.min(256 * 1024);
            if send.send(self.bytes(size).await?).await.is_err() {
                break;
            }
            remaining -= size;
        }
        drop(send);
        Ok(writer.await??)
    }
}

pub(crate) struct BloblogRead {
    pub receipt: bloblog::ReplicaPage,
    #[cfg(feature = "connected-engine")]
    pub staged: Option<bloblog::StagedEntry>,
}

async fn bloblog_response(
    connection: &ApConnection,
    request: &ServiceRequest,
    scratch: Option<&std::path::Path>,
) -> Result<(ServiceResponse, BloblogRead)> {
    // A retained AP table can serve its original inline pages before format promotion.
    let mut request = request.clone();
    if let ServiceRequest::GetBloblog { binary, .. } = &mut request {
        if *binary {
            *binary = connection
                .describe()
                .await?
                .features
                .iter()
                .any(|name| name == service::BLOBLOG_OBJECTS);
        }
    } else {
        return Err("expected get_bloblog".into());
    }
    let mut stream = begin(connection, &request).await?;
    stream.finish()?;
    let mut frame = stream.answer().await?;
    let (binary, staged) = if frame.flags == 0 && frame.frame_type == frame_type::DIRECT {
        if !matches!(request, ServiceRequest::GetBloblog { binary: true, .. }) {
            return Err("unexpected binary bloblog response".into());
        }
        let reader = PageReader { stream: &mut stream, frame: service::data(frame)?, offset: 0 };
        let (entries, staged) = reader.entries(scratch).await?;
        frame = stream.answer().await?;
        (Some(entries), staged)
    } else {
        (None, None)
    };
    let mut response = service::response(frame, request.operation_id())?;
    let mut page: bloblog::ReplicaPage =
        serde_json::from_value(response.data.take().ok_or("missing bloblog page")?)?;
    if !page.page.entries.is_empty() && !bloblog::fits_released_batch(&page.page.entries) {
        return Err("invalid inline bloblog page".into());
    }
    if let Some(entries) = binary {
        if !page.page.entries.is_empty() {
            return Err("duplicate bloblog page data".into());
        }
        page.page.entries = entries;
    }
    let ServiceRequest::GetBloblog { volume_id, log_id, cursor, .. } = &request else {
        unreachable!()
    };
    let (volume, log, _, _, id) = bloblog::Cursor::fields(page.page.cursor.as_str())?;
    let tail = staged
        .as_ref()
        .map(|entry| (entry.header().log, entry.header().id))
        .or_else(|| page.page.entries.last().map(|e| (e.log, e.id)));
    if volume.to_string() != *volume_id
        || log != *log_id
        || tail.is_some_and(|pair| pair != (log, id))
        || (page.page.more
            && (tail.is_none() || cursor.as_deref() == Some(page.page.cursor.as_str())))
    {
        return Err("invalid bloblog page cursor".into());
    }
    Ok((
        response,
        BloblogRead {
            receipt: page,
            #[cfg(feature = "connected-engine")]
            staged,
        },
    ))
}

pub async fn get_bloblog(
    connection: &ApConnection,
    request: &ServiceRequest,
) -> Result<crate::store::bloblog::ReplicaPage> {
    Ok(bloblog_response(connection, request, None).await?.1.receipt)
}

#[cfg(feature = "connected-engine")]
pub(crate) async fn read_bloblog(
    connection: &ApConnection,
    request: &ServiceRequest,
    store: &crate::store::LocalStore,
) -> Result<BloblogRead> {
    let scratch = store.profile_path().join(crate::paths::STAGING);
    Ok(bloblog_response(connection, request, Some(&scratch)).await?.1)
}

pub async fn request(
    connection: &ApConnection,
    request: &ServiceRequest,
) -> Result<ServiceResponse> {
    if matches!(request, ServiceRequest::GetBloblog { binary: true, .. }) {
        let (mut response, page) = bloblog_response(connection, request, None).await?;
        response.data = Some(serde_json::to_value(page.receipt)?);
        return Ok(response);
    }
    let limit = match request {
        ServiceRequest::GetAppDisplay { .. } => Some(BUILD_DISPLAY_LIMIT),
        ServiceRequest::GetAccountDisplayNames { .. } => Some(ACCOUNT_DISPLAY_NAMES_RESPONSE_BYTES),
        _ => None,
    };
    if let Some(limit) = limit {
        return tokio::time::timeout(connection.response_timeout(), async {
            let mut stream = begin(connection, request).await?;
            stream.finish()?;
            service::response(stream.receive_with_body_limit(limit).await?, request.operation_id())
        })
        .await
        .map_err(|_| crate::network::ap::ClientError::ResponseTimeout)?;
    }
    let mut stream = begin(connection, request).await?;
    stream.finish()?;
    request_response(&mut stream, request).await
}

pub async fn send_data(stream: &mut ApStream, bytes: &[u8]) -> Result<()> {
    let _timing = crate::trace::Interval::new("ap.transfer_send");
    for chunk in bytes.chunks(256 * 1024) {
        stream.send(&Frame::new(frame_type::DIRECT, 0, [], SERVICE_DESTINATION, chunk)?).await?;
    }
    Ok(())
}

/// Wait for an unsolicited frame. A listener may sit here indefinitely, so this
/// read is deliberately unbounded; a transfer that expects the next frame of an
/// answer it already started must use `receive_transfer`.
pub async fn receive_data(stream: &mut ApStream) -> Result<Vec<u8>> {
    service::data(stream.receive().await?)
}

/// Wait for the next frame of a transfer this caller asked for. The AP having
/// answered the request does not mean it will keep sending: without a deadline
/// between frames it can stall a transfer indefinitely while the connection
/// stays alive.
pub async fn receive_transfer(stream: &mut ApStream) -> Result<Vec<u8>> {
    let _timing = crate::trace::Interval::new("ap.transfer_receive");
    service::data(stream.answer().await?)
}

/// One bounded namespace evidence frame follows an AP Index pull's kvdb Bye.
/// The caller verifies its digest and scope against the final authenticated receipt.
pub async fn receive_namespace_evidence(stream: &mut ApStream) -> Result<Vec<u8>> {
    service::data(
        stream
            .answer_with_body_limit(
                crate::store::volume_index::namespace::receipt::MAX_EVIDENCE_BYTES,
            )
            .await?,
    )
}

/// Establish delivery before bootstrap; the stream remains writable for a
/// checkpoint request after snapshot merge. Owner scope still requires AP authority.
pub async fn subscribe_replica(
    connection: &ApConnection,
    request: &ServiceRequest,
) -> Result<(ApStream, crate::network::ap::replication::SubscriptionAck)> {
    if !matches!(
        request,
        ServiceRequest::SubscribeReplica { .. }
            | ServiceRequest::SubscribeAccount { .. }
            | ServiceRequest::WorldReplica { request: WorldReplicaRequest::Subscribe { .. }, .. }
    ) {
        return Err("request is not a replica subscription".into());
    }
    let mut stream = begin(connection, request).await?;
    let response = response(&mut stream, request.operation_id()).await?;
    let ack: crate::network::ap::replication::SubscriptionAck = serde_json::from_value(
        response.data.ok_or("missing replica subscription acknowledgment")?,
    )?;
    ack.validate()?;
    Ok((stream, ack))
}

/// Send one actual delta and await its correlated durable acknowledgment.
/// The caller must run this outside local commit/render critical paths.
pub async fn publish_replica(
    connection: &ApConnection,
    request: &ServiceRequest,
    delta: &[u8],
) -> Result<crate::network::ap::replication::PublicationAck> {
    if !matches!(
        request,
        ServiceRequest::PublishReplica { .. }
            | ServiceRequest::PublishAccount { .. }
            | ServiceRequest::WorldReplica { request: WorldReplicaRequest::Publish { .. }, .. }
    ) {
        return Err("request is not a replica publication".into());
    }
    crate::network::ap::replication::validate_delta(delta)?;
    if matches!(request, ServiceRequest::WorldReplica { .. }) {
        require_features(connection, service::required_features(request)).await?;
    }
    publish_payload(connection, request, delta).await
}

/// Stream admission failed before any publication request could be sent.
#[derive(Debug)]
pub struct PublicationNotSent;
impl std::fmt::Display for PublicationNotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("publication connection is unavailable")
    }
}
impl std::error::Error for PublicationNotSent {}

async fn publish_payload(
    connection: &ApConnection,
    request: &ServiceRequest,
    delta: &[u8],
) -> Result<crate::network::ap::replication::PublicationAck> {
    tokio::time::timeout(connection.response_timeout(), async {
        let mut publication =
            PublicationStream { stream: begin(connection, request).await?, complete: false };
        send_data(&mut publication.stream, delta).await?;
        publication.stream.finish()?;
        publication.acknowledgment(request.operation_id(), connection.response_timeout()).await
    })
    .await
    .map_err(|_| crate::network::ap::ClientError::ResponseTimeout)?
}

struct PublicationStream {
    stream: ApStream,
    complete: bool,
}
impl PublicationStream {
    async fn acknowledgment(
        &mut self,
        operation_id: &str,
        timeout: std::time::Duration,
    ) -> Result<crate::network::ap::replication::PublicationAck> {
        let _timing = crate::trace::Interval::new("ap.response_wait");
        let frame =
            tokio::time::timeout(timeout, self.stream.receive_with_body_limit(4096)).await??;
        let response = service::response(frame, operation_id)?;
        let ack: crate::network::ap::replication::PublicationAck = serde_json::from_value(
            response.data.ok_or("missing durable publication acknowledgment")?,
        )?;
        ack.validate()?;
        self.complete = true;
        Ok(ack)
    }
}

/// AP cannot decode or commit the data frame until its final byte arrives.
#[cfg(all(
    feature = "connected-engine",
    any(feature = "native-runtime", feature = "wasm-runtime")
))]
pub(crate) struct BloblogUpload {
    publication: PublicationStream,
    last: u8,
    timeout: std::time::Duration,
}

#[cfg(all(
    feature = "connected-engine",
    any(feature = "native-runtime", feature = "wasm-runtime")
))]
impl BloblogUpload {
    pub(crate) async fn commit(
        mut self,
        operation_id: &str,
    ) -> Result<crate::network::ap::replication::PublicationAck> {
        self.publication.stream.write_frame_bytes(&[self.last]).await?;
        self.publication.stream.finish()?;
        self.publication.acknowledgment(operation_id, self.timeout).await
    }
}

#[cfg(all(
    feature = "connected-engine",
    any(feature = "native-runtime", feature = "wasm-runtime")
))]
pub(crate) async fn stage_bloblog(
    connection: &ApConnection,
    request: &ServiceRequest,
    bytes: &[u8],
) -> Result<BloblogUpload> {
    if !matches!(request, ServiceRequest::PublishBloblog { .. }) || bytes.len() < 4 {
        return Err("invalid bloblog publication".into());
    }
    let mut publication = PublicationStream {
        stream: open_bloblog(connection, request, bytes.len()).await?,
        complete: false,
    };
    let _transfer = crate::trace::Interval::new("ap.transfer_send");
    let (&last, prefix) = bytes.split_last().ok_or("empty bloblog publication")?;
    publication.stream.write_frame_bytes(&bloblog_header(bytes.len())?).await?;
    publication.stream.write_frame_bytes(prefix).await?;
    Ok(BloblogUpload { publication, last, timeout: bloblog_timeout(connection, bytes.len()) })
}

impl Drop for PublicationStream {
    fn drop(&mut self) {
        if !self.complete {
            self.stream.cancel();
        }
    }
}

/// CaughtUp arrives in ordinary stream order after earlier publications.
pub async fn replica_checkpoint(stream: &mut ApSendStream) -> Result<()> {
    stream
        .send(&Frame::new(
            frame_type::DIRECT,
            0,
            [],
            SERVICE_DESTINATION,
            crate::network::ap::replication::CHECKPOINT,
        )?)
        .await?;
    Ok(())
}

/// Receive one bounded event; the caller borrows it with ReplicaEvent::decode.
/// An idle subscription uses the existing unsolicited-read/liveness contract.
pub async fn receive_replica_event(stream: &mut ApReceiveStream) -> Result<Vec<u8>> {
    let bytes = service::data(
        stream.receive_with_body_limit(crate::network::ap::replication::MAX_EVENT_BYTES).await?,
    )?;
    crate::network::ap::replication::ReplicaEvent::decode(&bytes)?;
    Ok(bytes)
}

fn bloblog_header(length: usize) -> Result<Vec<u8>> {
    let mut header = Frame::new(frame_type::DIRECT, 0, [], SERVICE_DESTINATION, [])?.encode()?;
    if length <= super::MAX_FRAME_LEN - header.len() {
        let frame_length = (header.len() + length) as u32;
        header[..4].copy_from_slice(&frame_length.to_le_bytes());
    } else {
        header.clear();
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&(length as u64).to_le_bytes());
    }
    Ok(header)
}

/// Opaque bloblog batch on the existing volume publication transport.
pub async fn publish_bloblog(
    connection: &ApConnection,
    request: &ServiceRequest,
    bytes: &[u8],
) -> Result<crate::network::ap::replication::PublicationAck> {
    if !matches!(request, ServiceRequest::PublishBloblog { .. }) || bytes.len() < 4 {
        return Err("invalid bloblog publication".into());
    }
    let mut publication = PublicationStream {
        stream: open_bloblog(connection, request, bytes.len()).await?,
        complete: false,
    };
    publication.stream.write_frame_bytes(&bloblog_header(bytes.len())?).await?;
    publication.stream.write_frame_bytes(bytes).await?;
    publication.stream.finish()?;
    publication
        .acknowledgment(request.operation_id(), bloblog_timeout(connection, bytes.len()))
        .await
}

async fn open_bloblog(
    connection: &ApConnection,
    request: &ServiceRequest,
    length: usize,
) -> Result<ApStream> {
    let features: &[&str] = if length > service::BLOBLOG_INLINE_BYTES {
        &["bloblog-append-v1", service::BLOBLOG_OBJECTS]
    } else {
        &["bloblog-append-v1"]
    };
    require_features(connection, features).await?;
    let mut stream = tokio::time::timeout(connection.response_timeout(), connection.open_stream())
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .ok_or(PublicationNotSent)?;
    let frame = service::request_with_features(request, features)?;
    tokio::time::timeout(connection.response_timeout(), stream.send(&frame)).await??;
    Ok(stream)
}

fn bloblog_timeout(connection: &ApConnection, bytes: usize) -> std::time::Duration {
    connection.response_timeout()
        + std::time::Duration::from_secs((bytes as u64).div_ceil(1024 * 1024))
}
