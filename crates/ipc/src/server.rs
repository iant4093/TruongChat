//! Multi-client local IPC server built on `interprocess::local_socket::tokio`.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::tokio::{Listener, Stream};
use tokio::sync::{broadcast, mpsc, watch};
use truongchat_protocol::{
    DaemonEvent, DaemonRequest, DaemonResponse, IpcResponseFrame, IpcWireMessage,
};

use crate::{IpcEndpoint, IpcError, read_frame, write_frame};

const EVENT_BROADCAST_CAPACITY: usize = 512;
const CLIENT_OUTBOUND_CAPACITY: usize = 256;

/// Local IPC server that accepts multiple UI/tray clients, dispatches concurrent RPC requests,
/// and fans out asynchronous [`DaemonEvent`] push frames.
pub struct IpcServer {
    endpoint: IpcEndpoint,
    listener: Listener,
    events: broadcast::Sender<DaemonEvent>,
    cleanup_path: Option<PathBuf>,
}

impl IpcServer {
    /// Binds a local IPC listener at `endpoint` with owner-only permissions on Unix.
    ///
    /// If a stale Unix socket file exists from a crashed daemon, it is safely replaced. If a live
    /// daemon is already listening on the socket, returns [`std::io::ErrorKind::AddrInUse`].
    pub fn bind(endpoint: IpcEndpoint) -> Result<Self, IpcError> {
        endpoint.ensure_parent_dir()?;

        #[cfg(unix)]
        let cleanup_path = endpoint.unix_path();
        #[cfg(not(unix))]
        let cleanup_path: Option<PathBuf> = None;

        #[cfg(unix)]
        if let Some(ref sock_path) = cleanup_path
            && sock_path.exists()
        {
            if std::os::unix::net::UnixStream::connect(sock_path).is_ok() {
                return Err(IpcError::Io(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!(
                        "daemon IPC socket already active at {}",
                        sock_path.display()
                    ),
                )));
            }
            let _ = std::fs::remove_file(sock_path);
        }

        let name = endpoint.to_fs_name()?;
        let listener = ListenerOptions::new()
            .name(name)
            .reclaim_name(true)
            .create_tokio()?;

        #[cfg(unix)]
        if let Some(ref sock_path) = cleanup_path {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600))?;
        }

        let (events, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        Ok(Self {
            endpoint,
            listener,
            events,
            cleanup_path,
        })
    }

    /// Returns the endpoint this server is bound to.
    pub fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }

    /// Returns a cloneable broadcast sender for pushing [`DaemonEvent`]s to all connected clients.
    pub fn event_sender(&self) -> broadcast::Sender<DaemonEvent> {
        self.events.clone()
    }

    /// Broadcasts a [`DaemonEvent`] to all currently connected clients.
    ///
    /// Returns the number of subscribed clients. Does not error when zero clients are connected.
    pub fn broadcast_event(&self, event: DaemonEvent) -> usize {
        self.events.send(event).unwrap_or(0)
    }

    /// Accepts connections until `shutdown` becomes `true`, handling requests concurrently.
    pub async fn serve<F, Fut>(
        self,
        handler: F,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), IpcError>
    where
        F: Fn(DaemonRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = DaemonResponse> + Send + 'static,
    {
        let handler = Arc::new(handler);
        let events = self.events.clone();
        let listener = self.listener;
        let cleanup_path = self.cleanup_path.clone();

        loop {
            if *shutdown.borrow() {
                break;
            }
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok(stream) => {
                            let h = Arc::clone(&handler);
                            let event_rx = events.subscribe();
                            let client_shutdown = shutdown.clone();
                            tokio::spawn(async move {
                                handle_client(stream, h, event_rx, client_shutdown).await;
                            });
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "IPC accept failed");
                        }
                    }
                }
            }
        }

        drop(listener);
        if let Some(path) = cleanup_path {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }
}

