//! One bounded, coalesced AP connection snapshot, independent of bulk work.
use super::{
    completion::Wake,
    reply::{ApConnectionState, ApConnectionStatus},
};
use std::sync::Mutex;

struct Snapshot {
    status: ApConnectionStatus,
    agreement_failed: bool,
    offline: bool,
    generation: u64,
    changed: bool,
}

pub(crate) struct Status {
    current: Mutex<Snapshot>,
    pub(super) data_changed: tokio::sync::Notify,
}

impl Default for Status {
    fn default() -> Self {
        Self::new(crate::release_channel::ReleaseChannel::Public.ap_hostname())
    }
}

impl Status {
    #[cfg(feature = "file-provider")]
    pub(crate) fn live_generation(&self) -> Option<u64> {
        let current = self.current.lock().expect("AP status mutex is not poisoned");
        (current.status.state == ApConnectionState::Live).then_some(current.generation)
    }

    pub(crate) fn new(hostname: &str) -> Self {
        assert!(hostname.len() <= ApConnectionStatus::HOSTNAME_BYTES_MAX);
        Self {
            current: Mutex::new(Snapshot {
                status: ApConnectionStatus {
                    state: ApConnectionState::Offline,
                    hostname: hostname.into(),
                },
                offline: false,
                agreement_failed: false,
                generation: 0,
                changed: false,
            }),
            data_changed: Default::default(),
        }
    }
}

impl Status {
    pub(crate) fn offline(&self) -> bool {
        self.current.lock().expect("AP status mutex is not poisoned").offline
    }

    pub(crate) fn set_offline(&self, enabled: bool, wake: &Wake) {
        let mut current = self.current.lock().expect("AP status mutex is not poisoned");
        current.offline = enabled;
        current.generation = current.generation.checked_add(1).expect("AP generation exhausted");
        let state =
            if enabled { ApConnectionState::OfflineMode } else { ApConnectionState::Offline };
        if current.status.state == state {
            return;
        }
        current.status.state = state;
        current.changed = true;
        drop(current);
        self.data_changed.notify_waiters();
        wake.notify();
    }

    #[cfg(any(test, feature = "app-host"))]
    pub(crate) fn snapshot(&self) -> ApConnectionStatus {
        self.current.lock().expect("AP status mutex is not poisoned").status.clone()
    }

    /// A live authenticated connection can still be waiting for its agreement round trip.
    #[cfg(all(feature = "process", not(target_os = "ios")))]
    pub(super) fn check_data_availability(&self) -> super::Result<()> {
        let current = self.current.lock().expect("AP status mutex is not poisoned");
        if current.agreement_failed {
            return Err("The AP could not confirm the current Playbit User Agreement".into());
        }
        if matches!(
            current.status.state,
            ApConnectionState::Offline | ApConnectionState::OfflineMode
        ) {
            return Err("The starting data requires an AP connection".into());
        }
        Ok(())
    }

    pub(super) fn set_agreement_failed(&self, failed: bool) {
        self.current.lock().expect("AP status mutex is not poisoned").agreement_failed = failed;
        self.data_changed.notify_waiters();
    }

    /// Every owner publication retires the preceding watch, including when its
    /// visible status is identical. A closed old transport cannot affect a new one.
    pub(crate) fn set(&self, state: ApConnectionState, hostname: &str, wake: &Wake) -> u64 {
        assert!(hostname.len() <= ApConnectionStatus::HOSTNAME_BYTES_MAX);
        let mut current = self.current.lock().expect("AP status mutex is not poisoned");
        let state = if current.offline { ApConnectionState::OfflineMode } else { state };
        current.generation = current.generation.checked_add(1).expect("AP generation exhausted");
        let generation = current.generation;
        if state == ApConnectionState::Connecting {
            current.agreement_failed = false;
        }
        if current.status.state == state && current.status.hostname == hostname {
            return generation;
        }
        current.status.state = state;
        current.status.hostname.clear();
        current.status.hostname.push_str(hostname);
        current.changed = true;
        drop(current);
        self.data_changed.notify_waiters();
        wake.notify();
        generation
    }

    /// The connection watcher sends its existing completion wake after this call.
    pub(crate) fn closed(&self, generation: u64, retryable: bool) {
        let mut current = self.current.lock().expect("AP status mutex is not poisoned");
        if current.generation != generation || current.offline {
            return;
        }
        current.status.state =
            if retryable { ApConnectionState::Connecting } else { ApConnectionState::Offline };
        current.changed = true;
        drop(current);
        self.data_changed.notify_waiters();
    }

    #[cfg(any(test, feature = "app-host"))]
    pub(crate) fn take_changed(&self) -> bool {
        std::mem::take(&mut self.current.lock().expect("AP status mutex is not poisoned").changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaced_transport_cannot_overwrite_current_status() {
        let status = Status::default();
        let completion = super::super::completion::Completion::host(|| {});
        let wake = completion.wake.clone();
        let first = status.set(ApConnectionState::Live, "ap.test", &wake);
        let second = status.set(ApConnectionState::Live, "ap.test", &wake);
        #[cfg(feature = "file-provider")]
        assert_eq!(status.live_generation(), Some(second));
        status.closed(first, true);
        assert_eq!(status.snapshot().state, ApConnectionState::Live);
        status.closed(second, true);
        #[cfg(feature = "file-provider")]
        assert_eq!(status.live_generation(), None);
        assert_eq!(status.snapshot().state, ApConnectionState::Connecting);
        assert!(status.take_changed());
        assert!(!status.take_changed());
        status.set(ApConnectionState::Offline, "ap.test", &wake);
        status.closed(second, false);
        assert_eq!(status.snapshot().state, ApConnectionState::Offline);
    }

    #[test]
    fn offline_intent_retires_old_watches_and_overrides_late_health() {
        let status = Status::default();
        let completion = super::super::completion::Completion::host(|| {});
        let live = status.set(ApConnectionState::Live, "ap.test", &completion.wake);
        status.set_offline(true, &completion.wake);
        status.closed(live, true);
        status.set(ApConnectionState::Connecting, "ap.test", &completion.wake);
        assert_eq!(status.snapshot().state, ApConnectionState::OfflineMode);
        status.set_offline(false, &completion.wake);
        assert_eq!(status.snapshot().state, ApConnectionState::Offline);
    }
}
