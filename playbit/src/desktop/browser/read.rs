//! Cancellable IPC for background reads in the current browser authority epoch.
use super::{Reply, Request, ipc, worker_queue::Gate};
use std::{
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default)]
pub(super) struct Cancellation {
    stopped: AtomicBool,
    socket: Mutex<Option<UnixStream>>,
}

impl Cancellation {
    pub(super) fn cancel(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(socket) =
            self.socket.lock().expect("browser read socket mutex is not poisoned").take()
        {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    pub(super) fn check(&self, gate: &Gate, epoch: u64) -> crate::engine::Result<()> {
        if self.stopped.load(Ordering::Acquire) || !gate.accepts(epoch) {
            return Err("Browser read was retired".into());
        }
        Ok(())
    }

    pub(super) fn exchange(
        &self,
        profile: &Path,
        request: Request,
        gate: &Gate,
        epoch: u64,
    ) -> crate::engine::Result<Reply> {
        let lifecycle =
            matches!(request, Request::ToolContextOpen { .. } | Request::ToolContextClose { .. });
        if !matches!(request, Request::ToolContextClose { .. }) {
            self.check(gate, epoch)?;
        }
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.set_nonblocking(true)?;
        socket.connect(&socket2::SockAddr::unix(profile.join(crate::paths::ENGINE_SOCKET))?)?;
        let mut socket: UnixStream = socket.into();
        socket.set_nonblocking(false)?;
        if !lifecycle {
            let mut active = self.socket.lock().expect("browser read socket mutex is not poisoned");
            self.check(gate, epoch)?;
            *active = Some(socket.try_clone()?);
        }
        let response = ipc::call_stream_archive(&mut socket, &request);
        if !lifecycle {
            self.socket.lock().expect("browser read socket mutex is not poisoned").take();
            self.check(gate, epoch)?;
        }
        // Keep lifecycle exchanges owned through their reply: cancellation must
        // not lose an admitted context's handle before its matching close.
        response?.into_owned()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Tests assert cancellation of an owned socket.")]
mod tests {
    use super::*;

    #[test]
    fn retirement_closes_only_its_owned_socket_and_keeps_epoch_fences() {
        // Closing the registered duplicate interrupts an in-flight read without joining a worker.
        use std::io::Read;
        let (socket, mut peer) = UnixStream::pair().unwrap();
        let cancellation = Cancellation::default();
        *cancellation.socket.lock().unwrap() = Some(socket);
        let gate = Gate::default();
        assert!(cancellation.check(&gate, 0).is_ok());
        cancellation.cancel();
        assert!(cancellation.check(&gate, 0).is_err());
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        let cancellation = Cancellation::default();
        gate.pause();
        gate.resume();
        assert!(cancellation.check(&gate, 0).is_err());
        assert!(cancellation.check(&gate, gate.epoch()).is_ok());
    }
}
