//! The running iOS owner reclaims only backings fenced by an account tombstone.
//! The app and its File Provider replica each own a separate profile.
use super::Services;
use crate::store::{Error, LocalStore};
use parking_lot::RwLock;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};
#[cfg(feature = "ios")]
use tokio::sync::Notify;
use tokio::{runtime::Runtime, task::JoinHandle};

pub(crate) struct Reclamation {
    active: Arc<AtomicBool>,
    #[cfg(feature = "ios")]
    ready: Arc<Notify>,
    lease: Arc<RwLock<Weak<LocalStore>>>,
    task: JoinHandle<()>,
}

impl Reclamation {
    pub(crate) fn start(services: &Services, runtime: &Runtime) -> Self {
        let active = Arc::new(AtomicBool::new(true));
        let ready = services.store.reclamation_ready.clone();
        let lease = services.store_lease();
        let task = runtime.spawn({
            let active = active.clone();
            let ready = ready.clone();
            let lease = lease.clone();
            async move {
                loop {
                    // A commit during a pass leaves exactly one more permit.
                    ready.notified().await;
                    if active.load(Ordering::Acquire) {
                        let active = active.clone();
                        let lease = lease.clone();
                        tokio::task::spawn_blocking(move || drain(&lease, &active))
                            .await
                            .expect("volume reclamation worker panicked");
                    }
                }
            }
        });
        ready.notify_one();
        Self {
            active,
            #[cfg(feature = "ios")]
            ready,
            lease,
            task,
        }
    }

    #[cfg(feature = "ios")]
    pub(crate) fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
        if active {
            self.ready.notify_one();
        }
    }
}

impl Drop for Reclamation {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.task.abort();
        // A queued blocking job checks active after acquiring its lease. Drain
        // just the admitted batch before the profile can be closed or replaced.
        drop(self.lease.write());
    }
}

fn drain(lease: &RwLock<Weak<LocalStore>>, active: &AtomicBool) {
    let mut after = None;
    loop {
        // Account binding also takes this lease for write. No store reference
        // survives the batch, and no profile or volume ID is queued on a wake.
        let guard = lease.read();
        if !active.load(Ordering::Acquire) {
            return;
        }
        let Some(store) = guard.upgrade() else { return };
        let volume = match store.next_volume_reclamation(after) {
            Ok(Some(volume)) => volume,
            Ok(None) => return,
            Err(error) => {
                crate::platform::failure::log(
                    store.profile_path(),
                    "read volume reclamation intent",
                    &error.to_string(),
                );
                return;
            }
        };
        // Move past busy volumes so retained readers cannot starve a peer.
        // The next activation or deletion retries their durable intents.
        match store.reclaim_volume_backings(volume) {
            Ok(false) => {}
            Ok(true) | Err(Error::LocalContention(_)) => after = Some(volume),
            Err(error) => {
                crate::platform::failure::log(
                    store.profile_path(),
                    "reclaim volume backings",
                    &format!("{volume}: {error}"),
                );
                after = Some(volume);
            }
        }
        drop(store);
        drop(guard);
        std::thread::yield_now();
    }
}
