//! Multi-client local IPC server built on `interprocess::local_socket::tokio`.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::prelude::*;
use interprocess::local_socket::tokio::{Listener, Stream};
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use tokio::task::JoinSet;
use truongchat_protocol::{
    DaemonEvent, DaemonRequest, DaemonResponse, IpcResponseFrame, IpcWireMessage,
};

use crate::{IpcEndpoint, IpcError, read_frame, server_auth_handshake, write_frame};

const EVENT_BROADCAST_CAPACITY: usize = 512;
const CLIENT_OUTBOUND_CAPACITY: usize = 256;
const MAX_CONCURRENT_IPC_CLIENTS: usize = 32;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Local IPC server that accepts multiple UI/tray clients, dispatches concurrent RPC requests,
/// and fans out asynchronous [`DaemonEvent`] push frames.
pub struct IpcServer {
    endpoint: IpcEndpoint,
    listener: Listener,
    events: broadcast::Sender<DaemonEvent>,
    cleanup_path: Option<PathBuf>,
    auth_token: Option<Arc<String>>,
    clients: watch::Sender<usize>,
}

/// Counts one accepted client for as long as it is connected.
struct ClientCount(watch::Sender<usize>);

impl ClientCount {
    fn add(clients: watch::Sender<usize>) -> Self {
        clients.send_modify(|n| *n += 1);
        Self(clients)
    }
}

