//! Headless background P2P & media daemon runtime for TruongChat.
//!
//! Can run either as the standalone `truongchat-daemon` binary or embedded in the single-binary
//! desktop executable when launched with `--daemon`.

pub mod backend;
pub mod link_preview;
pub mod local_backend;
pub mod loopback_ws;
pub mod p2p_backend;
pub mod power;
pub mod video_session;
pub mod voice_controller;

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rand::Rng;
use thiserror::Error;
use tokio::sync::{broadcast, oneshot, watch};
use truongchat_ipc::{
    IpcEndpoint, IpcError, IpcServer, ipc_auth_token_path, remove_auth_token,
    write_auth_token_atomic,
};
use truongchat_protocol::{DaemonEvent, DaemonRequest, PROTOCOL_VERSION, encode_hex};

pub use backend::{BackendFuture, DaemonBackend};
pub use local_backend::LocalDaemonBackend;
pub use loopback_ws::{LoopbackWsHandle, LoopbackWsServer};
pub use p2p_backend::{P2pBackendOptions, P2pDaemonBackend};
pub use power::DaemonWakeLock;
#[cfg(target_os = "macos")]
pub use truongchat_state_crdt::{
    KeyringSecretStore, StateCrdtError, keychain_recovery_needed, recover_from_keychain,
    uses_local_secret_file,
};

/// Validates a user- or IPC-supplied `DownloadBlob` destination path, rejecting empty strings,
/// embedded NUL bytes, path traversal (`..`), and paths lacking a file name.
pub fn validate_download_destination(raw: &str) -> Result<&Path, &'static str> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err("Destination path cannot be empty.");
    }
    if raw.contains('\0') {
        return Err("Destination path contains an invalid NUL byte.");
    }
    let path = Path::new(raw);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Destination path must not contain '..' traversal segments.");
    }
    let has_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| !n.is_empty() && n != "." && n != "..");
    if !has_name {
        return Err("Destination path must include a valid file name.");
    }
    Ok(path)
}

/// Configuration for launching the TruongChat daemon runtime.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    /// Directory where the daemon stores identity metadata, local blobs, and future CRDT shards.
    pub data_dir: PathBuf,
    /// Local IPC endpoint (`Unix` socket path or Windows named pipe).
    pub ipc_endpoint: IpcEndpoint,
}

impl DaemonConfig {
    /// Builds the default per-user configuration matching `src-tauri/src/data_home.rs`.
    pub fn default_for_user() -> Self {
        let data_dir = default_daemon_data_dir();
        let ipc_endpoint = IpcEndpoint::default_for_user();
        Self {
            data_dir,
            ipc_endpoint,
        }
    }

    /// Parses optional `--data-dir <path>` and `--ipc-socket <path>` flags from CLI args.
    pub fn from_args<I: IntoIterator<Item = String>>(args: I) -> Self {
        let mut cfg = Self::default_for_user();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            if arg == "--data-dir" {
                if let Some(dir) = iter.next() {
                    cfg.data_dir = PathBuf::from(dir);
                }
            } else if arg == "--ipc-socket"
                && let Some(path) = iter.next()
            {
                cfg.ipc_endpoint = IpcEndpoint::from_path(path);
            }
        }
        cfg
    }
}

/// Information reported once the daemon has bound its IPC and loopback WebSocket listeners.
#[derive(Debug, Clone)]
pub struct DaemonReadyInfo {
    pub ipc_endpoint: IpcEndpoint,
    pub ipc_auth_token: Option<String>,
    pub loopback_ws_url: String,
    pub loopback_ws_token: String,
}

struct TokenFileGuard(PathBuf);

impl Drop for TokenFileGuard {
    fn drop(&mut self) {
        remove_auth_token(&self.0);
    }
}

fn generate_ipc_auth_token() -> String {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    encode_hex(&raw)
}

