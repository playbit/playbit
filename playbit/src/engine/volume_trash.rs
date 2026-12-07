//! Resolve reversible listing changes against the same AP writer that accepts
//! ordinary account replay. No store lock spans a network exchange.
use super::{Result, remote::NetworkHandles};
use crate::{
    network::ap::{
        operation::{self, AccountRecordComparison, ServiceRequest},
        service_client,
    },
    store::{Id, LocalStore, PendingAccountRecord},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

pub(super) fn restore(store: &LocalStore, network: &NetworkHandles, volume: Id) -> Result<()> {
    change(store, network, volume, None)
}

#[cfg(all(not(target_os = "ios"), feature = "process"))]
pub(super) fn collect(
    store: &LocalStore,
    network: &NetworkHandles,
    volume: Id,
    entered: u64,
    now: u64,
) -> Result<()> {
    change(store, network, volume, Some((entered, now)))
}

fn change(
    store: &LocalStore,
    network: &NetworkHandles,
    volume: Id,
    sweep: Option<(u64, u64)>,
) -> Result<()> {
    let Some(candidate) = store.change_volume_trash(volume, sweep)? else { return Ok(()) };
    let connection = network
        .sync_transport()
        .filter(|c| !c.is_closed())
        .ok_or("Connect to AP to confirm account volume restore or collection")?;
    if !network.account_initialized() || store.work_offline()? {
        return Err("Account synchronization must be ready to confirm restore or collection".into());
    }
    let collect = sweep.is_some();
    let expected = candidate
        .previous
        .as_ref()
        .map(|p| operation::account_record_digest(p.clock.as_u64(), &p.ciphertext));
    let replacement = candidate.replacement;
    let request = ServiceRequest::CompareAccountRecord {
        operation_id: Id::generate()?.to_string(),
        lifecycle_key: crate::identifier::encode(&candidate.lifecycle_key),
        deletion_key: crate::identifier::encode(&candidate.deletion_key),
        expected,
        collect,
        clock: replacement.clock.as_u64().to_string(),
        ciphertext: URL_SAFE_NO_PAD.encode(&replacement.ciphertext),
    };
    // A just-trashed volume can be restored before the publisher drains. Only
    // stage the original durable trash intent here, never the CAS candidate.
    let unsent = if let Some(original) = candidate.previous.as_ref().filter(|_| candidate.dirty) {
        store.stage_account_record(original)?
    } else {
        None
    };
    let reply = network.runtime.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            store.check_account_authority()?;
            if let Some(bytes) = unsent {
                let publish =
                    ServiceRequest::PublishAccount { operation_id: Id::generate()?.to_string() };
                service_client::publish_replica(&connection, &publish, &bytes).await?;
                store.check_account_authority()?;
            }
            service_client::request(&connection, &request).await
        })
        .await
    })??;
    let comparison =
        serde_json::from_value(reply.data.ok_or("missing account comparison result")?)?;
    let (winner, deleted) = match comparison {
        AccountRecordComparison::Applied => (replacement, collect),
        AccountRecordComparison::Missing => {
            return Err("Account trash has not synchronized yet".into());
        }
        AccountRecordComparison::Current { deleted, clock, ciphertext } => {
            let (clock, ciphertext) = operation::account_record_version(&clock, &ciphertext)?;
            let key = if deleted { candidate.deletion_key } else { candidate.lifecycle_key };
            (PendingAccountRecord { key, clock: kvdb::Clock::from_u64(clock), ciphertext }, deleted)
        }
    };
    // Authenticate and adopt the exact winner before answering. A newer
    // publication already delivered locally remains selected under ordinary LWW.
    store.stage_account_record(&winner)?;
    store.adopt_account_record(&winner.key)?;
    if !collect {
        store.volume(volume)?;
        if deleted || store.trash_since(volume)?.is_some() {
            return Err(
                "Volume trash changed while restoring; retry against its current state".into()
            );
        }
    }
    Ok(())
}

#[cfg(all(feature = "test-support", not(target_os = "ios"), feature = "process"))]
impl super::Engine {
    /// Run the same conditional collection as a scheduled sweep at a controlled time.
    pub fn collect_trashed_volume_for_test(&self, volume: Id, now_ms: u64) -> Result<()> {
        let store = &self.services.store;
        let entered = store.trash_since(volume)?.ok_or("volume is not in trash")?;
        collect(store, &self.network, volume, entered, now_ms)
    }
}
