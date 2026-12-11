//! Bloblog transfer shares the account connection and volume subscription.
use super::completion::Wake;
use crate::engine::Result;
use crate::network::ap::{ApConnection, operation::ServiceRequest, service_client as wire};
use crate::store::{
    Access, EntryId, Id, LocalStore, Session, bloblog, object_contract::Permission,
    volume_index::EntryAddress,
};
use std::sync::Arc;
use tokio::sync::Semaphore;

pub(crate) struct Received {
    pub data_changed: bool,
    pub receipt_changed: bool,
}

#[cfg(feature = "app-host")]
pub(crate) fn access(store: &LocalStore, volume: Id) -> Result<Access> {
    if store.volume(volume)?.owner == store.account().id {
        return Ok(Access::owner(store.account().id));
    }
    let session = store
        .sessions()?
        .into_iter()
        .find(|s| {
            (s.replica_volume() == volume) && store.session_denial(&s.id).is_ok_and(|d| d.is_none())
        })
        .ok_or("bloblog volume requires an authorized joined session")?;
    Ok(Access::session_version(store.account().id, session.id, session.resolved_build_id))
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
pub(crate) fn publish_request(
    volume: Id,
    log: EntryId,
    append_id: Id,
    session: Option<&Session>,
) -> Result<ServiceRequest> {
    Ok(ServiceRequest::PublishBloblog {
        append_id,
        log_id: log,
        operation_id: Id::generate()?.to_string(),
        volume_id: volume.to_string(),
        session_id: session.map(|s| s.id.clone()),
        build_id: session.map(|s| s.resolved_build_id.clone()),
    })
}

pub(crate) async fn catch_up_log(
    connection: &ApConnection,
    store: Arc<LocalStore>,
    volume: Id,
    log: EntryId,
    session: Option<&Session>,
    slots: Arc<Semaphore>,
    completion: Arc<Wake>,
) -> Result<bool> {
    let access = session.map_or_else(
        || Access::owner(store.account().id),
        |s| Access::session_version(store.account().id, &s.id, &s.resolved_build_id),
    );
    let permit = slots.clone().acquire_owned().await?;
    let initial_store = store.clone();
    let initial_access = access.clone();

    let mut cursor = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        remote_session(&initial_store, &initial_access, volume)?;
        initial_store.bloblog_checkpoint(&initial_access, volume, log)
    })
    .await??;
    let mut changed = false;
    loop {
        let request = ServiceRequest::GetBloblog {
            binary: true,
            operation_id: Id::generate()?.to_string(),
            volume_id: volume.to_string(),
            session_id: session.map(|s| s.id.clone()),
            build_id: session.map(|s| s.resolved_build_id.clone()),
            log_id: log,
            cursor: cursor.as_ref().map(ToString::to_string),
        };
        let received = wire::read_bloblog(connection, &request, &store).await?;
        received.receipt.cut()?;
        let page = received.receipt.page;
        let more = page.more;
        let after = cursor.replace(page.cursor.clone());
        let permit = slots.clone().acquire_owned().await?;
        let store = store.clone();
        let access = access.clone();
        let completion = completion.clone();

        changed |= tokio::task::spawn_blocking(move || {
            let _permit = permit;
            receive_page(
                &store,
                &access,
                EntryAddress { volume, entry: log },
                after.as_ref(),
                &page,
                received.staged.as_ref(),
                &completion,
            )
        })
        .await??;
        if !more {
            return Ok(changed);
        }
    }
}

/// The blocking owner must wake after commit even if its async waiter was canceled.
pub(crate) fn receive_entries(
    store: &LocalStore,
    access: &Access,
    volume: Id,
    log: EntryId,
    entries: &[bloblog::Entry],
    receipt: bloblog::ApReceipt<'_>,
    completion: &Wake,
) -> crate::store::Result<bool> {
    let result = store.bloblog_receive_ap(access, volume, log, entries, receipt);
    // An error can follow a committed backing update but failed readiness bookkeeping.
    if !matches!(result, Ok(false)) {
        completion.notify();
    }
    result
}