async fn handle_client<F, Fut>(
    stream: Stream,
    handler: Arc<F>,
    mut event_rx: broadcast::Receiver<DaemonEvent>,
    mut shutdown: watch::Receiver<bool>,
) where
    F: Fn(DaemonRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = DaemonResponse> + Send + 'static,
{
    let stream = Arc::new(stream);
    let writer_stream = Arc::clone(&stream);
    let (out_tx, mut out_rx) = mpsc::channel::<IpcWireMessage>(CLIENT_OUTBOUND_CAPACITY);

    let writer_task = tokio::spawn(async move {
        let mut writer = writer_stream.as_ref();
        while let Some(msg) = out_rx.recv().await {
            if let Err(err) = write_frame(&mut writer, &msg).await {
                tracing::debug!(error = %err, "IPC client writer exiting");
                break;
            }
        }
    });

    let event_tx = out_tx.clone();
    let mut event_shutdown = shutdown.clone();
    let event_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                changed = event_shutdown.changed() => {
                    if changed.is_err() || *event_shutdown.borrow() {
                        break;
                    }
                }
                evt = event_rx.recv() => {
                    match evt {
                        Ok(event) => {
                            if event_tx.send(IpcWireMessage::Event(event)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!(skipped, "IPC client lagged behind daemon event stream");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let mut reader = stream.as_ref();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            frame = read_frame(&mut reader) => {
                match frame {
                    Ok(Some(IpcWireMessage::Request(req_frame))) => {
                        let h = Arc::clone(&handler);
                        let tx = out_tx.clone();
                        tokio::spawn(async move {
                            let response = h(req_frame.request).await;
                            let _ = tx
                                .send(IpcWireMessage::Response(IpcResponseFrame {
                                    request_id: req_frame.request_id,
                                    response,
                                }))
                                .await;
                        });
                    }
                    Ok(Some(other)) => {
                        tracing::warn!(?other, "ignoring unexpected client-to-daemon IPC frame");
                    }
                    Ok(None) => break,
                    Err(err) => {
                        tracing::warn!(error = %err, "IPC client read error; closing connection");
                        break;
                    }
                }
            }
        }
    }

    drop(out_tx);
    event_task.abort();
    let _ = writer_task.await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::IpcClient;
    use std::time::Duration;
    use truongchat_protocol::{DaemonEvent, DaemonResponse, GroupId, PeerId, UserStatus};

    #[tokio::test]
    async fn event_flood_lag_does_not_disconnect_ipc_client() {
        let dir = std::env::temp_dir().join(format!(
            "tc-ipc-lag-{}-{}",
            std::process::id(),
            EVENT_BROADCAST_CAPACITY
        ));
        let _ = std::fs::create_dir_all(&dir);
        let endpoint = IpcEndpoint::for_dir(&dir);
        let server = IpcServer::bind(endpoint.clone()).expect("bind ipc server");
        let events = server.event_sender();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let server_task = tokio::spawn(server.serve(
            |req| async move {
                match req {
                    DaemonRequest::Ping => DaemonResponse::Pong {
                        protocol_version: 1,
                        timestamp_ms: 0,
                    },
                    _ => DaemonResponse::Ack,
                }
            },
            shutdown_rx,
        ));

        let client = IpcClient::connect(endpoint)
            .await
            .expect("connect ipc client");
        let mut evt_rx = client.subscribe_events();

        let group_id = GroupId("grp-lag-test".into());
        // Overflow the broadcast ring (> 512 events) to force RecvError::Lagged on the server task.
        for i in 0..(EVENT_BROADCAST_CAPACITY + 200) {
            let _ = events.send(DaemonEvent::PresenceChanged {
                group_id: group_id.clone(),
                peer_id: PeerId(format!("peer-{i}")),
                status: UserStatus::Online,
                status_text: None,
            });
        }

        // Wait briefly for lag to be logged and skipped.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Session must remain healthy: RPC still succeeds and post-flood events still arrive.
        let resp = client
            .request(DaemonRequest::Ping)
            .await
            .expect("RPC must succeed after event flood lag");
        assert!(matches!(resp, DaemonResponse::Pong { .. }));

        let marker_peer = PeerId("post-flood-marker".into());
        let _ = events.send(DaemonEvent::PresenceChanged {
            group_id,
            peer_id: marker_peer.clone(),
            status: UserStatus::Offline,
            status_text: None,
        });

        let saw_marker = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(evt) = evt_rx.recv().await {
                if matches!(
                    evt,
                    DaemonEvent::PresenceChanged {
                        ref peer_id,
                        status: UserStatus::Offline,
                        ..
                    } if peer_id == &marker_peer
                ) {
                    return true;
                }
            }
            false
        })
        .await
        .expect("timed out waiting for post-flood IPC event");
        assert!(saw_marker);

        client.close();
        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