impl Drop for ClientCount {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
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
            auth_token: None,
            clients: watch::channel(0).0,
        })
    }

    /// Requires every connecting client to present `token` in the initial auth handshake
    /// before any [`DaemonRequest`] is dispatched or any [`DaemonEvent`] is streamed.
    pub fn with_auth_token(mut self, token: impl Into<String>) -> Self {
        self.auth_token = Some(Arc::new(token.into()));
        self
    }

    /// Returns the configured IPC bearer token, if token auth is enabled.
    pub fn auth_token(&self) -> Option<&str> {
        self.auth_token.as_deref().map(String::as_str)
    }

    /// Returns the endpoint this server is bound to.
    pub fn endpoint(&self) -> &IpcEndpoint {
        &self.endpoint
    }

    /// How many clients are connected right now, kept up to date.
    pub fn client_count(&self) -> watch::Receiver<usize> {
        self.clients.subscribe()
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
        let auth_token = self.auth_token.clone();
        let clients = self.clients;
        let client_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_IPC_CLIENTS));
        let mut client_tasks: JoinSet<()> = JoinSet::new();

        loop {
            while client_tasks.try_join_next().is_some() {}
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
                            let Ok(permit) = Arc::clone(&client_permits).try_acquire_owned() else {
                                tracing::warn!(
                                    max_clients = MAX_CONCURRENT_IPC_CLIENTS,
                                    "IPC client limit reached; dropping excess connection"
                                );
                                drop(stream);
                                continue;
                            };
                            let h = Arc::clone(&handler);
                            let event_rx = events.subscribe();
                            let client_shutdown = shutdown.clone();
                            let client_auth = auth_token.clone();
                            let client_count = clients.clone();
                            client_tasks.spawn(async move {
                                let _permit = permit;
                                handle_client(
                                    stream,
                                    h,
                                    event_rx,
                                    client_shutdown,
                                    client_auth,
                                    client_count,
                                )
                                .await;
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
        if tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while client_tasks.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            client_tasks.abort_all();
            while client_tasks.join_next().await.is_some() {}
        }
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
    auth_token: Option<Arc<String>>,
    clients: watch::Sender<usize>,
) where
    F: Fn(DaemonRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = DaemonResponse> + Send + 'static,
{
    let stream = Arc::new(stream);
    if let Some(expected) = auth_token.as_deref() {
        let mut reader = stream.as_ref();
        let mut writer = stream.as_ref();
        match server_auth_handshake(&mut reader, &mut writer, expected.as_str()).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!("rejected unauthenticated IPC client");
                return;
            }
            Err(err) => {
                tracing::warn!(error = %err, "IPC auth handshake failed; closing connection");
                return;
            }
        }
    }
    let _count = ClientCount::add(clients);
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
    let mut rpc_tasks: JoinSet<()> = JoinSet::new();
    loop {
        while rpc_tasks.try_join_next().is_some() {}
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
                        rpc_tasks.spawn(async move {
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
                        let kind = match other {
                            IpcWireMessage::Request(_) => "request",
                            IpcWireMessage::Response(_) => "response",
                            IpcWireMessage::Event(_) => "event",
                        };
                        tracing::warn!(frame_kind = kind, "ignoring unexpected client-to-daemon IPC frame");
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

    if tokio::time::timeout(Duration::from_millis(100), async {
        while rpc_tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        rpc_tasks.abort_all();
        while rpc_tasks.join_next().await.is_some() {}
    }
    drop(out_tx);
    event_task.abort();
    let _ = event_task.await;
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

    #[tokio::test]
    async fn ipc_server_caps_concurrent_clients_and_shuts_down_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "tc-ipc-cap-{}-{}",
            std::process::id(),
            MAX_CONCURRENT_IPC_CLIENTS
        ));
        let _ = std::fs::create_dir_all(&dir);
        let endpoint = IpcEndpoint::for_dir(&dir);
        let server = IpcServer::bind(endpoint.clone()).expect("bind ipc server");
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

        let mut clients = Vec::with_capacity(MAX_CONCURRENT_IPC_CLIENTS);
        for _ in 0..MAX_CONCURRENT_IPC_CLIENTS {
            let client = IpcClient::connect(endpoint.clone())
                .await
                .expect("connect within cap");
            assert!(matches!(
                client.request(DaemonRequest::Ping).await,
                Ok(DaemonResponse::Pong { .. })
            ));
            clients.push(client);
        }

        // The 33rd client may connect at socket level and then be dropped by the server cap.
        if let Ok(overflow) = IpcClient::connect(endpoint.clone()).await {
            let res = tokio::time::timeout(
                Duration::from_millis(500),
                overflow.request(DaemonRequest::Ping),
            )
            .await;
            assert!(
                !matches!(res, Ok(Ok(DaemonResponse::Pong { .. }))),
                "overflow IPC client must not be served past MAX_CONCURRENT_IPC_CLIENTS"
            );
            overflow.close();
        }

        for c in clients {
            c.close();
        }
        let _ = shutdown_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("ipc clean shutdown timeout")
            .expect("server join")
            .expect("server ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ipc_auth_token_rejects_missing_and_wrong_tokens_and_accepts_valid() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!(
            "tc-ipc-auth-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let token_path = crate::ipc_auth_token_path(&dir);
        let valid_token = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
        crate::write_auth_token_atomic(&token_path, valid_token).expect("write token file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&token_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "ipc.token must be owner-only 0600");
        }
        assert_eq!(
            crate::read_auth_token(&token_path).unwrap().as_deref(),
            Some(valid_token)
        );

        let endpoint = IpcEndpoint::for_dir(&dir);
        let server = IpcServer::bind(endpoint.clone())
            .expect("bind ipc server")
            .with_auth_token(valid_token);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let dispatched = Arc::new(AtomicUsize::new(0));
        let dispatched_srv = Arc::clone(&dispatched);

        let server_task = tokio::spawn(server.serve(
            move |req| {
                let dispatched = Arc::clone(&dispatched_srv);
                async move {
                    dispatched.fetch_add(1, Ordering::SeqCst);
                    match req {
                        DaemonRequest::Ping => DaemonResponse::Pong {
                            protocol_version: 1,
                            timestamp_ms: 42,
                        },
                        _ => DaemonResponse::Ack,
                    }
                }
            },
            shutdown_rx,
        ));

        // 1. Missing token: unauthenticated client must be rejected and handler NEVER invoked.
        let unauth = IpcClient::connect(endpoint.clone())
            .await
            .expect("socket connect");
        let missing_res = tokio::time::timeout(
            Duration::from_millis(500),
            unauth.request(DaemonRequest::Ping),
        )
        .await;
        assert!(
            !matches!(missing_res, Ok(Ok(DaemonResponse::Pong { .. }))),
            "missing token must be rejected"
        );
        unauth.close();
        assert_eq!(dispatched.load(Ordering::SeqCst), 0);

        // 2. Wrong token: rejected immediately with Unauthorized.
        let wrong_res = IpcClient::with_auth_token(endpoint.clone(), "deadbeef".repeat(8)).await;
        assert!(matches!(wrong_res, Err(IpcError::Unauthorized)));
        assert_eq!(dispatched.load(Ordering::SeqCst), 0);

        // 3. Valid token: connects and dispatches RPC normally.
        let client = IpcClient::with_auth_token(endpoint, valid_token)
            .await
            .expect("valid token must succeed");
        let resp = client
            .request(DaemonRequest::Ping)
            .await
            .expect("authenticated ping");
        assert!(matches!(
            resp,
            DaemonResponse::Pong {
                timestamp_ms: 42,
                ..
            }
        ));
        assert_eq!(dispatched.load(Ordering::SeqCst), 1);

        client.close();
        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
        crate::remove_auth_token(&token_path);
        assert!(!token_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ipc_client_reloads_rotated_auth_token_on_reconnect() {
        let dir = std::env::temp_dir().join(format!(
            "tc-ipc-rotate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let token_path = crate::ipc_auth_token_path(&dir);
        let token_a = "11".repeat(32);
        let token_b = "22".repeat(32);
        crate::write_auth_token_atomic(&token_path, &token_a).expect("write token A");

        let endpoint = IpcEndpoint::for_dir(&dir);
        let server_a = IpcServer::bind(endpoint.clone())
            .expect("bind server A")
            .with_auth_token(token_a.clone());
        let (tx_a, rx_a) = watch::channel(false);
        let task_a = tokio::spawn(server_a.serve(
            |req| async move {
                match req {
                    DaemonRequest::Ping => DaemonResponse::Pong {
                        protocol_version: 1,
                        timestamp_ms: 1,
                    },
                    _ => DaemonResponse::Ack,
                }
            },
            rx_a,
        ));

        let client =
            IpcClient::with_auth_token_and_path(endpoint.clone(), token_a, token_path.clone())
                .await
                .expect("connect with token A");
        assert!(matches!(
            client.request(DaemonRequest::Ping).await.unwrap(),
            DaemonResponse::Pong {
                timestamp_ms: 1,
                ..
            }
        ));

        // Simulate daemon restart rotating ipc.token to token B.
        let _ = tx_a.send(true);
        let _ = task_a.await;
        crate::write_auth_token_atomic(&token_path, &token_b).expect("write token B");

        // On Windows, named-pipe teardown after server A's listener drops (while the spawned
        // client-handler task is closing its pipe handle) can briefly return ERROR_ACCESS_DENIED
        // (PermissionDenied) on immediate re-bind with FILE_FLAG_FIRST_PIPE_INSTANCE.
        let bind_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let server_b = loop {
            match IpcServer::bind(endpoint.clone()) {
                Ok(srv) => break srv.with_auth_token(token_b.clone()),
                Err(IpcError::Io(ref e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::PermissionDenied
                            | std::io::ErrorKind::AlreadyExists
                            | std::io::ErrorKind::AddrInUse
                    ) && tokio::time::Instant::now() < bind_deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => panic!("bind server B: {err:?}"),
            }
        };
        let (tx_b, rx_b) = watch::channel(false);
        let task_b = tokio::spawn(server_b.serve(
            |req| async move {
                match req {
                    DaemonRequest::Ping => DaemonResponse::Pong {
                        protocol_version: 1,
                        timestamp_ms: 2,
                    },
                    _ => DaemonResponse::Ack,
                }
            },
            rx_b,
        ));

        // Wait until the client observes server A closing, then reconnects to server B
        // using the rotated token B read from disk.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let got_server_b = loop {
            if let Ok(DaemonResponse::Pong {
                timestamp_ms: 2, ..
            }) = client.request(DaemonRequest::Ping).await
            {
                break true;
            }
            if tokio::time::Instant::now() >= deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert!(
            got_server_b,
            "client must reconnect to server B using rotated token B"
        );

        client.close();
        let _ = tx_b.send(true);
        let _ = task_b.await;
        crate::remove_auth_token(&token_path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
