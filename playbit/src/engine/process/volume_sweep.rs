//! A deadline of this running process. The owner keeps no sleeping worker,
//! profile reference, queue or activity lease between sweeps.
use super::super::{Engine, Result, remote::NetworkHandles, volume_trash};
use crate::store::{LocalStore, VOLUME_TRASH_MINIMUM_MILLIS};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(30 * 60);

pub(super) struct Schedule {
    next: Instant,
    stopping: Arc<AtomicBool>,
    completed: Arc<AtomicBool>,
    awaiting_account: bool,
    worker: Option<JoinHandle<()>>,
}

impl Schedule {
    pub(super) fn new(start: Instant) -> Self {
        Self {
            next: start,
            stopping: Default::default(),
            completed: Default::default(),
            awaiting_account: true,
            worker: None,
        }
    }

    pub(super) fn observe(&mut self, now: Instant, engine: &Engine) -> Instant {
        // apply_received_changes sets this cache on the account-live wake.
        // An offline startup still sweeps all locally decidable volumes.
        let catch_up = self.awaiting_account && engine.account_ready_cache;
        if now < self.next && !catch_up {
            return self.next;
        }
        if now >= self.next {
            self.next = now + INTERVAL;
        }
        if let Some(worker) = &self.worker {
            if !self.completed.load(Ordering::Acquire) && !worker.is_finished() {
                return self.next;
            }
            self.worker.take().expect("completed sweep").join().expect("volume sweep panicked");
        }
        self.awaiting_account &= !catch_up;
        let store = engine.services.store.clone();
        let network = engine.network.clone();
        let stopping = self.stopping.clone();
        self.completed.store(false, Ordering::Release);
        let completed = self.completed.clone();
        let wake = engine.completion.wake.clone();
        let started = std::thread::Builder::new().name("volume-trash".into()).spawn(move || {
            let sweep = crate::store::now_millis()
                .map_err(Into::into)
                .and_then(|now| run(&store, &network, &stopping, now));
            if let Err(error) = sweep {
                crate::platform::failure::log(
                    store.profile_path(),
                    "sweep volume trash",
                    &error.to_string(),
                );
            }
            drop(network);
            drop(store);
            completed.store(true, Ordering::Release);
            wake.notify();
        });
        match started {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => crate::platform::failure::log(
                engine.services.profile_path(),
                "start volume trash sweep",
                &error.to_string(),
            ),
        }
        self.next
    }
}

impl Drop for Schedule {
    fn drop(&mut self) {
        // An AP exchange or filesystem operation may be in progress. The
        // local store retains its own profile lock. Exit never waits on GC.
        self.stopping.store(true, Ordering::Release);
    }
}

fn run(
    store: &LocalStore,
    network: &NetworkHandles,
    stopping: &AtomicBool,
    now: u64,
) -> Result<()> {
    let mut after = None;
    while !stopping.load(Ordering::Acquire) {
        let Some((volume, entered)) = store.next_trashed_volume(after)? else { break };
        after = Some(volume);
        if now.saturating_sub(entered) < VOLUME_TRASH_MINIMUM_MILLIS {
            continue;
        }
        if let Err(error) = volume_trash::collect(store, network, volume, entered, now) {
            crate::platform::failure::log(
                store.profile_path(),
                "collect trashed volume",
                &format!("{volume}: {error}"),
            );
        }
    }
    let mut after = None;
    while !stopping.load(Ordering::Acquire) {
        let Some(volume) = store.next_volume_reclamation(after)? else { break };
        after = Some(volume);
        while !stopping.load(Ordering::Acquire) {
            match store.reclaim_volume_backings(volume) {
                Ok(true) => break,
                Ok(false) => std::thread::yield_now(),
                Err(error) => {
                    crate::platform::failure::log(
                        store.profile_path(),
                        "reclaim volume backings",
                        &format!("{volume}: {error}"),
                    );
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests own isolated engines and their process schedules.")]
mod tests {
    use super::*;
    use crate::engine::{Shutdown, idle};

    #[test]
    fn idle_exit_with_pending_trash_and_overdue_startup_sweep() {
        let profile = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(profile.path()).unwrap();
        let target = engine.services.store.create_volume("Recoverable", false).unwrap().id;
        let entered = crate::store::now_millis().unwrap() - VOLUME_TRASH_MINIMUM_MILLIS - 1;
        engine.services.store.trash_volume_at(target, entered).unwrap();
        run(
            &engine.services.store,
            &engine.network,
            &AtomicBool::new(false),
            entered + VOLUME_TRASH_MINIMUM_MILLIS - 1,
        )
        .unwrap();
        assert_eq!(
            engine.services.store.next_trashed_volume(None).unwrap(),
            Some((target, entered))
        );
        // Trashed volumes add neither an outgoing requirement nor a shutdown
        // hold. The normal 15-minute deadline wins over the 30-minute sweep.
        let mut idle = idle::Idle::default();
        let mut outgoing = idle::Outgoing::default();
        assert!(outgoing.observe(&engine, true));
        let deadline = idle.observe(Duration::ZERO, false, 0).unwrap();
        assert_eq!(deadline, idle::TIMEOUT);
        assert!(deadline < INTERVAL);
        assert_eq!(engine.shutdown(Duration::from_secs(1)).unwrap(), Shutdown::Done);
        drop(engine);

        let mut engine = Engine::open(profile.path()).unwrap();
        let start = Instant::now();
        let mut schedule = Schedule::new(start);
        assert_eq!(schedule.observe(start, &engine), start + INTERVAL);
        schedule.worker.take().unwrap().join().unwrap();
        assert!(engine.services.store.volume_deleted(target).unwrap());
        let files = profile.path().join(crate::paths::VOLUMES).join(target.to_string());
        assert!(!files.exists());
        // The existing account-live notice supplies one catch-up after the
        // initial offline check. Ongoing notices keep the same periodic deadline.
        engine.account_ready_cache = true;
        assert_eq!(schedule.observe(start, &engine), start + INTERVAL);
        schedule.worker.take().unwrap().join().unwrap();
        assert_eq!(
            schedule.observe(start + INTERVAL - Duration::from_millis(1), &engine),
            start + INTERVAL
        );
        assert!(schedule.worker.is_none());
        assert_eq!(schedule.observe(start + INTERVAL, &engine), start + 2 * INTERVAL);
        schedule.worker.take().unwrap().join().unwrap();
    }
}
