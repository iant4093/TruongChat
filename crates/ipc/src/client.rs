//! Auto-reconnecting async IPC client with request correlation and push-event subscription.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use interprocess::local_socket::tokio::Stream;
use interprocess::local_socket::tokio::prelude::*;
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};
use truongchat_protocol::{
    DaemonEvent, DaemonRequest, DaemonResponse, IpcRequestFrame, IpcWireMessage,
};

use crate::{
    IpcEndpoint, IpcError, client_auth_handshake, read_auth_token, read_frame, write_frame,
};

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_OUTBOUND_CAPACITY: usize = 256;
const EVENT_SUBSCRIBER_CAPACITY: usize = 512;
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

struct ClientInner {
    endpoint: IpcEndpoint,
    auth_token: Mutex<Option<Arc<String>>>,
    auth_token_path: Option<PathBuf>,
    pending: Mutex<HashMap<u64, oneshot::Sender<DaemonResponse>>>,
    next_id: AtomicU64,
    outbound: Mutex<Option<mpsc::Sender<IpcWireMessage>>>,
    connected: AtomicBool,
    connected_notify: Notify,
    subscribers: Mutex<Vec<mpsc::Sender<DaemonEvent>>>,
    shutdown_tx: watch::Sender<bool>,
}

/// Cloneable async client for communicating with `truongchat-daemon` over local IPC.
#[derive(Clone)]
pub struct IpcClient {
    inner: Arc<ClientInner>,
}

impl IpcClient {
    /// Connects to `endpoint` immediately, returning an error if the server is not yet listening.
    ///
    /// Once connected, a background task automatically reconnects if the daemon restarts.
    pub async fn connect(endpoint: IpcEndpoint) -> Result<Self, IpcError> {
        Self::connect_inner(endpoint, None, None).await
    }

    /// Connects to `endpoint` and authenticates immediately with a per-launch hex bearer token.
    ///
    /// Returns [`IpcError::Unauthorized`] immediately if the server rejects the token.
    pub async fn with_auth_token(
        endpoint: IpcEndpoint,
        token: impl Into<String>,
    ) -> Result<Self, IpcError> {
        Self::connect_inner(endpoint, Some(Arc::new(token.into())), None).await
    }

    /// Connects to `endpoint` using `token`, and re-reads `token_path` on subsequent reconnects
    /// so a restarted daemon that rotates `ipc.token` is picked up automatically.
    pub async fn with_auth_token_and_path(
        endpoint: IpcEndpoint,
        token: impl Into<String>,
        token_path: PathBuf,
    ) -> Result<Self, IpcError> {
        Self::connect_inner(endpoint, Some(Arc::new(token.into())), Some(token_path)).await
    }

    async fn connect_inner(
        endpoint: IpcEndpoint,
        auth_token: Option<Arc<String>>,
        auth_token_path: Option<PathBuf>,
    ) -> Result<Self, IpcError> {
        let name = endpoint.to_fs_name()?;
        let stream = Stream::connect(name).await?;
        if let Some(ref token) = auth_token {
            let mut reader = &stream;
            let mut writer = &stream;
            client_auth_handshake(&mut reader, &mut writer, token.as_str()).await?;
        }
        let client = Self::create(endpoint, auth_token, auth_token_path);
        let inner = Arc::clone(&client.inner);
        let shutdown_rx = inner.shutdown_tx.subscribe();
        let ready = Arc::new(Notify::new());
        let ready_wait = Arc::clone(&ready);
        tokio::spawn(async move {
            run_connection_loop(inner, Some(stream), Some(ready), shutdown_rx).await;
        });
        ready_wait.notified().await;
        Ok(client)
    }

    /// Creates a client that connects and auto-reconnects in the background with bounded backoff.
    pub fn new_reconnecting(endpoint: IpcEndpoint) -> Self {
        let client = Self::create(endpoint, None, None);
        let inner = Arc::clone(&client.inner);
        let shutdown_rx = inner.shutdown_tx.subscribe();
        tokio::spawn(async move {
            run_connection_loop(inner, None, None, shutdown_rx).await;
        });
        client
    }

