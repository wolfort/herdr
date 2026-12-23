use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::sync::{atomic::AtomicBool, atomic::Ordering, Arc};

use interprocess::local_socket::traits::{Listener as _, Stream as _};
use tokio::sync::{mpsc, Notify};
use tracing::{debug, error, warn};

use crate::ipc::LocalListener;
use crate::server::client_transport::{self, ServerEvent};

/// Connections accepted per server loop turn, so that a flood of them leaves
/// time for API requests, client events and rendering in between.
pub(crate) const ACCEPT_LIMIT: usize = 64;

/// Accepts pending thin-client connections and starts their handshake readers.
///
/// Returns whether the listener works, so that waiting for it to become
/// readable again is safe. After an accept error it would stay readable and
/// spin the loop; the caller then retries on its accept interval instead.
pub(crate) fn accept_pending_client_connections(
    listener: &LocalListener,
    next_client_id: &mut u64,
    should_quit: &Arc<AtomicBool>,
    server_event_tx: &mpsc::Sender<ServerEvent>,
) -> bool {
    for _ in 0..ACCEPT_LIMIT {
        if should_quit.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok(stream) => {
                let client_id = *next_client_id;
                *next_client_id = next_client_id.saturating_add(1);

                if let Err(err) = stream.set_nonblocking(true) {
                    warn!(err = %err, "failed to set client stream nonblocking");
                    continue;
                }

                let should_quit = should_quit.clone();
                let server_event_tx = server_event_tx.clone();
                let spawned = crate::thread_spawn::spawn_named("herdr-client-conn", move || {
                    if let Err(err) = client_transport::handle_client_handshake(
                        stream,
                        client_id,
                        &server_event_tx,
                        &should_quit,
                    ) {
                        debug!(client_id, err = %err, "client handshake failed");
                    }
                });
                if let Err(err) = spawned {
                    warn!(client_id, err = %err, "failed to spawn client connection thread; dropping connection");
                }
            }
            Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => {
                error!(err = %err, "client listener accept failed");
                return false;
            }
        }
    }

    true
}

/// Drains pending thin-client connections without starting handshakes.
///
/// During live handoff the old server must not let clients sit in the Unix
/// listener backlog waiting for a welcome frame that will never be sent.
///
/// Returns whether the listener works, like `accept_pending_client_connections`.
pub(crate) fn reject_pending_client_connections(listener: &LocalListener) -> bool {
    loop {
        match listener.accept() {
            Ok(_stream) => {}
            Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(err) => {
                error!(err = %err, "client listener reject failed");
                return false;
            }
        }
    }

    true
}

/// Wakes the server loop as soon as a connection waits on the client listener.
///
/// One thread blocks on the listener's readiness. It announces a waiting
/// connection once and then stays quiet until `rearm`, which the loop calls
/// after accepting, so neither an idle nor a busy server polls the listener.
pub(crate) struct ClientAcceptWake {
    announced: Arc<AtomicBool>,
    /// Closing this end stops the thread.
    control: Option<UnixStream>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ClientAcceptWake {
    pub(crate) fn spawn(listener: &LocalListener, wake: Arc<Notify>) -> io::Result<Self> {
        let LocalListener::UdSocket(listener) = listener;
        let listener = listener.as_fd().try_clone_to_owned()?;
        let (control, mut thread_control) = UnixStream::pair()?;
        let announced = Arc::new(AtomicBool::new(false));
        let thread_announced = announced.clone();
        let thread = crate::thread_spawn::spawn_named("herdr-client-accept", move || loop {
            match crate::platform::wait_either_readable(listener.as_fd(), thread_control.as_fd()) {
                // Nothing is sent while armed, so a readable control end is closed.
                Ok((_, true)) => break,
                Ok(_) => {}
                Err(err) => {
                    warn!(err = %err, "waiting for client connections failed");
                    break;
                }
            }
            thread_announced.store(true, Ordering::Release);
            wake.notify_one();
            if thread_control.read_exact(&mut [0u8]).is_err() {
                break;
            }
        })?;
        Ok(Self {
            announced,
            control: Some(control),
            thread: Some(thread),
        })
    }

    /// Waits for the next connection, after the loop accepted the announced one.
    pub(crate) fn rearm(&mut self) {
        if !self.announced.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(control) = &mut self.control {
            if let Err(err) = control.write_all(&[1]) {
                warn!(err = %err, "client accept thread is gone");
                self.control = None;
            }
        }
    }
}

impl Drop for ClientAcceptWake {
    fn drop(&mut self) {
        // Closing alone would not reach the thread if a process started at the
        // wrong moment had inherited this end.
        if let Some(control) = self.control.take() {
            let _ = control.shutdown(std::net::Shutdown::Both);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_connection_left_waiting_is_announced_once_until_rearmed() {
        let path = std::env::temp_dir().join(format!("hca-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = crate::ipc::bind_local_listener(&path).unwrap();
        let notify = Arc::new(Notify::new());
        let mut wake = ClientAcceptWake::spawn(&listener, notify.clone()).unwrap();
        let _client = crate::ipc::connect_local_stream(&path).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), notify.notified())
            .await
            .expect("first announcement");
        // The thread now waits for `rearm`, so a failing accept cannot spin.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), notify.notified())
                .await
                .is_err()
        );
        wake.rearm();
        tokio::time::timeout(std::time::Duration::from_secs(10), notify.notified())
            .await
            .expect("the still waiting connection is announced again");
        // Dropping joins the thread, which must notice the closed control end.
        drop(wake);
        let _ = std::fs::remove_file(path);
    }
}
