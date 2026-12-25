//! Embedded remote desktop sessions.
//!
//! A `DesktopOpen` message from the broker starts an IronRDP server inside the
//! agent. The RDP protocol bytes travel over the same tunnel WebSocket as
//! remote shell data: agent -> broker via `ChannelData`, broker -> agent via
//! `ChannelData`. The broker's RDCleanPath proxy handles the browser side.
//!
//! Before the desktop is shared, client-mode sessions ask the local user for
//! consent (unless the agent runs elevated / as a service, where there is no
//! interactive desktop user to prompt).

mod consent;
mod platform;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use auditready_protocol::{ChannelId, TunnelMessage};
use dashmap::DashMap;
use ironrdp_server::{RdpServer, TransportTls};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::client::ChannelHandle;

/// Maximum raw bytes sent per tunnel `ChannelData` message. Base64 + JSON
/// overhead keeps this comfortably under the 256 KiB message limit.
const DATA_CHUNK_SIZE: usize = 32 * 1024;
/// Outbound RDP->browser frames queued before input is dropped.
const DESKTOP_CONTROL_CAPACITY: usize = 256;
/// Size of the in-memory transport between the RDP server and the tunnel.
const DUPLEX_BUFFER_SIZE: usize = 256 * 1024;

pub(super) enum DesktopControl {
    Data(Vec<u8>),
    Close,
}

/// Handle to a running desktop session stored in the tunnel channel map.
pub(super) struct DesktopHandle {
    ctrl_tx: mpsc::Sender<DesktopControl>,
    abort: Arc<OnceLock<AbortHandle>>,
    finished: Arc<AtomicBool>,
}

impl DesktopHandle {
    /// Forward browser -> agent RDP bytes to the session writer.
    pub(super) fn send(&self, data: Vec<u8>) {
        if let Err(e) = self.ctrl_tx.try_send(DesktopControl::Data(data)) {
            tracing::warn!("desktop control queue full or closed; dropping input: {e}");
        }
    }

    /// Ask the session to shut down; abort it if it cannot be signalled.
    pub(super) fn close(&self) {
        match self.ctrl_tx.try_send(DesktopControl::Close) {
            Ok(()) => {}
            Err(_) => {
                if let Some(abort) = self.abort.get() {
                    abort.abort();
                }
            }
        }
    }
}

impl Drop for DesktopHandle {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::SeqCst) {
            self.close();
        }
    }
}

struct SessionArgs {
    channel_id: ChannelId,
    requested_by: Option<String>,
    broker_tx: mpsc::Sender<TunnelMessage>,
    channels: Arc<DashMap<ChannelId, ChannelHandle>>,
    requires_consent: bool,
    ctrl_rx: mpsc::Receiver<DesktopControl>,
    finished: Arc<AtomicBool>,
}

/// Start a desktop session for `channel_id`, inserting its handle into
/// `channels` before spawning the task so incoming `ChannelData` can be routed
/// immediately.
pub(super) fn spawn(
    channel_id: ChannelId,
    requested_by: Option<String>,
    broker_tx: mpsc::Sender<TunnelMessage>,
    channels: Arc<DashMap<ChannelId, ChannelHandle>>,
    requires_consent: bool,
) -> Result<(), String> {
    let (ctrl_tx, ctrl_rx) = mpsc::channel(DESKTOP_CONTROL_CAPACITY);
    let abort = Arc::new(OnceLock::new());
    let finished = Arc::new(AtomicBool::new(false));

    let handle = DesktopHandle {
        ctrl_tx,
        abort: abort.clone(),
        finished: finished.clone(),
    };
    if channels.contains_key(&channel_id) {
        return Err("channel already exists".to_string());
    }
    channels.insert(channel_id, ChannelHandle::Desktop(handle));

    let args = SessionArgs {
        channel_id,
        requested_by,
        broker_tx,
        channels,
        requires_consent,
        ctrl_rx,
        finished,
    };
    let task = tokio::spawn(run_session(args));
    let _ = abort.set(task.abort_handle());
    Ok(())
}

