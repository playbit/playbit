//! Preserve begin order through the local durable transaction.
use crate::runtime::host::HostResult;
use playbit_api::abi::syscall::Error;
use std::{collections::VecDeque, sync::Mutex};

#[derive(Default)]
struct State {
    next: u64,
    pending: VecDeque<u64>,
}

#[derive(Default)]
pub(super) struct Queue {
    state: Mutex<State>,
    changed: tokio::sync::Notify,
}

impl Queue {
    pub(super) fn admit(&self) -> HostResult<u64> {
        let mut state = self.state.lock().map_err(|_| Error::Internal)?;
        state.next = state.next.checked_add(1).ok_or(Error::LimitExceeded)?;
        let sequence = state.next;
        state.pending.push_back(sequence);
        Ok(sequence)
    }

    pub(super) async fn turn(&self, sequence: u64) {
        loop {
            let changed = self.changed.notified();
            if self.state.lock().expect("append admission poisoned").pending.front()
                == Some(&sequence)
            {
                return;
            }
            changed.await;
        }
    }

    pub(super) fn remove(&self, sequence: u64) {
        self.state.lock().expect("append admission poisoned").pending.retain(|&n| n != sequence);
        self.changed.notify_waiters();
    }
}