fn receive_page(
    store: &LocalStore,
    access: &Access,
    address: EntryAddress,
    after: Option<&bloblog::Cursor>,
    page: &bloblog::Page,
    staged: Option<&bloblog::StagedEntry>,
    completion: &Wake,
) -> crate::store::Result<bool> {
    let EntryAddress { volume, entry: log } = address;
    let receipt = bloblog::ApReceipt::Page { after, cursor: &page.cursor, more: page.more };
    let result = if let Some(staged) = staged {
        store.receive_staged_bloblog(access, volume, log, staged, receipt)
    } else {
        store.bloblog_receive_ap(access, volume, log, &page.entries, receipt)
    };
    if !matches!(result, Ok(false)) {
        completion.notify();
    }
    let data_changed = result?;
    if store.bloblog_set_checkpoint_changed(access, volume, log, &page.cursor)? {
        // The admitted blocking owner outlives a canceled async waiter. Wake
        // after commit, before any later network page or aggregate can wait.
        completion.notify();
    }
    Ok(data_changed)
}

/// Visit bounded index pages; each append log owns its checkpoint and backing.
/// Called only at initialization, reconnect or an explicit stream gap.
pub(crate) async fn catch_up(
    connection: &ApConnection,
    store: Arc<LocalStore>,
    volume: Id,
    session: Option<&Session>,
    slots: Arc<Semaphore>,
    completion: Arc<Wake>,
) -> Result<bool> {
    let access = session.map_or_else(
        || Access::owner(store.account().id),
        |s| Access::session_version(store.account().id, &s.id, &s.resolved_build_id),
    );
    let mut after = None;
    let mut changed = false;
    loop {
        let worker_store = store.clone();
        let worker_access = access.clone();
        let permit = slots.clone().acquire_owned().await?;
        let page = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut page = worker_store.entries(&worker_access, volume, after, 64)?;
            let mut permitted = Vec::with_capacity(page.entries.len());
            for entry in page.entries {
                if entry.deleted
                    || entry.protocol != Some(crate::store::volume_index::DatabaseProtocol::BlobLog)
                {
                    continue;
                }
                match worker_store.entry(&worker_access, volume, entry.id) {
                    Ok(_) => permitted.push(entry),
                    Err(crate::store::Error::AccessDenied(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            page.entries = permitted;
            Ok::<_, crate::store::Error>(page)
        })
        .await??;
        for entry in page.entries {
            if !entry.deleted
                && entry.protocol == Some(crate::store::volume_index::DatabaseProtocol::BlobLog)
            {
                changed |= catch_up_log(
                    connection,
                    store.clone(),
                    volume,
                    entry.id,
                    session,
                    slots.clone(),
                    completion.clone(),
                )
                .await?;
            }
        }
        let Some(next) = page.next else {
            return Ok(changed);
        };
        after = Some(next);
    }
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
pub(crate) struct CallBoundary {
    pub connection: Option<Arc<ApConnection>>,
    pub lease: Arc<Lease>,
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
mod order;
#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
mod outbox;

#[derive(Default)]
pub(crate) struct Calls {
    pub(crate) publisher: std::sync::Mutex<std::sync::Weak<super::publisher::Publisher>>,
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    active: std::sync::atomic::AtomicUsize,
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    order: order::Queue,
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    append_preparation: tokio::sync::Mutex<()>,
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    queued: tokio::sync::Notify,
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    receipts: std::sync::Mutex<std::collections::BTreeMap<u64, Arc<tokio::sync::Notify>>>,
    preparations: std::sync::Mutex<std::collections::VecDeque<Preparation>>,
    prepared: std::sync::Mutex<Vec<Prepared>>,
}

pub(crate) enum Limit {
    Calls = bloblog::MAX_CONCURRENT_UPLOADS as isize,
    Prepared = 64,
}

struct Prepared {
    connection: std::sync::Weak<ApConnection>,
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    volume: Id,
    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    session: Option<(String, String)>,
}

pub(crate) struct Preparation {
    pub connection: Arc<ApConnection>,
    pub volume: Id,
    pub session: Option<Session>,
    permission: Permission,
    reply: tokio::sync::oneshot::Sender<crate::runtime::host::HostResult<()>>,
}

impl Preparation {
    pub(crate) fn canceled(&self) -> bool {
        self.reply.is_closed()
    }

    pub(crate) fn finish(self, calls: &Calls, result: Result<()>) {
        use playbit_api::abi::syscall::Error;
        let result = result
            .map_err(|error| operation_error(error.as_ref(), self.permission))
            .and_then(|()| {
                let mut prepared = calls.prepared.lock().map_err(|_| Error::Internal)?;
                prepared.retain(|item| {
                    item.connection.upgrade().is_some_and(|connection| !connection.is_closed())
                });
                if prepared.len() == Limit::Prepared as usize {
                    prepared.remove(0);
                }
                prepared.push(Prepared {
                    connection: Arc::downgrade(&self.connection),
                    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
                    volume: self.volume,
                    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
                    session: self.session.map(|session| (session.id, session.resolved_build_id)),
                });
                Ok(())
            });
        let _ = self.reply.send(result);
    }
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
pub(crate) struct Lease {
    pub(crate) draining: tokio::sync::watch::Sender<bool>,
    calls: Arc<Calls>,
    pub(crate) persisted: Arc<std::sync::atomic::AtomicBool>,
    append: Option<u64>,
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(ticket) = self.append {
            self.calls.order.remove(ticket);
        }
        if !self.persisted.load(std::sync::atomic::Ordering::Acquire) {
            self.calls.active.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

impl Calls {
    pub(crate) fn needs_preparation(&self) -> bool {
        self.preparations.lock().is_ok_and(|requests| !requests.is_empty())
    }

    pub(crate) fn take_preparation(&self) -> Result<Option<Preparation>> {
        Ok(self.preparations.lock().map_err(|_| "bloblog preparation lock poisoned")?.pop_front())
    }

    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    async fn prepare(
        &self,
        connection: &Arc<ApConnection>,
        volume: Id,
        session: Option<&Session>,
        permission: Permission,
        completion: &super::completion::Wake,
    ) -> crate::runtime::host::HostResult<()> {
        use playbit_api::abi::syscall::Error;
        {
            let prepared = self.prepared.lock().map_err(|_| Error::Internal)?;
            if prepared.iter().any(|item| {
                item.volume == volume
                    && item
                        .connection
                        .upgrade()
                        .is_some_and(|previous| Arc::ptr_eq(&previous, connection))
                    && item.session.as_ref().map(|(id, build)| (id.as_str(), build.as_str()))
                        == session.map(|session| {
                            (session.id.as_str(), session.resolved_build_id.as_str())
                        })
            }) {
                return Ok(());
            }
        }
        let (reply, receive) = tokio::sync::oneshot::channel();
        {
            let mut requests = self.preparations.lock().map_err(|_| Error::Internal)?;
            requests.retain(|request| !request.canceled());
            if requests.len() == Limit::Calls as usize {
                return Err(Error::LimitExceeded);
            }
            requests.push_back(Preparation {
                connection: connection.clone(),
                volume,
                session: session.cloned(),
                permission,
                reply,
            });
        }
        completion.notify();
        tokio::time::timeout(std::time::Duration::from_secs(30), receive)
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?
    }

    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    async fn prepare_append(
        &self,
        connection: &Arc<ApConnection>,
        volume: Id,
        session: Option<&Session>,
        completion: &Wake,
    ) -> crate::runtime::host::HostResult<()> {
        use playbit_api::abi::syscall::Error;
        // The publisher owns one outstanding fence. Release it before payload transfer.
        let _preparing = self.append_preparation.lock().await;
        self.prepare(connection, volume, session, Permission::Write, completion).await?;
        let publisher = self
            .publisher
            .lock()
            .map_err(|_| Error::Internal)?
            .upgrade()
            .ok_or(Error::Unavailable)?;
        let mut volumes = vec![volume];
        if let Some(session) = session
            && session.replica_volume() != volume
        {
            volumes.push(session.replica_volume());
        }
        tokio::time::timeout(std::time::Duration::from_secs(30), publisher.fence(&volumes))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    #[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
    pub(crate) fn admit(
        self: &Arc<Self>,
        call: &crate::runtime::host::DataCall,
    ) -> crate::runtime::host::HostResult<Arc<Lease>> {
        use crate::runtime::host::DataOperation;
        use playbit_api::abi::syscall::Error;
        self.active
            .try_update(
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
                |count| (count < Limit::Calls as usize).then_some(count + 1),
            )
            .map_err(|_| Error::LimitExceeded)?;
        let mut lease = Lease {
            calls: self.clone(),
            append: None,
            persisted: Default::default(),
            draining: tokio::sync::watch::channel(false).0,
        };
        match &call.operation {
            DataOperation::BloblogAppend { .. } => {
                lease.append = Some(self.order.admit()?);
            }
            DataOperation::BloblogReadChunk { .. }
            | DataOperation::BloblogRead { .. }
            | DataOperation::InspectBloblog { .. } => {}
            _ => return Err(Error::Unsupported),
        }
        Ok(Arc::new(lease))
    }
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
pub(crate) async fn execute(
    connection: Option<Arc<ApConnection>>,
    store: Arc<LocalStore>,
    access: Access,
    call: crate::runtime::host::DataCall,
    lease: Arc<Lease>,
    completion: Option<Arc<super::completion::Wake>>,
) -> crate::runtime::host::HostResult<crate::runtime::host::DataResult> {
    use crate::runtime::host::{DataOperation, DataResult};
    use playbit_api::abi::syscall::Error;
    let volume = Id::from_bytes(call.volume);
    let chunk = match &call.operation {
        DataOperation::BloblogReadChunk { offset, .. } => Some(*offset),
        _ => None,
    };
    let inspect = matches!(call.operation, DataOperation::InspectBloblog { .. });
    match call.operation {
        DataOperation::BloblogAppend { log, append_id, blobs } => {
            let completion = completion.ok_or(Error::Unavailable)?;
            let log = EntryId::from_bytes(log).map_err(crate::runtime::store_bridge::error)?;
            let append_id = Id::from_bytes(append_id);
            let ticket = lease.append.ok_or(Error::Internal)?;
            lease.calls.order.turn(ticket).await;
            let local = store.clone();
            let admission = lease.clone();
            let (cursor, sequence) = tokio::task::spawn_blocking(move || {
                let mut access = access;
                remote_session(&local, &access, volume)?;
                if access.build_id().is_none()
                    && let Some(id) = access.session_id()
                {
                    access.pin_bloblog_build(&local.session(id)?.resolved_build_id);
                }
                let intent =
                    crate::store::bloblog_outbox::Append { access, volume, log, append: append_id };
                let queued = local.enqueue_bloblog(intent, &blobs)?;
                // Receipt waiters keep a handle but release the local admission slot.
                admission.calls.active.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                admission.persisted.store(true, std::sync::atomic::Ordering::Release);
                admission.calls.order.remove(ticket);
                admission.calls.queued.notify_one();
                completion.notify();
                Ok::<_, crate::store::Error>(queued)
            })
            .await
            .map_err(|_| Error::Internal)?
            .map_err(crate::runtime::store_bridge::error)?;
            if sequence != 0 {
                let receipt = lease
                    .calls
                    .receipts
                    .lock()
                    .map_err(|_| Error::Internal)?
                    .entry(sequence)
                    .or_default()
                    .clone();
                let mut draining = lease.draining.subscribe();
                loop {
                    let changed = receipt.notified();
                    let local = store.clone();
                    let outcome = tokio::task::spawn_blocking(move || {
                        local.bloblog_confirmed(volume, log, append_id, sequence)
                    })
                    .await
                    .map_err(|_| Error::Internal)?;
                    if !matches!(outcome, Ok(false)) {
                        lease.calls.notify_receipt(sequence);
                        outcome.map_err(crate::runtime::store_bridge::error)?;
                        break;
                    }
                    tokio::select! {
                        _ = changed => {},
                        _ = draining.wait_for(|closing| *closing) => return Err(Error::Closed),
                    }
                }
            }
            Ok(DataResult::BloblogAppended(cursor))
        }
        DataOperation::BloblogRead { log, cursor }
        | DataOperation::BloblogReadChunk { log, cursor, .. }
        | DataOperation::InspectBloblog { log, cursor } => {
            let log = EntryId::from_bytes(log).map_err(crate::runtime::store_bridge::error)?;
            read(
                connection,
                store,
                access,
                Read {
                    address: crate::store::volume_index::EntryAddress { volume, entry: log },
                    cursor,
                    allow_cached_end: inspect,
                    chunk,
                },
                lease,
                completion,
            )
            .await
        }
        _ => Err(Error::Unsupported),
    }
}

fn remote_session(
    store: &LocalStore,
    access: &Access,
    volume: Id,
) -> crate::store::Result<Option<Session>> {
    store.require_replication_supported(volume)?;
    if access.session_id().is_some() {
        let target = store.volume(volume)?;
        if target.personal && target.owner == store.account().id {
            return Ok(None);
        }
    }
    if let Some(id) = access.session_id()
        && store.is_local_session(id)?
        && store.session(id)?.shared_volume.is_none()
    {
        return Err(crate::store::Error::Unsupported("this app session has no AP-enabled root"));
    }

    let mut session = access.session_id().map(|id| store.session(id)).transpose()?;
    if let Some(session) = &session
        && session.is_distinct_world(volume)
    {
        if store.volume(volume)?.owner == store.account().id {
            return Ok(None);
        }
        // The guest keeps its session/build on the ordinary bloblog operation.
        // The local binding and the AP independently require current World access.
        session.validate_publisher_world(volume)?;
        store.admit_binding(access, volume)?;
    }
    if let Some(session) = &mut session
        && let Some(build) = access.build_id()
    {
        session.resolved_build_id = build.to_owned();
    }
    Ok(session)
}

fn operation_error(
    error: &(dyn std::error::Error + 'static),
    permission: Permission,
) -> playbit_api::abi::syscall::Error {
    use playbit_api::abi::syscall::Error;
    if let Some(error) = error.downcast_ref::<crate::store::Error>() {
        return crate::runtime::store_bridge::error_ref(error);
    }
    // Session preparation turns a verified write revocation into a store error above.
    match error.downcast_ref::<crate::network::ap::service::ServiceFailure>() {
        Some(failure)
            if permission == Permission::Read
                && (failure.denial().is_some() || failure.code() == "access_denied") =>
        {
            Error::AccessDenied
        }
        _ => Error::Unavailable,
    }
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
struct Read {
    address: crate::store::volume_index::EntryAddress,
    cursor: Option<bloblog::Cursor>,
    allow_cached_end: bool,
    chunk: Option<u64>,
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
impl Read {
    fn local(
        &self,
        store: &LocalStore,
        access: &Access,
    ) -> crate::store::Result<(crate::runtime::host::DataResult, bool)> {
        use crate::runtime::host::DataResult;
        let volume = self.address.volume;
        let log = self.address.entry;
        if let Some(offset) = self.chunk {
            let frame =
                store.bloblog_guest_read(access, volume, log, self.cursor.as_ref(), offset)?;
            let empty = playbit_api::abi::bloblog::decode_page(&frame)
                .map_err(|_| crate::store::Error::corrupt("invalid guest log frame"))?
                .entries
                .len()
                == 0;
            return Ok((DataResult::BloblogFrame(frame), empty));
        }
        let page = store.bloblog_get_limited(
            access,
            volume,
            log,
            self.cursor.as_ref(),
            crate::runtime::host::MAX_RETAINED_DATA_BYTES as u64,
        )?;
        let empty = page.entries.is_empty();
        Ok((DataResult::BloblogPage(page), empty))
    }
}

#[cfg(any(feature = "native-runtime", feature = "wasm-runtime"))]
async fn read(
    connection: Option<Arc<ApConnection>>,
    store: Arc<LocalStore>,
    access: Access,
    read: Read,
    lease: Arc<Lease>,
    completion: Option<Arc<super::completion::Wake>>,
) -> crate::runtime::host::HostResult<crate::runtime::host::DataResult> {
    use crate::runtime::host::DataResult;
    use playbit_api::abi::syscall::Error;
    let crate::store::volume_index::EntryAddress { volume, entry: log } = read.address;
    let read = Arc::new(read);
    loop {
        let local = store.clone();
        let authority = access.clone();
        let request = read.clone();
        let retained = lease.clone();
        let (page, checkpoint, session) = tokio::task::spawn_blocking(move || {
            let _lease = retained;
            let (page, empty) = request.local(&local, &authority)?;
            if !empty {
                return Ok((Some(page), None, None));
            }
            let checkpoint = local.bloblog_checkpoint(&authority, volume, log)?;
            Ok::<_, crate::store::Error>((
                None,
                checkpoint,
                remote_session(&local, &authority, volume)?,
            ))
        })
        .await
        .map_err(|_| Error::Internal)?
        .map_err(crate::runtime::store_bridge::error)?;
        if let Some(page) = page {
            return Ok(page);
        }
        // The local cursor and current read authority were checked above. Only
        // the inspector can accept this tail without confirmation from the AP.
        if read.allow_cached_end && connection.is_none() {
            return Ok(DataResult::BloblogCachedEnd);
        }
        let connection = connection.as_ref().ok_or(Error::Unavailable)?;
        lease
            .calls
            .prepare(
                connection,
                volume,
                session.as_ref(),
                Permission::Read,
                completion.as_deref().ok_or(Error::Unavailable)?,
            )
            .await?;
        let request = ServiceRequest::GetBloblog {
            binary: true,
            operation_id: Id::generate().map_err(crate::runtime::store_bridge::error)?.to_string(),
            volume_id: volume.to_string(),
            log_id: log,
            session_id: session.as_ref().map(|s| s.id.clone()),
            build_id: session.as_ref().map(|s| s.resolved_build_id.clone()),
            cursor: checkpoint.as_ref().map(ToString::to_string),
        };
        let received = wire::read_bloblog(connection, &request, &store)
            .await
            .map_err(|error| operation_error(error.as_ref(), Permission::Read))?;
        received.receipt.cut().map_err(crate::runtime::store_bridge::error)?;
        let page = received.receipt.page;
        let more = page.more;
        let local = store.clone();
        let authority = access.clone();
        let request = read.clone();
        let retained = lease.clone();
        let completion = completion.as_ref().ok_or(Error::Unavailable)?.clone();
        let (page, empty) = tokio::task::spawn_blocking(move || {
            let _lease = retained;
            receive_page(
                &local,
                &authority,
                EntryAddress { volume, entry: log },
                checkpoint.as_ref(),
                &page,
                received.staged.as_ref(),
                &completion,
            )?;
            request.local(&local, &authority)
        })
        .await
        .map_err(|_| Error::Internal)?
        .map_err(crate::runtime::store_bridge::error)?;
        if !empty || !more {
            return Ok(page);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert successful fixture operations.")]
mod tests {
    use super::*;

    #[test]
    fn read_refusals_cannot_settle_an_append_during_preparation() {
        use crate::network::ap::{
            operation::{ServiceDenial, ServiceResponse},
            service,
        };
        use playbit_api::abi::syscall::Error;

        let operation = Id::generate().unwrap().to_string();
        let denial = ServiceDenial::ParticipantRevoked {
            account_id: Id::generate().unwrap(),
            volume_id: Id::generate().unwrap(),
            session_id: None,
            build_id: None,
        };
        for (code, denial) in [("access_denied", None), ("operation_failed", Some(denial))] {
            let response = ServiceResponse {
                timing: Default::default(),
                ok: false,
                operation_id: operation.clone(),
                code: Some(code.into()),
                error: Some("access denied".into()),
                denial,
                data: None,
            };
            let error = service::validated_response(response, &operation).unwrap_err();
            assert_eq!(operation_error(error.as_ref(), Permission::Read), Error::AccessDenied);
            assert_eq!(operation_error(error.as_ref(), Permission::Write), Error::Unavailable);
        }
        let verified = crate::store::Error::AccessDenied("session participant revoked");
        assert_eq!(operation_error(&verified, Permission::Write), Error::AccessDenied);
    }

    #[test]
    fn paged_data_commit_wakes_even_when_checkpoint_bookkeeping_fails() {
        // A wrong-log checkpoint fails after the entries commit. The actual page
        // apply must still notify, while a subsequent identical receipt stays idle.
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let access = Access::owner(store.account().id);
        let volume = store.create_volume("Paged data", true).unwrap().id;
        let log = store.create_bloblog(&access, volume, "Edits").unwrap().id;
        let other = store.create_bloblog(&access, volume, "Other").unwrap().id;
        let entries = bloblog::append_entries(
            store.account().id,
            volume,
            log,
            Id::generate().unwrap(),
            &[b"committed before checkpoint failure".to_vec()],
        )
        .unwrap();
        let cursor = store.bloblog_get(&access, volume, other, None).unwrap().cursor;
        let page = bloblog::Page { entries, cursor, more: false };
        let completion = super::super::completion::Completion::unix().unwrap();
        let before = store.delivery_revision();
        assert!(
            receive_page(
                &store,
                &access,
                EntryAddress { volume, entry: log },
                None,
                &page,
                None,
                &completion.wake
            )
            .is_err()
        );
        assert!(completion.drain().unwrap());
        assert!(store.delivery_scope_revision(before, &[volume]).1.is_some());
        assert_eq!(store.bloblog_get(&access, volume, log, None).unwrap().entries, page.entries);
        let page = store.bloblog_get(&access, volume, log, None).unwrap();
        assert!(
            !receive_page(
                &store,
                &access,
                EntryAddress { volume, entry: log },
                None,
                &page,
                None,
                &completion.wake
            )
            .unwrap()
        );
        assert!(completion.drain().unwrap(), "the new checkpoint still wakes its consumer");
        assert!(
            !receive_page(
                &store,
                &access,
                EntryAddress { volume, entry: log },
                None,
                &page,
                None,
                &completion.wake
            )
            .unwrap()
        );
        assert!(!completion.drain().unwrap(), "identical data and receipt stay idle");
    }

    #[test]
    fn detached_append_cache_owner_wakes_after_its_data_commit() {
        // Gate the same receive boundary used by the detached append cache, drop
        // its async handle, then require a fresh wake after the blocking commit.
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(LocalStore::open(directory.path()).unwrap());
        let access = Access::owner(store.account().id);
        let volume = store.create_volume("Late append cache", true).unwrap().id;
        let log = store.create_bloblog(&access, volume, "Edits").unwrap().id;
        let entries = bloblog::append_entries(
            store.account().id,
            volume,
            log,
            Id::generate().unwrap(),
            &[b"committed append".to_vec()],
        )
        .unwrap();
        let completion = super::super::completion::Completion::unix().unwrap();
        let before = store.delivery_revision();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (started, start) = std::sync::mpsc::sync_channel(0);
        let (release, released) = std::sync::mpsc::sync_channel(0);
        let (finished, finish) = std::sync::mpsc::sync_channel(1);
        let worker_store = store.clone();
        let wake = completion.wake.clone();
        let deadline = std::time::Duration::from_secs(5);
        let task = runtime.spawn_blocking(move || {
            started.send(()).unwrap();
            released.recv_timeout(deadline).unwrap();
            let result = receive_entries(
                &worker_store,
                &access,
                volume,
                log,
                &entries,
                bloblog::ApReceipt::Batch,
                &wake,
            );
            finished.send(result).unwrap();
        });
        start.recv_timeout(deadline).unwrap();
        drop(task);
        completion.wake.notify();
        assert!(completion.drain().unwrap());
        release.send(()).unwrap();
        assert!(finish.recv_timeout(deadline).unwrap().unwrap());
        assert!(completion.drain().unwrap(), "late data owner must deliver a new wake");
        assert!(store.delivery_scope_revision(before, &[volume]).1.is_some());
    }

    #[cfg(all(target_os = "macos", feature = "process"))]
    #[test]
    fn cancelled_catch_up_waiter_cannot_lose_a_late_checkpoint_wake() {
        // Gate the actual blocking page owner before commit, drop its async
        // waiter, and consume the earlier terminal wake. The surviving apply
        // must then wake Size itself, independently of a network continuation.
        let directory = tempfile::tempdir().unwrap();
        let mut engine = crate::engine::Engine::open(directory.path()).unwrap();
        let store = engine.services.store.clone();
        let access = Access::owner(store.account().id);
        let volume = store.create_volume("Cancelled catch-up", true).unwrap().id;
        let log = store.create_bloblog(&access, volume, "Edits").unwrap().id;
        store.bloblog_put(&access, volume, log, &[vec![7; bloblog::INLINE_BYTES + 1]]).unwrap();
        let page = store.bloblog_get(&access, volume, log, None).unwrap();
        let (started, start) = std::sync::mpsc::sync_channel(0);
        let (release, released) = std::sync::mpsc::sync_channel(0);
        let (finished, finish) = std::sync::mpsc::sync_channel(1);
        let worker_store = store.clone();
        let worker_access = access.clone();
        let worker_page = page.clone();
        let worker_completion = engine.completion.wake.clone();
        let deadline = std::time::Duration::from_secs(5);
        let task = engine.network.runtime.spawn_blocking(move || {
            started.send(()).unwrap();
            released.recv_timeout(deadline).unwrap();
            let result = receive_page(
                &worker_store,
                &worker_access,
                EntryAddress { volume, entry: log },
                None,
                &worker_page,
                None,
                &worker_completion,
            );
            finished.send(result).unwrap();
        });
        start.recv_timeout(deadline).unwrap();
        drop(task);
        engine.completion.wake.notify();
        engine.complete_background().unwrap();
        let before = engine.change_token();
        let receipt = store.delivery_provider_revision(None, None).0;
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let bytes = store.payload_size(&access, volume, Some(log), &cancelled).unwrap();
        release.send(()).unwrap();
        assert!(!finish.recv_timeout(deadline).unwrap().unwrap());
        assert!(store.payload_size(&access, volume, Some(log), &cancelled).unwrap() > bytes);
        assert_ne!(store.delivery_provider_revision(None, None).0, receipt);
        engine.complete_background().unwrap();
        assert_ne!(engine.change_token(), before, "blocking receipt owner must wake after commit");
        assert!(engine.network.received.drain().is_empty());
        assert!(
            !receive_page(
                &store,
                &access,
                EntryAddress { volume, entry: log },
                None,
                &page,
                None,
                &engine.completion.wake
            )
            .unwrap()
        );
        assert!(!engine.completion.drain().unwrap(), "identical page must not wake again");
    }

    #[test]
    fn catch_up_page_distinguishes_checkpoint_receipts_from_guest_data() {
        // A large committed echo reaches the paged hint path. Exercise
        // its actual blocking apply stage, preserving the separate body result.
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStore::open(directory.path()).unwrap();
        let access = Access::owner(store.account().id);
        let volume = store.create_volume("Paged echo", true).unwrap().id;
        let log = store.create_bloblog(&access, volume, "Edits").unwrap().id;
        store.bloblog_put(&access, volume, log, &[vec![7; bloblog::INLINE_BYTES + 1]]).unwrap();
        let page = store.bloblog_get(&access, volume, log, None).unwrap();
        let delivery = store.delivery_revision();
        let publications = store.publication_generation();
        let receipt = store.delivery_provider_revision(None, None).0;
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let before = store.payload_size(&access, volume, Some(log), &cancelled).unwrap();
        let completion = super::super::completion::Completion::unix().unwrap();
        assert!(
            !receive_page(
                &store,
                &access,
                EntryAddress { volume, entry: log },
                None,
                &page,
                None,
                &completion.wake
            )
            .unwrap()
        );
        assert!(completion.drain().unwrap());
        assert!(store.payload_size(&access, volume, Some(log), &cancelled).unwrap() > before);
        assert_eq!(store.delivery_revision(), delivery);
        assert_eq!(store.publication_generation(), publications);
        assert_ne!(store.delivery_provider_revision(None, None).0, receipt);
        assert_eq!(store.delivery_provider_revision(receipt, Some(&[volume])).1, None);
        assert_eq!(store.bloblog_get(&access, volume, log, None).unwrap().entries, page.entries);
        let receipt = store.delivery_provider_revision(None, None).0;
        assert!(
            !receive_page(
                &store,
                &access,
                EntryAddress { volume, entry: log },
                None,
                &page,
                None,
                &completion.wake
            )
            .unwrap()
        );
        assert!(!completion.drain().unwrap());
        assert_eq!(store.delivery_provider_revision(None, None).0, receipt);
    }
}