/// Errors returned while booting or running the daemon.
#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("IPC error: {0}")]
    Ipc(#[from] IpcError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("P2P error: {0}")]
    P2p(#[from] truongchat_net_p2p::NetP2pError),
    #[error("state/identity error: {0}")]
    State(#[from] truongchat_state_crdt::StateCrdtError),
}

/// Runs the headless daemon using the real P2P/CRDT [`P2pDaemonBackend`] until shutdown or Ctrl+C.
pub async fn run_daemon(config: DaemonConfig) -> Result<(), DaemonError> {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            tracing::info!("received ctrl-c; shutting down truongchat-daemon");
            let _ = signal_tx.send(true);
        }
    });
    run_daemon_with_ready(config, shutdown_tx, shutdown_rx, None).await
}

/// Runs the daemon using persistent [`P2pDaemonBackend`] with caller-supplied shutdown channels
/// and optional readiness notification.
pub async fn run_daemon_with_ready(
    config: DaemonConfig,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    ready_tx: Option<oneshot::Sender<DaemonReadyInfo>>,
) -> Result<(), DaemonError> {
    let options = P2pBackendOptions::persistent(config.data_dir.clone());
    run_daemon_with_p2p_options(config, options, shutdown_tx, shutdown_rx, ready_tx).await
}

/// Runs the daemon using [`P2pDaemonBackend`] configured with explicit [`P2pBackendOptions`]
/// (e.g. [`P2pBackendOptions::ephemeral`] in headless tests so macOS Keychain is never prompted).
pub async fn run_daemon_with_p2p_options(
    config: DaemonConfig,
    options: P2pBackendOptions,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    ready_tx: Option<oneshot::Sender<DaemonReadyInfo>>,
) -> Result<(), DaemonError> {
    std::fs::create_dir_all(&config.data_dir)?;
    // Bind the socket BEFORE starting the backend or writing ipc.token so a second daemon hitting
    // AddrInUse never overwrites or deletes the live daemon's auth token file.
    let server = IpcServer::bind(config.ipc_endpoint.clone())?;
    let events = server.event_sender();
    let backend: Arc<dyn DaemonBackend> =
        Arc::new(P2pDaemonBackend::start(options, events, shutdown_tx.clone()).await?);
    // Write ipc.token only after backend initialization completes so connecting clients do not
    // time out in the IPC auth handshake while the backend is still opening SQLite/P2P state.
    let ipc_auth_token = generate_ipc_auth_token();
    let token_path = ipc_auth_token_path(&config.data_dir);
    write_auth_token_atomic(&token_path, &ipc_auth_token)?;
    let _token_guard = TokenFileGuard(token_path);
    let server = server.with_auth_token(ipc_auth_token);
    run_daemon_with_backend(server, backend, shutdown_tx, shutdown_rx, ready_tx).await
}

/// Runs the daemon with an already-bound [`IpcServer`] and any [`DaemonBackend`] implementation.
///
/// Integrators swap Lane B's real `net-p2p` + `state-crdt` backend directly into this entry point.
pub async fn run_daemon_with_backend(
    server: IpcServer,
    backend: Arc<dyn DaemonBackend>,
    _shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    ready_tx: Option<oneshot::Sender<DaemonReadyInfo>>,
) -> Result<(), DaemonError> {
    let ws = LoopbackWsServer::bind().await?;
    let ws_handle = ws.handle();
    backend.set_loopback_ws_handle(ws_handle.clone());

    let ready = DaemonReadyInfo {
        ipc_endpoint: server.endpoint().clone(),
        ipc_auth_token: server.auth_token().map(str::to_owned),
        loopback_ws_url: ws_handle.url().to_string(),
        loopback_ws_token: ws_handle.token().to_string(),
    };

    tracing::info!(
        protocol_version = PROTOCOL_VERSION,
        ipc_endpoint = %ready.ipc_endpoint.path,
        loopback_ws_url = %ready.loopback_ws_url,
        "truongchat-daemon started"
    );

    if let Some(tx) = ready_tx {
        let _ = tx.send(ready);
    }

    let ws_task = tokio::spawn(ws.serve(shutdown_rx.clone()));
    let wake_task = tokio::spawn(supervise_wake_lock(
        Arc::clone(&backend),
        shutdown_rx.clone(),
    ));
    let auto_lock_task = tokio::spawn(supervise_auto_lock(
        Arc::clone(&backend),
        shutdown_rx.clone(),
    ));

    let call_task = tokio::spawn(supervise_abandoned_call(
        Arc::clone(&backend),
        server.client_count(),
    ));

    let handler_backend = Arc::clone(&backend);
    let ipc_res = server
        .serve(
            move |req| {
                let backend = Arc::clone(&handler_backend);
                async move { backend.handle_request(req).await }
            },
            shutdown_rx,
        )
        .await;

    backend.shutdown().await;
    call_task.abort();
    auto_lock_task.abort();
    wake_task.abort();
    let _ = ws_task.await;
    ipc_res.map_err(DaemonError::Ipc)
}

