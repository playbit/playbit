use super::*;
use crate::store::bloblog_outbox::{Refusal, Upload};
use std::{collections::BTreeMap, time::Duration};
use tokio::{sync::watch, task::JoinSet, time::Instant};

type Log = (Id, EntryId);

impl Calls {
    pub(super) fn notify_receipt(&self, sequence: u64) {
        if let Some(waiters) =
            self.receipts.lock().expect("append receipts poisoned").remove(&sequence)
        {
            waiters.notify_waiters();
        }
    }

    pub(crate) async fn publish_pending(
        self: Arc<Self>,
        transport: crate::engine::blob::BlobTransport,
        store: Arc<LocalStore>,
        wake: Arc<Wake>,
    ) {
        let mut retry = BTreeMap::<Log, (Instant, Duration)>::new();
        let mut active = BTreeMap::<u64, (Log, watch::Receiver<Option<bool>>)>::new();
        let mut jobs = JoinSet::new();
        loop {
            let queued = self.queued.notified();
            let now = Instant::now();
            let capacity = bloblog::MAX_CONCURRENT_UPLOADS - active.len();
            if capacity > 0 {
                let connection = transport.append_connection().await;
                let delayed = retry
                    .iter()
                    .filter(|(_, (at, _))| *at > now)
                    .map(|(key, _)| *key)
                    .collect::<std::collections::BTreeSet<_>>();
                let uploading = active.keys().copied().collect::<Vec<_>>();
                let local = store.clone();
                let rows = tokio::task::spawn_blocking(move || {
                    local.bloblog_uploads(
                        |seq, v, l| !uploading.contains(&seq) && !delayed.contains(&(v, l)),
                        capacity,
                    )
                })
                .await;
                let rows = match rows
                    .map_err(|error| error.to_string())
                    .and_then(|rows| rows.map_err(|error| error.to_string()))
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        crate::diagnostic!("Cannot read durable append queue: {error}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        continue;
                    }
                };
                for row in rows {
                    let seq = row.sequence;
                    let log = (row.intent.volume, row.intent.log);
                    let previous = active
                        .range(..seq)
                        .rev()
                        .find(|(_, (key, _))| *key == log)
                        .map(|(_, (_, receipt))| receipt.clone());
                    let (done, receipt) = watch::channel(None);
                    active.insert(seq, (log, receipt));
                    let calls = self.clone();
                    let local = store.clone();
                    let wake = wake.clone();
                    let connection = connection.clone();
                    jobs.spawn(async move {
                        let result = calls.upload(&connection, &local, &wake, row, previous).await;
                        done.send_replace(Some(result.is_ok()));
                        (seq, log, result)
                    });
                }
            }
            let next_retry = retry.values().filter(|(at, _)| *at > now).map(|(at, _)| *at).min();
            let finished = tokio::select! {
                _ = queued, if active.len() < bloblog::MAX_CONCURRENT_UPLOADS => continue,
                _ = async { if let Some(at) = next_retry { tokio::time::sleep_until(at).await; } },
                    if next_retry.is_some() && active.len() < bloblog::MAX_CONCURRENT_UPLOADS => continue,
                Some(finished) = jobs.join_next(), if !active.is_empty() => finished,
            };
            let (seq, log, result) = match finished {
                Ok(outcome) => outcome,
                Err(error) => {
                    crate::diagnostic!("Bloblog upload task stopped: {error}");
                    jobs.shutdown().await;
                    active.clear();
                    continue;
                }
            };
            active.remove(&seq);
            match result {
                Ok(()) => {
                    retry.remove(&log);
                }
                Err(_) if retry.get(&log).is_some_and(|(at, _)| *at > Instant::now()) => {}
                Err(error) => {
                    if !retry.contains_key(&log) {
                        crate::diagnostic!(
                            "Bloblog {} in {} is waiting to upload: {error}",
                            log.1,
                            log.0
                        );
                    }
                    let delay = retry.get(&log).map_or(Duration::from_millis(250), |(_, last)| {
                        (*last * 2).min(Duration::from_secs(30))
                    });
                    retry.insert(log, (Instant::now() + delay, delay));
                }
            }
        }
    }

    async fn upload(
        &self,
        connection: &Arc<ApConnection>,
        store: &Arc<LocalStore>,
        wake: &Arc<Wake>,
        upload: Upload,
        previous: Option<watch::Receiver<Option<bool>>>,
    ) -> Result<()> {
        let refusal = match self.transfer(connection, store, wake, &upload, previous).await {
            Ok(refusal) => refusal,
            Err(error)
                if matches!(
                    error.downcast_ref::<crate::store::Error>(),
                    Some(
                        crate::store::Error::AccessDenied(_)
                            | crate::store::Error::ParticipantRevoked { .. }
                    )
                ) =>
            {
                Some(Refusal::AccessDenied)
            }
            Err(error) => return Err(error),
        };
        let local = store.clone();
        let sequence = upload.sequence;
        tokio::task::spawn_blocking(move || local.record_bloblog_result(&upload, refusal))
            .await??;
        self.notify_receipt(sequence);
        wake.notify();
        match refusal {
            None | Some(Refusal::Conflict) => Ok(()),
            Some(_) => Err("append refused; retaining its place for retry".into()),
        }
    }

    async fn transfer(
        &self,
        connection: &Arc<ApConnection>,
        store: &Arc<LocalStore>,
        wake: &Arc<Wake>,
        upload: &Upload,
        previous: Option<watch::Receiver<Option<bool>>>,
    ) -> Result<Option<Refusal>> {
        let local = store.clone();
        let (volume, log, append) = (upload.intent.volume, upload.intent.log, upload.intent.append);
        let access = upload.intent.access.clone();
        let session = tokio::task::spawn_blocking(move || {
            local.bloblog_authorize_append(&access, volume, log)?;
            remote_session(&local, &access, volume)
        })
        .await??;
        match self.prepare_append(connection, volume, session.as_ref(), wake).await {
            Ok(()) => {}
            Err(playbit_api::abi::syscall::Error::AccessDenied) => {
                return Ok(Some(Refusal::AccessDenied));
            }
            Err(error) => return Err(format!("append preparation: {error:?}").into()),
        }
        let request = publish_request(volume, log, append, session.as_ref())?;
        let staged = wire::stage_bloblog(connection, &request, &upload.bytes).await?;
        if let Some(mut previous) = previous
            && *previous.wait_for(Option::is_some).await? != Some(true)
        {
            return Err("previous append is pending".into());
        }
        let local = store.clone();
        let access = upload.intent.access.clone();
        tokio::task::spawn_blocking(move || local.bloblog_authorize_append(&access, volume, log))
            .await??;
        match staged.commit(request.operation_id()).await {
            Ok(_) => Ok(None),
            Err(error) => {
                let Some(failure) =
                    error.downcast_ref::<crate::network::ap::service::ServiceFailure>()
                else {
                    return Err(error);
                };
                use crate::network::ap::operation::ServiceDenial;
                let refused = match failure.code() {
                    "operation_conflict" => Refusal::Conflict,
                    "append_access_denied" => Refusal::AccessDenied,
                    "invalid_request" => Refusal::InvalidArgument,
                    "unsupported_feature" | "unsupported_operation" => Refusal::Unsupported,
                    _ if matches!(failure.denial(), Some(ServiceDenial::ParticipantRevoked {
                        account_id, volume_id, session_id, build_id,
                    }) if *account_id == store.account().id
                        && (*volume_id == volume || session.as_ref().is_some_and(|s| *volume_id == s.replica_volume()))
                        && session_id.as_deref() == session.as_ref().map(|s| s.id.as_str())
                        && build_id.as_deref() == session.as_ref().map(|s| s.resolved_build_id.as_str())) =>
                    {
                        Refusal::AccessDenied
                    }
                    _ => return Err(error),
                };
                Ok(Some(refused))
            }
        }
    }
}