async fn run_session(args: SessionArgs) {
    let SessionArgs {
        channel_id,
        requested_by,
        broker_tx,
        channels,
        requires_consent,
        mut ctrl_rx,
        finished,
    } = args;

    tracing::info!(channel_id = %channel_id.0, "starting desktop session");

    if requires_consent {
        if send_message(
            &broker_tx,
            TunnelMessage::DesktopConsent {
                channel_id,
                accepted: false,
                pending: true,
                message: Some("Waiting for local user approval".to_string()),
            },
        )
        .await
        .is_err()
        {
            teardown(&channel_id, &channels, &broker_tx, &finished).await;
            return;
        }

        match wait_for_consent(&mut ctrl_rx, requested_by.as_deref()).await {
            ConsentOutcome::Accepted => {}
            ConsentOutcome::Cancelled => {
                tracing::info!(channel_id = %channel_id.0, "desktop consent cancelled");
                teardown(&channel_id, &channels, &broker_tx, &finished).await;
                return;
            }
            ConsentOutcome::Denied(message) => {
                tracing::info!(channel_id = %channel_id.0, "desktop consent denied");
                let _ = send_message(
                    &broker_tx,
                    TunnelMessage::DesktopConsent {
                        channel_id,
                        accepted: false,
                        pending: false,
                        message: Some(message),
                    },
                )
                .await;
                teardown(&channel_id, &channels, &broker_tx, &finished).await;
                return;
            }
        }
    }

    // Prepare capture and input before telling the broker consent was granted.
    // The broker sends the RDP handshake as soon as it sees the acceptance, so
    // any capture/input startup failure must be reported here with a
    // channel-scoped error instead of the old global Error message (which was
    // dropped and made the browser wait for a timeout).
    let start_result = match tokio::task::spawn_blocking(platform::start).await {
        Ok(result) => result,
        Err(e) => Err(format!("desktop platform task failed: {e}")),
    };
    let (display, input) = match start_result {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(channel_id = %channel_id.0, "failed to start desktop capture/input: {e}");
            let _ = send_message(
                &broker_tx,
                TunnelMessage::DesktopError {
                    channel_id,
                    message: format!("failed to start desktop session: {e}"),
                },
            )
            .await;
            teardown(&channel_id, &channels, &broker_tx, &finished).await;
            return;
        }
    };

    if send_message(
        &broker_tx,
        TunnelMessage::DesktopConsent {
            channel_id,
            accepted: true,
            pending: false,
            message: None,
        },
    )
    .await
    .is_err()
    {
        teardown(&channel_id, &channels, &broker_tx, &finished).await;
        return;
    }
    tracing::info!(channel_id = %channel_id.0, "desktop consent granted");

    match run_rdp_on_thread(channel_id, display, input, ctrl_rx, broker_tx.clone()).await {
        Ok(()) => tracing::info!(channel_id = %channel_id.0, "desktop session ended"),
        Err(e) => {
            tracing::info!(channel_id = %channel_id.0, "desktop session ended: {e}");
            let _ = send_message(
                &broker_tx,
                TunnelMessage::DesktopError {
                    channel_id,
                    message: format!("desktop session failed: {e}"),
                },
            )
            .await;
        }
    }

    teardown(&channel_id, &channels, &broker_tx, &finished).await;
}

enum ConsentOutcome {
    Accepted,
    Denied(String),
    Cancelled,
}

async fn wait_for_consent(
    ctrl_rx: &mut mpsc::Receiver<DesktopControl>,
    requested_by: Option<&str>,
) -> ConsentOutcome {
    let name = requested_by
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("An operator")
        .to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    let prompt_cancel = cancel.clone();
    let mut prompt = tokio::task::spawn_blocking(move || consent::prompt(&name, &prompt_cancel));
    loop {
        tokio::select! {
            result = &mut prompt => {
                return match result {
                    Ok(Ok(true)) => ConsentOutcome::Accepted,
                    Ok(Ok(false)) => ConsentOutcome::Denied(
                        "Remote desktop request was denied on the remote device".to_string(),
                    ),
                    Ok(Err(e)) => ConsentOutcome::Denied(format!(
                        "Unable to show consent dialog on the remote device: {e}"
                    )),
                    Err(e) => ConsentOutcome::Denied(format!(
                        "Consent dialog failed on the remote device: {e}"
                    )),
                };
            }
            msg = ctrl_rx.recv() => {
                match msg {
                    None | Some(DesktopControl::Close) => {
                        // Kill the blocking dialog process promptly so it does
                        // not stay on screen after the request is abandoned.
                        cancel.store(true, Ordering::SeqCst);
                        return ConsentOutcome::Cancelled;
                    }
                    Some(DesktopControl::Data(_)) => continue,
                }
            }
        }
    }
}

/// Run the IronRDP server on a dedicated thread with a single-threaded
/// runtime. `RdpServer` is `!Send` (it owns a connection handler behind an
/// `Rc<RefCell<_>>`), so it cannot live on the agent's multi-threaded runtime.
async fn run_rdp_on_thread(
    channel_id: ChannelId,
    display: platform::Display,
    input: platform::Input,
    ctrl_rx: mpsc::Receiver<DesktopControl>,
    broker_tx: mpsc::Sender<TunnelMessage>,
) -> Result<(), String> {
    let join = std::thread::Builder::new()
        .name("rdp-session".to_string())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("failed to build desktop runtime: {e}"))?;
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(run_rdp(channel_id, display, input, ctrl_rx, broker_tx)))
        })
        .map_err(|e| format!("failed to start desktop thread: {e}"))?;

    tokio::task::spawn_blocking(move || {
        join.join()
            .map_err(|_| "desktop session thread panicked".to_string())?
    })
    .await
    .map_err(|e| format!("desktop session join failed: {e}"))?
}