/// Convenience helper for creating a standalone event broadcast channel matching [`IpcServer`].
pub fn event_channel() -> (
    broadcast::Sender<DaemonEvent>,
    broadcast::Receiver<DaemonEvent>,
) {
    broadcast::channel(512)
}

async fn supervise_wake_lock(backend: Arc<dyn DaemonBackend>, mut shutdown: watch::Receiver<bool>) {
    let mut guard: Option<DaemonWakeLock> = None;
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                match backend.busy_reason() {
                    Some(reason) if guard.is_none() => {
                        tracing::debug!(%reason, "acquiring daemon wake lock");
                        guard = Some(DaemonWakeLock::acquire(&reason));
                    }
                    None if guard.is_some() => {
                        tracing::debug!("releasing daemon wake lock");
                        guard = None;
                    }
                    _ => {}
                }
            }
        }
    }
    drop(guard);
}

async fn supervise_auto_lock(backend: Arc<dyn DaemonBackend>, mut shutdown: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    interval.tick().await; // skip immediate tick on startup
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                backend.check_auto_lock().await;
            }
        }
    }
}

/// How long a call goes on with no app connected. Longer than a client takes to reconnect.
const ABANDONED_CALL_GRACE: Duration = Duration::from_secs(5);

/// Ends a call, and with it the microphone and screen sharing, once the app is gone. Quitting
/// ends it at once; this covers a crash and a force quit. The daemon itself keeps running.
async fn supervise_abandoned_call(
    backend: Arc<dyn DaemonBackend>,
    mut clients: watch::Receiver<usize>,
) {
    loop {
        if clients.wait_for(|n| *n == 0).await.is_err() {
            return;
        }
        let back = tokio::time::timeout(ABANDONED_CALL_GRACE, clients.wait_for(|n| *n > 0)).await;
        if matches!(back, Ok(Err(_))) {
            return;
        }
        if back.is_err() && backend.busy_reason().is_some() {
            tracing::info!("no app connected; leaving the voice channel");
            backend
                .handle_request(DaemonRequest::LeaveVoiceChannel)
                .await;
        }
        if clients.wait_for(|n| *n > 0).await.is_err() {
            return;
        }
    }
}

/// Returns a friendly default display name derived from the OS username (title-cased with
/// separators turned into spaces), falling back to `"User"` if unavailable.
///
/// Never returns an empty string, `"Peer"`, or a raw hex `PeerId`.
pub(crate) fn friendly_default_display_name() -> String {
    let raw = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .unwrap_or_default();
    format_friendly_name(&raw)
}

pub(crate) fn format_friendly_name(raw: &str) -> String {
    let cleaned: Vec<String> = raw
        .split(['_', '.', '-'])
        .flat_map(str::split_whitespace)
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if cleaned.is_empty() {
        "User".to_owned()
    } else {
        cleaned.join(" ")
    }
}

fn default_daemon_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("TruongChat")
            .join("data")
            .join("daemon");
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local)
            .join("TruongChat")
            .join("data")
            .join("daemon");
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg)
                .join("TruongChat")
                .join("data")
                .join("daemon");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("TruongChat")
                .join("data")
                .join("daemon");
        }
    }
    std::env::temp_dir().join("truongchat-daemon")
}

#[cfg(test)]
mod tests {
    use super::*;
    use truongchat_ipc::IpcClient;
    use truongchat_protocol::{ChannelKind, DaemonResponse, GroupId};

