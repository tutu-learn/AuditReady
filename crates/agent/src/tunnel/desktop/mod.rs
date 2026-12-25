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

    #[cfg(target_os = "macos")]
    struct DummyNet;

    #[cfg(target_os = "macos")]
    impl ironrdp_async::NetworkClient for DummyNet {
        fn send(
            &mut self,
            _req: &ironrdp_connector::sspi::generator::NetworkRequest,
        ) -> impl std::future::Future<Output = ironrdp_connector::ConnectorResult<Vec<u8>>>
        {
            async { Err(ironrdp_connector::general_err!("no network in test")) }
        }
    }

    #[cfg(target_os = "macos")]
    #[allow(deprecated)]
    fn test_rdp_config() -> ironrdp_connector::Config {
        ironrdp_connector::Config {
            credentials: ironrdp_connector::Credentials::UsernamePassword {
                username: "auditready".to_string(),
                password: "auditready".to_string(),
            },
            domain: None,
            enable_tls: false,
            enable_credssp: false,
            enable_standard_rdp_security: true,
            keyboard_type: ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED,
            keyboard_subtype: 0,
            keyboard_layout: 0,
            keyboard_functional_keys_count: 12,
            connection_type: ironrdp_pdu::gcc::ConnectionType::Lan,
            ime_file_name: String::new(),
            dig_product_id: String::new(),
            desktop_size: ironrdp_connector::DesktopSize {
                width: 1280,
                height: 720,
            },
            monitor_layout: None,
            bitmap: Some(ironrdp_connector::BitmapConfig {
                color_depth: 16,
                lossy_compression: true,
                codecs: ironrdp_pdu::rdp::capability_sets::BitmapCodecs(Vec::new()),
                drawing_orders: false,
            }),
            client_build: 0,
            client_name: "auditready-e2e".to_string(),
            client_dir: "C:\\Windows\\System32\\mstscax.dll".to_string(),
            platform: ironrdp_pdu::rdp::capability_sets::MajorPlatformType::UNSPECIFIED,
            compression_type: None,
            enable_server_pointer: true,
            autologon: false,
            enable_audio_playback: false,
            redirect_multiple_audio_devices: false,
            dynamic_time_zone: None,
            enable_audio_capture: false,
            audio_playback_mode: None,
            request_data: None,
            pointer_software_rendering: false,
            multitransport_flags: None,
            support_dyn_vc_gfx_protocol: false,
            rdp_version: ironrdp_pdu::gcc::RdpVersion::V5_PLUS,
            performance_flags: Default::default(),
            desktop_scale_factor: 0,
            desktop_physical_size: None,
            desktop_orientation: None,
            device_scale_factor: None,
            monitor_extended_layout: None,
            relative_mouse_input: false,
            hardware_id: None,
            license_cache: None,
            timezone_info: Default::default(),
            alternate_shell: String::new(),
            work_dir: String::new(),
            remote_application_mode: false,
            rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::SUPPORTED,
        }
    }

    #[cfg(target_os = "macos")]
    fn read_tpkt_from(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
        if buf.len() < 4 {
            return None;
        }
        let total = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if total < 4 || buf.len() < total {
            return None;
        }
        let frame = buf[..total].to_vec();
        buf.drain(..total);
        Some(frame)
    }

    /// Drives the real agent `desktop::spawn` path (real macOS capture thread,
    /// embedded IronRDP server and input handler) against an IronRDP connector
    /// client through broker-style base64 `ChannelData` JSON framing.
    ///
    /// Ignored by default because it needs a live macOS GUI session with
    /// Screen Recording permission. Run with:
    /// `cargo test -p auditready desktop_spawn_end_to_end -- --ignored --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a live macOS desktop session with Screen Recording permission"]
    fn desktop_spawn_end_to_end_over_broker_framing() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use ironrdp_connector::{ClientConnector, Sequence as _};
        use ironrdp_core::WriteBuf;
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        rt.block_on(local.run_until(async {
            let channel_id = ChannelId::new();
            let (broker_tx, mut broker_rx) = mpsc::channel::<TunnelMessage>(256);
            let channels: Arc<DashMap<ChannelId, ChannelHandle>> = Arc::new(DashMap::new());
            let input_events_before = platform::input_events_received();

            // Same path as an agent-mode session once reference sees DesktopOpen.
            spawn(
                channel_id,
                Some("E2E test".to_string()),
                broker_tx,
                channels.clone(),
                false,
            )
            .expect("spawn desktop session");

            // Fake broker/browser transport. Client writes are encoded exactly
            // like broker -> agent ChannelData JSON and decoded by the agent's
            // real protocol; agent messages are serialized to JSON and
            // base64-decoded like the broker does before reaching the browser.
            let (mut client_stream, mut broker_stream) = tokio::io::duplex(256 * 1024);
            let bridge_channels = channels.clone();
            let bridge = tokio::task::spawn_local(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let mut display_chunks = 0usize;
                loop {
                    tokio::select! {
                        read = broker_stream.read(&mut buf) => {
                            let n = match read {
                                Ok(0) | Err(_) => break,
                                Ok(n) => n,
                            };
                            let bytes = buf[..n].to_vec();
                            let wire = format!(
                                r#"{{"type":"channel_data","channel_id":"{}","data":"{}"}}"#,
                                channel_id.0,
                                STANDARD.encode(&bytes)
                            );
                            let parsed: TunnelMessage = serde_json::from_str(&wire)
                                .expect("agent decodes broker ChannelData JSON");
                            let TunnelMessage::ChannelData { channel_id: id, data } = parsed else {
                                panic!("expected ChannelData, got {parsed:?}");
                            };
                            assert_eq!(id, channel_id);
                            assert_eq!(data, bytes);
                            let entry = bridge_channels
                                .get(&channel_id)
                                .expect("desktop channel exists");
                            let ChannelHandle::Desktop(handle) = entry.value() else {
                                panic!("expected desktop handle");
                            };
                            handle.send(data);
                        }
                        msg = broker_rx.recv() => {
                            match msg {
                                Some(TunnelMessage::ChannelData { channel_id: id, data }) => {
                                    assert_eq!(id, channel_id);
                                    let wire = serde_json::to_string(
                                        &TunnelMessage::ChannelData { channel_id: id, data },
                                    )
                                    .unwrap();
                                    let value: serde_json::Value =
                                        serde_json::from_str(&wire).unwrap();
                                    assert_eq!(value["type"], "channel_data");
                                    let decoded = STANDARD
                                        .decode(value["data"].as_str().unwrap())
                                        .unwrap();
                                    display_chunks += decoded.len();
                                    if broker_stream.write_all(&decoded).await.is_err() {
                                        break;
                                    }
                                }
                                Some(TunnelMessage::ChannelClose { .. }) | None => break,
                                Some(_) => {}
                            }
                        }
                    }
                }
                display_chunks
            });

            let mut connector = ClientConnector::new(
                test_rdp_config(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 3389)),
            );
            let mut buf = WriteBuf::new();
            connector.step_no_input(&mut buf).unwrap();
            client_stream.write_all(buf.filled()).await.unwrap();
            client_stream.flush().await.unwrap();

            // Read X.224 Connection Confirm (TPKT framing).
            let mut raw = Vec::new();
            let confirm = loop {
                if let Some(frame) = read_tpkt_from(&mut raw) {
                    break frame;
                }
                let mut chunk = [0u8; 1024];
                let n =
                    tokio::time::timeout(Duration::from_secs(10), client_stream.read(&mut chunk))
                        .await
                        .expect("timed out waiting for X.224 confirm")
                        .expect("read X.224 confirm");
                assert!(n > 0, "stream closed before X.224 confirm");
                raw.extend_from_slice(&chunk[..n]);
            };
            assert_eq!(&confirm[..2], &[0x03, 0x00], "not a TPKT frame");
            eprintln!("E2E X.224 confirm len={}", confirm.len());

            let mut buf = WriteBuf::new();
            connector.step(&confirm, None, &mut buf).unwrap();
            assert!(matches!(
                connector.state,
                ironrdp_connector::ClientConnectorState::EnhancedSecurityUpgrade { .. }
            ));

            let mut framed = ironrdp_tokio::LocalTokioFramed::new(client_stream);
            let should_upgrade = ironrdp_futures::skip_connect_begin(&mut connector);
            let upgraded = ironrdp_futures::mark_as_upgraded(should_upgrade, &mut connector);
            let mut net = DummyNet;
            let outcome = tokio::time::timeout(
                Duration::from_secs(20),
                ironrdp_futures::connect_finalize(
                    upgraded,
                    connector,
                    &mut framed,
                    &mut net,
                    ironrdp_connector::ServerName::from("test"),
                    Vec::new(),
                    None,
                ),
            )
            .await
            .expect("timed out connecting")
            .expect("RDP connect_finalize failed");
            let connected = outcome.into_connected().expect("connected");
            assert!(
                connected.desktop_size.width > 0 && connected.desktop_size.height > 0,
                "invalid desktop size {:?}",
                connected.desktop_size
            );
            eprintln!(
                "E2E connected: desktop={}x{}",
                connected.desktop_size.width, connected.desktop_size.height
            );

            // Read live display updates streamed from the real capture thread.
            let mut display_bytes = 0usize;
            {
                let (stream, leftover) = framed.get_inner_mut();
                display_bytes += leftover.len();
                let mut chunk = [0u8; 8192];
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while display_bytes < 100_000 {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(remaining, stream.read(&mut chunk)).await {
                        Ok(Ok(0)) => break,
                        Ok(Ok(n)) => display_bytes += n,
                        Ok(Err(e)) => panic!("display read failed: {e}"),
                        Err(_) => break,
                    }
                }
            }
            assert!(
                display_bytes >= 100_000,
                "expected live display updates over base64 ChannelData, got {display_bytes} bytes"
            );
            eprintln!("E2E display updates received: {display_bytes} bytes");

            // Send FastPath keyboard press/release and mouse move like the browser.
            {
                use ironrdp_pdu::input::fast_path::{
                    FastPathInput, FastPathInputEvent, KeyboardFlags,
                };
                use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
                let events = vec![
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x1E),
                    FastPathInputEvent::KeyboardEvent(KeyboardFlags::RELEASE, 0x1E),
                    FastPathInputEvent::MouseEvent(MousePdu {
                        flags: PointerFlags::MOVE,
                        number_of_wheel_rotation_units: 0,
                        x_position: 300,
                        y_position: 200,
                    }),
                ];
                let input = FastPathInput::new(events).unwrap();
                let bytes = ironrdp_core::encode_vec(&input).unwrap();
                let (stream, _) = framed.get_inner_mut();
                stream.write_all(&bytes).await.unwrap();
                stream.flush().await.unwrap();
            }

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                let received = platform::input_events_received();
                if received >= input_events_before + 3 {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    panic!(
                        "platform input handler received {} of 3 events",
                        received - input_events_before
                    );
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            eprintln!(
                "E2E input events reached platform input handler: {}",
                platform::input_events_received() - input_events_before
            );

            // Tear the session down cleanly and make sure the agent closes the channel.
            {
                let entry = channels.get(&channel_id).expect("desktop channel exists");
                let ChannelHandle::Desktop(handle) = entry.value() else {
                    panic!("expected desktop handle");
                };
                handle.close();
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while channels.contains_key(&channel_id) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            bridge.abort();
            assert!(
                !channels.contains_key(&channel_id),
                "desktop session did not tear down"
            );
            Ok::<(), anyhow::Error>(())
        }))
        .unwrap();
    }
}