async fn run_rdp(
    channel_id: ChannelId,
    display: platform::Display,
    input: platform::Input,
    mut ctrl_rx: mpsc::Receiver<DesktopControl>,
    broker_tx: mpsc::Sender<TunnelMessage>,
) -> Result<(), String> {
    let (server_stream, agent_stream) = tokio::io::duplex(DUPLEX_BUFFER_SIZE);

    let mut server = RdpServer::builder()
        .with_addr(SocketAddr::from(([127, 0, 0, 1], 0)))
        .with_no_security()
        .with_input_handler(input)
        .with_display_handler(display)
        .build();

    let mut server_task = tokio::task::spawn_local(async move {
        server
            .run_connection_with(server_stream, TransportTls::AlreadyDone)
            .await
    });

    let (mut read_half, mut write_half) = tokio::io::split(agent_stream);

    let reader_broker = broker_tx.clone();
    let mut reader_task = tokio::task::spawn_local(async move {
        let mut buf = vec![0u8; DATA_CHUNK_SIZE];
        loop {
            match read_half.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let msg = TunnelMessage::ChannelData {
                        channel_id,
                        data: buf[..n].to_vec(),
                    };
                    if reader_broker.send(msg).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::debug!(channel_id = %channel_id.0, "desktop stream read error: {e}");
                    break;
                }
            }
        }
    });

    let mut writer_task = tokio::task::spawn_local(async move {
        loop {
            match ctrl_rx.recv().await {
                Some(DesktopControl::Data(data)) => {
                    if let Err(e) = write_half.write_all(&data).await {
                        tracing::debug!("desktop stream write error: {e}");
                        break;
                    }
                }
                Some(DesktopControl::Close) | None => break,
            }
        }
        // Dropping write_half signals EOF to the RDP server.
    });

    enum Exit {
        Server,
        Reader,
        Writer,
    }

    let (exit, result) = tokio::select! {
        result = &mut server_task => {
            let result = match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(format!("rdp server error: {e}")),
                Err(e) => Err(format!("rdp server task failed: {e}")),
            };
            (Exit::Server, result)
        }
        result = &mut reader_task => {
            let result = match result {
                Ok(()) => Ok(()),
                Err(e) => Err(format!("desktop reader task failed: {e}")),
            };
            (Exit::Reader, result)
        }
        result = &mut writer_task => {
            let result = match result {
                Ok(()) => Ok(()),
                Err(e) => Err(format!("desktop writer task failed: {e}")),
            };
            (Exit::Writer, result)
        }
    };

    match exit {
        Exit::Server => {
            // Let any final RDP PDUs (e.g. error info) reach the browser before
            // the channel is closed.
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut reader_task).await;
        }
        Exit::Reader | Exit::Writer => {}
    }

    server_task.abort();
    reader_task.abort();
    writer_task.abort();

    result
}

async fn send_message(
    broker_tx: &mpsc::Sender<TunnelMessage>,
    msg: TunnelMessage,
) -> Result<(), ()> {
    match tokio::time::timeout(Duration::from_secs(5), broker_tx.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(()),
        Err(_) => Err(()),
    }
}

async fn teardown(
    channel_id: &ChannelId,
    channels: &Arc<DashMap<ChannelId, ChannelHandle>>,
    broker_tx: &mpsc::Sender<TunnelMessage>,
    finished: &AtomicBool,
) {
    finished.store(true, Ordering::SeqCst);
    if channels.remove(channel_id).is_some() {
        let _ = send_message(
            broker_tx,
            TunnelMessage::ChannelClose {
                channel_id: *channel_id,
            },
        )
        .await;
    }
    tracing::info!(channel_id = %channel_id.0, "desktop channel closed");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_handle_close_signals_writer() {
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<DesktopControl>(4);
        let handle = DesktopHandle {
            ctrl_tx,
            abort: Arc::new(OnceLock::new()),
            finished: Arc::new(AtomicBool::new(true)),
        };
        handle.send(vec![1, 2, 3]);
        handle.close();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            match ctrl_rx.recv().await {
                Some(DesktopControl::Data(data)) => assert_eq!(data, vec![1, 2, 3]),
                _ => panic!("expected data"),
            }
            assert!(matches!(ctrl_rx.recv().await, Some(DesktopControl::Close)));
        });
    }

    #[tokio::test]
    async fn teardown_removes_channel_and_sends_close() {
        let channels: Arc<DashMap<ChannelId, ChannelHandle>> = Arc::new(DashMap::new());
        let (broker_tx, mut broker_rx) = mpsc::channel(4);
        let channel_id = ChannelId::new();
        let (ctrl_tx, _ctrl_rx) = mpsc::channel::<DesktopControl>(4);
        channels.insert(
            channel_id,
            ChannelHandle::Desktop(DesktopHandle {
                ctrl_tx,
                abort: Arc::new(OnceLock::new()),
                finished: Arc::new(AtomicBool::new(true)),
            }),
        );
        let finished = AtomicBool::new(false);
        teardown(&channel_id, &channels, &broker_tx, &finished).await;
        assert!(finished.load(Ordering::SeqCst));
        assert!(!channels.contains_key(&channel_id));
        match broker_rx.recv().await {
            Some(TunnelMessage::ChannelClose { channel_id: id }) => assert_eq!(id, channel_id),
            other => panic!("expected ChannelClose, got {other:?}"),
        }
    }
}