    #[tokio::test]
    async fn daemon_ipc_and_loopback_ws_end_to_end() {
        let dir = std::env::temp_dir().join(format!("tc-daemon-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let endpoint = IpcEndpoint::for_dir(&dir);
        let config = DaemonConfig {
            data_dir: dir.clone(),
            ipc_endpoint: endpoint.clone(),
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let daemon_task = tokio::spawn(run_daemon_with_p2p_options(
            config,
            P2pBackendOptions::ephemeral(),
            shutdown_tx,
            shutdown_rx,
            Some(ready_tx),
        ));

        let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("daemon ready timeout")
            .expect("daemon ready info");
        assert!(ready.loopback_ws_url.starts_with("ws://127.0.0.1:"));
        assert_eq!(ready.loopback_ws_token.len(), 64);
        let ipc_token = ready
            .ipc_auth_token
            .clone()
            .expect("daemon must issue per-launch IPC auth token");
        assert_eq!(ipc_token.len(), 64);
        assert_eq!(
            truongchat_ipc::read_auth_token(&ipc_auth_token_path(&dir))
                .unwrap()
                .as_deref(),
            Some(ipc_token.as_str())
        );

        let client = IpcClient::with_auth_token(endpoint, ipc_token)
            .await
            .expect("connect daemon");
        let mut events = client.subscribe_events();
        tokio::time::sleep(Duration::from_millis(25)).await;

        assert!(matches!(
            client.request(DaemonRequest::Ping).await.unwrap(),
            DaemonResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                ..
            }
        ));

        let DaemonResponse::GroupCreated(group) = client
            .request(DaemonRequest::CreateGroup {
                name: "E2E Crew".into(),
                description: None,
            })
            .await
            .unwrap()
        else {
            panic!("expected GroupCreated");
        };

        let evt = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let evt = events.recv().await.expect("event received");
                if matches!(&evt, DaemonEvent::GroupUpdated(g) if g.id == group.id) {
                    return evt;
                }
            }
        })
        .await
        .expect("event timeout");
        assert!(matches!(evt, DaemonEvent::GroupUpdated(g) if g.id == group.id));

        let DaemonResponse::Channels(channels) = client
            .request(DaemonRequest::ListChannels {
                group_id: group.id.clone(),
            })
            .await
            .unwrap()
        else {
            panic!("expected Channels");
        };
        let voice = channels
            .iter()
            .find(|c| c.kind == ChannelKind::Voice)
            .unwrap();
        let DaemonResponse::VoiceJoined(snap) = client
            .request(DaemonRequest::JoinVoiceChannel {
                group_id: group.id,
                channel_id: voice.id.clone(),
            })
            .await
            .unwrap()
        else {
            panic!("expected VoiceJoined");
        };
        assert_eq!(
            snap.loopback_ws_url.as_deref(),
            Some(ready.loopback_ws_url.as_str())
        );
        assert_eq!(
            snap.loopback_ws_token.as_deref(),
            Some(ready.loopback_ws_token.as_str())
        );