    fn create(
        endpoint: IpcEndpoint,
        auth_token: Option<Arc<String>>,
        auth_token_path: Option<PathBuf>,
    ) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            inner: Arc::new(ClientInner {
                endpoint,
                auth_token: Mutex::new(auth_token),
                auth_token_path,
                pending: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(1),
                outbound: Mutex::new(None),
                connected: AtomicBool::new(false),
                connected_notify: Notify::new(),
                subscribers: Mutex::new(Vec::new()),
                shutdown_tx,
            }),
        }
    }

    /// Returns `true` when an active IPC stream is currently connected to the daemon.
    pub fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::Acquire)
    }

    /// Waits up to `timeout` for the client to establish a connection.
    pub async fn wait_connected(&self, timeout: Duration) -> Result<(), IpcError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.is_connected() {
                return Ok(());
            }
            if *self.inner.shutdown_tx.borrow() {
                return Err(IpcError::Disconnected);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(IpcError::Timeout);
            }
            if tokio::time::timeout(remaining, self.inner.connected_notify.notified())
                .await
                .is_err()
            {
                return if self.is_connected() {
                    Ok(())
                } else {
                    Err(IpcError::Timeout)
                };
            }
        }
    }

    /// Sends a [`DaemonRequest`] and awaits its correlated [`DaemonResponse`].
    pub async fn request(&self, request: DaemonRequest) -> Result<DaemonResponse, IpcError> {
        self.request_with_timeout(request, DEFAULT_REQUEST_TIMEOUT)
            .await
    }

    /// Sends a [`DaemonRequest`] with an explicit timeout.
    pub async fn request_with_timeout(
        &self,
        request: DaemonRequest,
        timeout: Duration,
    ) -> Result<DaemonResponse, IpcError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let out_tx = loop {
            if *self.inner.shutdown_tx.borrow() {
                return Err(IpcError::Disconnected);
            }
            if let Some(tx) = self.inner.outbound.lock().await.clone() {
                break tx;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(IpcError::Timeout);
            }
            let _ = tokio::time::timeout(remaining, self.inner.connected_notify.notified()).await;
        };

        let request_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (resp_tx, resp_rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(request_id, resp_tx);

        let frame = IpcWireMessage::Request(IpcRequestFrame {
            request_id,
            request,
        });
        if out_tx.send(frame).await.is_err() {
            self.inner.pending.lock().await.remove(&request_id);
            return Err(IpcError::Disconnected);
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, resp_rx).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => Err(IpcError::Disconnected),
            Err(_) => {
                self.inner.pending.lock().await.remove(&request_id);
                Err(IpcError::Timeout)
            }
        }
    }

    /// Subscribes to asynchronous [`DaemonEvent`] push notifications from the daemon.
    pub fn subscribe_events(&self) -> mpsc::Receiver<DaemonEvent> {
        let (tx, rx) = mpsc::channel(EVENT_SUBSCRIBER_CAPACITY);
        let inner = Arc::clone(&self.inner);
        if let Ok(mut subs) = inner.subscribers.try_lock() {
            subs.push(tx);
        } else {
            tokio::spawn(async move {
                inner.subscribers.lock().await.push(tx);
            });
        }
        rx
    }

    /// Stops the background connection loop and fails any pending requests.
    pub fn close(&self) {
        let _ = self.inner.shutdown_tx.send(true);
    }
}

async fn run_connection_loop(
    inner: Arc<ClientInner>,
    mut initial_stream: Option<Stream>,
    mut initial_ready: Option<Arc<Notify>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut backoff = INITIAL_RECONNECT_BACKOFF;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let stream = if let Some(s) = initial_stream.take() {
            s
        } else {
            let active_token = if let Some(ref token_path) = inner.auth_token_path {
                match read_auth_token(token_path) {
                    Ok(Some(fresh)) => {
                        let fresh = Arc::new(fresh);
                        *inner.auth_token.lock().await = Some(Arc::clone(&fresh));
                        Some(fresh)
                    }
                    Ok(None) => inner.auth_token.lock().await.clone(),
                    Err(err) => {
                        tracing::debug!(error = %err, "failed to refresh IPC auth token; using cached token");
                        inner.auth_token.lock().await.clone()
                    }
                }
            } else {
                inner.auth_token.lock().await.clone()
            };
            let connect_res = match inner.endpoint.to_fs_name() {
                Ok(name) => match Stream::connect(name).await {
                    Ok(s) => {
                        if let Some(ref token) = active_token {
                            let mut reader = &s;
                            let mut writer = &s;
                            match client_auth_handshake(&mut reader, &mut writer, token.as_str())
                                .await
                            {
                                Ok(()) => Ok(s),
                                Err(err) => Err(err),
                            }
                        } else {
                            Ok(s)
                        }
                    }
                    Err(e) => Err(IpcError::Io(e)),
                },
                Err(e) => Err(e),
            };
            match connect_res {
                Ok(s) => s,
                Err(err) => {
                    tracing::debug!(error = %err, endpoint = %inner.endpoint.path, "IPC connect failed; retrying");
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                    continue;
                }
            }
        };

        backoff = INITIAL_RECONNECT_BACKOFF;
        let stream = Arc::new(stream);
        let writer_stream = Arc::clone(&stream);
        let (out_tx, mut out_rx) = mpsc::channel::<IpcWireMessage>(CLIENT_OUTBOUND_CAPACITY);

        *inner.outbound.lock().await = Some(out_tx);
        inner.connected.store(true, Ordering::Release);
        inner.connected_notify.notify_waiters();
        if let Some(ready) = initial_ready.take() {
            ready.notify_one();
        }

        let writer_task = tokio::spawn(async move {
            let mut writer = writer_stream.as_ref();
            while let Some(msg) = out_rx.recv().await {
                if let Err(err) = write_frame(&mut writer, &msg).await {
                    tracing::debug!(error = %err, "IPC client writer stopped");
                    break;
                }
            }
        });

        let mut reader = stream.as_ref();
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                frame = read_frame(&mut reader) => {
                    match frame {
                        Ok(Some(IpcWireMessage::Response(resp))) => {
                            if let Some(tx) = inner.pending.lock().await.remove(&resp.request_id) {
                                let _ = tx.send(resp.response);
                            }
                        }
                        Ok(Some(IpcWireMessage::Event(event))) => {
                            let mut subs = inner.subscribers.lock().await;
                            subs.retain(|tx| match tx.try_send(event.clone()) {
                                Ok(()) => true,
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    tracing::warn!("dropping daemon event for slow subscriber");
                                    true
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => false,
                            });
                        }
                        Ok(Some(IpcWireMessage::Request(_))) => {
                            tracing::warn!("ignoring unexpected server-to-client request frame");
                        }
                        Ok(None) => break,
                        Err(err) => {
                            tracing::debug!(error = %err, "IPC client read error");
                            break;
                        }
                    }
                }
            }
        }

        inner.connected.store(false, Ordering::Release);
        *inner.outbound.lock().await = None;
        writer_task.abort();
        // Fail any in-flight requests on the dropped connection.
        inner.pending.lock().await.clear();

        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
    }

    inner.connected.store(false, Ordering::Release);
    *inner.outbound.lock().await = None;
    inner.pending.lock().await.clear();
    if let Some(ready) = initial_ready.take() {
        ready.notify_one();
    }
}