        assert_eq!(
            client.request(DaemonRequest::Shutdown).await.unwrap(),
            DaemonResponse::Ack
        );
        client.close();
        tokio::time::timeout(Duration::from_secs(5), daemon_task)
            .await
            .expect("daemon shutdown timeout")
            .expect("daemon join")
            .expect("daemon clean exit");
        assert!(
            !ipc_auth_token_path(&dir).exists(),
            "ipc.token must be removed cleanly on shutdown"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_call_ends_once_the_app_is_gone_but_survives_a_reconnect() {
        async fn someone_in_call(client: &IpcClient, group_id: &GroupId) -> bool {
            let DaemonResponse::VoicePresence(calls) = client
                .request(DaemonRequest::GetVoicePresence {
                    group_id: group_id.clone(),
                })
                .await
                .unwrap()
            else {
                panic!("expected VoicePresence");
            };
            calls.iter().any(|call| !call.participants.is_empty())
        }

        let dir = std::env::temp_dir().join(format!("tc-daemon-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let endpoint = IpcEndpoint::for_dir(&dir);
        let config = DaemonConfig {
            data_dir: dir.clone(),
            ipc_endpoint: endpoint.clone(),
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let daemon_task = tokio::spawn(run_daemon_with_p2p_options(
            config,
            P2pBackendOptions::ephemeral(),
            shutdown_tx,
            shutdown_rx,
            Some(ready_tx),
        ));
        let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("daemon ready timeout")
            .expect("daemon ready info");
        let token = ready.ipc_auth_token.expect("token");
        let connect = || IpcClient::with_auth_token(endpoint.clone(), token.clone());

        let client = connect().await.unwrap();
        let DaemonResponse::GroupCreated(group) = client
            .request(DaemonRequest::CreateGroup {
                name: "Crew".into(),
                description: None,
            })
            .await
            .unwrap()
        else {
            panic!("expected GroupCreated");
        };
        let DaemonResponse::Channels(channels) = client
            .request(DaemonRequest::ListChannels {
                group_id: group.id.clone(),
            })
            .await
            .unwrap()
        else {
            panic!("expected Channels");
        };
        let voice = channels
            .iter()
            .find(|c| c.kind == ChannelKind::Voice)
            .unwrap();
        let joined = client
            .request(DaemonRequest::JoinVoiceChannel {
                group_id: group.id.clone(),
                channel_id: voice.id.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(joined, DaemonResponse::VoiceJoined(_)));

        client.close();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let client = connect().await.unwrap();
        tokio::time::sleep(ABANDONED_CALL_GRACE).await;
        assert!(someone_in_call(&client, &group.id).await);

        client.close();
        tokio::time::sleep(ABANDONED_CALL_GRACE + Duration::from_secs(2)).await;
        let client = connect().await.unwrap();
        assert!(!someone_in_call(&client, &group.id).await);

        let _ = client.request(DaemonRequest::Shutdown).await;
        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(5), daemon_task).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn second_daemon_bind_conflict_preserves_live_ipc_token() {
        let dir = std::env::temp_dir().join(format!(
            "truongchat-daemon-conflict-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let endpoint = IpcEndpoint::for_dir(&dir);
        let config = DaemonConfig {
            data_dir: dir.clone(),
            ipc_endpoint: endpoint.clone(),
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let daemon_task = tokio::spawn(run_daemon_with_p2p_options(
            config.clone(),
            P2pBackendOptions::ephemeral(),
            shutdown_tx,
            shutdown_rx,
            Some(ready_tx),
        ));
        let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("daemon ready timeout")
            .expect("daemon ready");
        let live_token = ready.ipc_auth_token.expect("live token");
        let token_path = ipc_auth_token_path(&dir);

        // Attempting to start a second daemon on the same endpoint must fail without
        // overwriting or deleting the live daemon's ipc.token file.
        let (tx2, rx2) = watch::channel(false);
        let err =
            run_daemon_with_p2p_options(config, P2pBackendOptions::ephemeral(), tx2, rx2, None)
                .await
                .expect_err("second daemon must fail with AddrInUse");
        assert!(matches!(err, DaemonError::Ipc(IpcError::Io(_))));
        assert_eq!(
            truongchat_ipc::read_auth_token(&token_path)
                .unwrap()
                .as_deref(),
            Some(live_token.as_str()),
            "live ipc.token must remain intact after second daemon bind conflict"
        );

        let client = IpcClient::with_auth_token(endpoint, live_token)
            .await
            .expect("live daemon must still accept original token");
        assert_eq!(
            client.request(DaemonRequest::Shutdown).await.unwrap(),
            DaemonResponse::Ack
        );
        client.close();
        let _ = tokio::time::timeout(Duration::from_secs(5), daemon_task).await;
        assert!(!token_path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn friendly_name_formats_os_usernames() {
        assert_eq!(format_friendly_name("alice"), "Alice");
        assert_eq!(format_friendly_name("ian_truong"), "Ian Truong");
        assert_eq!(format_friendly_name("jane.doe-dev"), "Jane Doe Dev");
        assert_eq!(format_friendly_name("   "), "User");
        assert_eq!(format_friendly_name(""), "User");
        assert_eq!(format_friendly_name("___"), "User");
    }
}
