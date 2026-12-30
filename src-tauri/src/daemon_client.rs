//! IPC bridge connecting the Tauri desktop shell to `truongchat-daemon`.
//!
//! Connects to an already-running daemon over `truongchat-ipc`. If none is reachable, spawns the
//! current executable with `--daemon` (detached) and retries with bounded backoff, falling back
//! gracefully to an in-process daemon task if spawning fails in test environments.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use tauri::{AppHandle, Emitter};
use tokio::sync::{oneshot, watch, Mutex as AsyncMutex};
use truongchat_daemon::{run_daemon_with_ready, DaemonConfig};
use truongchat_ipc::{ipc_auth_token_path, read_auth_token, IpcClient, IpcEndpoint};
use truongchat_protocol::{
    BlobHash, BlobTransferState, DaemonEvent, DaemonRequest, DaemonResponse, DaemonStatus, PeerId,
    VoicePresenceSnapshot,
};

use crate::power::SleepGuard;

/// Frontend event name used when forwarding [`DaemonEvent`] push frames from the daemon.
pub const DAEMON_EVENT_NAME: &str = "daemon-event";

const CONNECT_ATTEMPTS: usize = 20;
const INITIAL_RETRY_MS: u64 = 50;
const MAX_RETRY_MS: u64 = 250;

struct ActivityState {
    local_peer_id: Option<PeerId>,
    voice: Option<VoicePresenceSnapshot>,
    active_transfers: BTreeSet<BlobHash>,
    sleep_guard: Option<SleepGuard>,
}

impl ActivityState {
    fn new() -> Self {
        Self {
            local_peer_id: None,
            voice: None,
            active_transfers: BTreeSet::new(),
            sleep_guard: None,
        }
    }

    fn is_screen_sharing(&self) -> bool {
        let Some(ref v) = self.voice else {
            return false;
        };
        if let Some(ref self_peer) = self.local_peer_id {
            v.active_screen_sharer.as_ref() == Some(self_peer)
        } else {
            v.active_screen_sharer.is_some()
        }
    }

    fn local_voice_flags(&self) -> (bool, bool, bool) {
        let Some(ref v) = self.voice else {
            return (false, false, false);
        };
        let entry = match self.local_peer_id.as_ref() {
            Some(me) => v.participants.iter().find(|p| &p.peer_id == me),
            None => v.participants.first(),
        };
        match entry {
            Some(e) => (true, e.muted, e.deafened),
            None => (false, false, false),
        }
    }

    fn busy_reason(&self) -> Option<String> {
        if self.is_screen_sharing() {
            return Some("Screen sharing is active".into());
        }
        if self.local_voice_flags().0 {
            return Some("You are in a voice call".into());
        }
        if !self.active_transfers.is_empty() {
            return Some("File transfers are in progress".into());
        }
        None
    }

    fn refresh_sleep_guard(&mut self) {
        match self.busy_reason() {
            Some(reason) if self.sleep_guard.is_none() => {
                self.sleep_guard = Some(SleepGuard::acquire(true, &reason));
            }
            None if self.sleep_guard.is_some() => {
                self.sleep_guard = None;
            }
            _ => {}
        }
    }
}

/// Managed bridge handle shared across Tauri commands, quit/update guards, and tray actions.
pub struct DaemonBridge {
    data_dir: PathBuf,
    endpoint: IpcEndpoint,
    client: AsyncMutex<Option<IpcClient>>,
    activity: Mutex<ActivityState>,
    in_process_shutdown: Mutex<Option<watch::Sender<bool>>>,
    /// Why the saved chats' keys couldn't be read, so macOS asks once per start and not on every
    /// reconnect.
    #[cfg(target_os = "macos")]
    keys_unavailable: Mutex<Option<&'static str>>,
}

impl DaemonBridge {
    /// Creates a new bridge targeting `data_dir` and the default per-user IPC endpoint.
    pub fn new(data_dir: PathBuf) -> Arc<Self> {
        let endpoint = IpcEndpoint::default_for_user();
        Arc::new(Self {
            data_dir,
            endpoint,
            client: AsyncMutex::new(None),
            activity: Mutex::new(ActivityState::new()),
            in_process_shutdown: Mutex::new(None),
            #[cfg(target_os = "macos")]
            keys_unavailable: Mutex::new(None),
        })
    }

    /// Eagerly connects to or launches the background daemon and starts forwarding events.
    pub fn start_background(self: &Arc<Self>, app: AppHandle) {
        let bridge = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            if let Err(err) = bridge.ensure_client(&app).await {
                tracing::warn!(error = %err, "initial daemon connection failed; will retry on request");
            }
        });
    }

    /// Returns a human-readable reason when a call, screen share, or transfer is active.
    pub fn busy_reason(&self) -> Option<String> {
        self.activity.lock().busy_reason()
    }

    /// Sends a [`DaemonRequest`] to the daemon, auto-launching or reconnecting if needed.
    pub async fn request(
        &self,
        app: &AppHandle,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, String> {
        let client = self.ensure_client(app).await?;
        let response = match client.request(request).await {
            Ok(resp) => resp,
            Err(err) => {
                tracing::warn!(error = %err, "daemon IPC request failed; dropping cached client");
                *self.client.lock().await = None;
                return Err(
                    "Lost connection to TruongChat's background service. Please try again.".into(),
                );
            }
        };
        self.observe_response(&response);
        Ok(response)
    }

    /// Fetches the current [`DaemonStatus`] from the daemon.
    pub async fn get_status(&self, app: &AppHandle) -> Result<DaemonStatus, String> {
        match self.request(app, DaemonRequest::GetStatus).await? {
            DaemonResponse::Status(status) => Ok(status),
            DaemonResponse::Error { code, message } => {
                tracing::warn!(code = %code, message = %message, "GetStatus returned daemon error");
                Err(message)
            }
            _ => Err("TruongChat is still starting up. Please try again in a moment.".into()),
        }
    }

    /// Executes a quick action triggered from the tray popover or tray menu.
    pub async fn tray_quick_action(
        &self,
        app: &AppHandle,
        action: &str,
    ) -> Result<DaemonStatus, String> {
        let req_res = match action {
            "toggle_mute" => {
                let (in_voice, muted, deafened) = self.activity.lock().local_voice_flags();
                if in_voice {
                    let next_muted = !muted;
                    let next_deafened = if next_muted { deafened } else { false };
                    Some(
                        self.request(
                            app,
                            DaemonRequest::SetVoiceState {
                                muted: next_muted,
                                deafened: next_deafened,
                            },
                        )
                        .await?,
                    )
                } else {
                    None
                }
            }
            "toggle_deafen" => {
                let (in_voice, muted, deafened) = self.activity.lock().local_voice_flags();
                if in_voice {
                    let next_deafened = !deafened;
                    Some(
                        self.request(
                            app,
                            DaemonRequest::SetVoiceState {
                                // Like the main window: the microphone stays off until unmuted.
                                muted: next_deafened || muted,
                                deafened: next_deafened,
                            },
                        )
                        .await?,
                    )
                } else {
                    None
                }
            }
            "toggle_screen_share" => {
                let (in_voice, sharing) = {
                    let a = self.activity.lock();
                    (a.local_voice_flags().0, a.is_screen_sharing())
                };
                if in_voice {
                    let req = if sharing {
                        DaemonRequest::StopScreenShare
                    } else {
                        DaemonRequest::StartScreenShare {
                            target_id: "default".into(),
                            fps: 60,
                            max_bitrate_kbps: 20_000,
                            capture_audio: true,
                        }
                    };
                    Some(self.request(app, req).await?)
                } else {
                    None
                }
            }
            "disconnect_voice" => Some(self.request(app, DaemonRequest::LeaveVoiceChannel).await?),
            other => {
                tracing::warn!(action = %other, "unknown tray quick action requested");
                return Err("That quick action isn't available right now.".into());
            }
        };
        if let Some(DaemonResponse::Error { code, message }) = req_res {
            if code != "app_locked" {
                return Err(message);
            }
            tracing::debug!(action = %action, "ignoring tray quick action while app is locked");
        }
        self.get_status(app).await
    }

    /// Ends the current call before the app quits, with its microphone and screen sharing. The
    /// service stays running for messages.
    pub async fn leave_call(&self) {
        if !self.activity.lock().local_voice_flags().0 {
            return;
        }
        let client = self.client.lock().await.clone();
        if let Some(client) = client {
            let leave = client.request(DaemonRequest::LeaveVoiceChannel);
            if tokio::time::timeout(Duration::from_secs(2), leave)
                .await
                .is_err()
            {
                tracing::warn!("the call didn't end in time; the service ends it on its own");
            }
        }
    }

    /// Closes the local IPC client and releases any active sleep guard.
    pub fn close(&self) {
        if let Some(tx) = self.in_process_shutdown.lock().take() {
            let _ = tx.send(true);
        }
        if let Ok(mut guard) = self.client.try_lock() {
            if let Some(client) = guard.take() {
                client.close();
            }
        }
        self.activity.lock().sleep_guard = None;
    }

    async fn ensure_client(&self, app: &AppHandle) -> Result<IpcClient, String> {
        let mut guard = self.client.lock().await;
        if let Some(existing) = guard.as_ref() {
            if existing.is_connected() {
                return Ok(existing.clone());
            }
            // Close the stale client so its background reconnect loop and event forwarder exit
            // instead of producing duplicate events after we replace it.
            existing.close();
            *guard = None;
        }

        // 1. Try connecting to an already-running daemon first.
        if let Ok(client) = self.connect_authenticated().await {
            self.spawn_event_forwarder(app.clone(), &client);
            *guard = Some(client.clone());
            return Ok(client);
        }

        #[cfg(target_os = "macos")]
        self.recover_saved_keys().await?;

        // 2. Spawn our own binary with `--daemon` detached and retry connecting with bounded backoff.
        match self.spawn_detached_daemon() {
            Err(err) => {
                tracing::warn!(error = %err, "failed to spawn --daemon child; trying in-process fallback");
            }
            Ok(mut child) => {
                if let Some(client) = self.retry_connect(&mut child).await {
                    self.spawn_event_forwarder(app.clone(), &client);
                    *guard = Some(client.clone());
                    return Ok(client);
                }
                // Only kill the child if it is still running after failing to answer IPC in time
                // (e.g. hung child), so it cannot hold the IPC socket open and block fallback.
                if let Ok(None) = child.try_wait() {
                    tracing::warn!("detached --daemon did not become ready in time; terminating child before in-process fallback");
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        // 3. Fallback: start the daemon in-process (useful in tests or restricted environments).
        let ready = match self.start_in_process_fallback().await {
            Ok(ready) => ready,
            Err(fallback_err) => {
                // Another daemon instance may have finished binding right before our fallback.
                if let Ok(client) = self.connect_authenticated().await {
                    self.spawn_event_forwarder(app.clone(), &client);
                    *guard = Some(client.clone());
                    return Ok(client);
                }
                return Err(fallback_err);
            }
        };
        let token_path = ipc_auth_token_path(&self.data_dir);
        let client = match ready.ipc_auth_token {
            Some(token) => {
                IpcClient::with_auth_token_and_path(self.endpoint.clone(), token, token_path).await
            }
            None => self.connect_authenticated().await,
        }
        .map_err(|err| {
            tracing::error!(error = %err, "failed to connect to in-process daemon");
            "TruongChat couldn't start its background service. Please restart the app.".to_owned()
        })?;
        self.spawn_event_forwarder(app.clone(), &client);
        *guard = Some(client.clone());
        Ok(client)
    }

    /// Copies the keys of chats saved by 1.0.28 and older out of the Mac's keychain before the
    /// service starts. macOS asks the user for permission, for as long as they need.
    #[cfg(target_os = "macos")]
    async fn recover_saved_keys(&self) -> Result<(), String> {
        use truongchat_daemon::{
            keychain_recovery_needed, recover_from_keychain, uses_local_secret_file,
            KeyringSecretStore, StateCrdtError,
        };
        if let Some(reason) = *self.keys_unavailable.lock() {
            return Err(reason.to_owned());
        }
        let data_dir = self.data_dir.clone();
        let result = tokio::task::spawn_blocking(move || {
            if uses_local_secret_file() && keychain_recovery_needed(&data_dir)? {
                recover_from_keychain(&data_dir, &KeyringSecretStore::new())?;
                tracing::info!("copied the saved chats' keys from the keychain");
            }
            Ok::<(), StateCrdtError>(())
        })
        .await
        .map_err(|err| err.to_string())?;
        let Err(err) = result else {
            return Ok(());
        };
        tracing::error!(error = %err, "couldn't get the saved chats' keys from the keychain");
        let reason = match err {
            StateCrdtError::SecretStore(_) => {
                "TruongChat needs your permission to open the chats saved on this Mac. Quit TruongChat, open it again, then enter your Mac password and choose Allow."
            }
            StateCrdtError::NotFound(_) => {
                "TruongChat can't find the key for the chats saved on this Mac, so it left them as they are."
            }
            _ => return Err("TruongChat couldn't read the chats saved on this Mac. Please restart the app.".into()),
        };
        *self.keys_unavailable.lock() = Some(reason);
        Err(reason.to_owned())
    }

    async fn connect_authenticated(&self) -> Result<IpcClient, truongchat_ipc::IpcError> {
        let token_path = ipc_auth_token_path(&self.data_dir);
        let token = read_auth_token(&token_path)?.ok_or(truongchat_ipc::IpcError::Unauthorized)?;
        match IpcClient::with_auth_token_and_path(self.endpoint.clone(), token, token_path.clone())
            .await
        {
            Ok(client) => Ok(client),
            Err(truongchat_ipc::IpcError::Unauthorized) => {
                // Retry once after a brief pause in case the daemon just rotated ipc.token.
                tokio::time::sleep(Duration::from_millis(50)).await;
                let fresh =
                    read_auth_token(&token_path)?.ok_or(truongchat_ipc::IpcError::Unauthorized)?;
                IpcClient::with_auth_token_and_path(self.endpoint.clone(), fresh, token_path).await
            }
            Err(err) => Err(err),
        }
    }

    fn spawn_detached_daemon(&self) -> std::io::Result<std::process::Child> {
        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg("--daemon")
            .arg("--data-dir")
            .arg(&self.data_dir)
            .arg("--ipc-socket")
            .arg(&self.endpoint.path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
        }

        cmd.spawn()
    }

    async fn retry_connect(&self, child: &mut std::process::Child) -> Option<IpcClient> {
        let mut delay_ms = INITIAL_RETRY_MS;
        for _ in 0..CONNECT_ATTEMPTS {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            if let Ok(client) = self.connect_authenticated().await {
                return Some(client);
            }
            if let Ok(Some(status)) = child.try_wait() {
                tracing::warn!(%status, "detached --daemon exited early; falling back in-process");
                return None;
            }
            delay_ms = (delay_ms + 25).min(MAX_RETRY_MS);
        }
        None
    }

    async fn start_in_process_fallback(
        &self,
    ) -> Result<truongchat_daemon::DaemonReadyInfo, String> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let config = DaemonConfig {
            data_dir: self.data_dir.clone(),
            ipc_endpoint: self.endpoint.clone(),
        };
        *self.in_process_shutdown.lock() = Some(shutdown_tx.clone());
        tauri::async_runtime::spawn(async move {
            if let Err(err) =
                run_daemon_with_ready(config, shutdown_tx, shutdown_rx, Some(ready_tx)).await
            {
                tracing::error!(error = %err, "in-process daemon exited with error");
            }
        });
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .map_err(|_| {
                "TruongChat is taking longer than expected to start. Please try again.".to_string()
            })?
            .map_err(|_| {
                "TruongChat couldn't start its background service. Please restart the app."
                    .to_string()
            })
    }

    fn spawn_event_forwarder(self: &DaemonBridge, app: AppHandle, client: &IpcClient) {
        let mut rx = client.subscribe_events();
        let activity_ref = app.clone();
        tauri::async_runtime::spawn(async move {
            while let Some(evt) = rx.recv().await {
                if let Some(bridge) = tauri::Manager::try_state::<Arc<DaemonBridge>>(&activity_ref)
                {
                    bridge.observe_event(&evt);
                }
                let _ = app.emit(DAEMON_EVENT_NAME, &evt);
            }
        });
    }

    fn observe_response(&self, response: &DaemonResponse) {
        let mut activity = self.activity.lock();
        match response {
            DaemonResponse::Status(status) => {
                if status.peer_id.as_str().is_empty() {
                    activity.voice = None;
                    activity.active_transfers.clear();
                    activity.local_peer_id = None;
                    activity.refresh_sleep_guard();
                } else {
                    activity.local_peer_id = Some(status.peer_id.clone());
                }
            }
            DaemonResponse::Identity(id) => {
                activity.local_peer_id = Some(id.peer_id.clone());
            }
            DaemonResponse::VoiceJoined(snap) => {
                activity.voice = Some(snap.clone());
                activity.refresh_sleep_guard();
            }
            // A call the daemon was already in when this app started.
            DaemonResponse::VoicePresence(rooms) => {
                let own = activity.local_peer_id.as_ref().and_then(|me| {
                    rooms
                        .iter()
                        .find(|room| room.participants.iter().any(|p| &p.peer_id == me))
                });
                if let Some(room) = own {
                    activity.voice = Some(room.clone());
                    activity.refresh_sleep_guard();
                }
            }
            _ => {}
        }
    }

    fn observe_event(&self, event: &DaemonEvent) {
        let mut activity = self.activity.lock();
        match event {
            DaemonEvent::StatusChanged(status) => {
                if status.peer_id.as_str().is_empty() {
                    activity.voice = None;
                    activity.active_transfers.clear();
                    activity.local_peer_id = None;
                    activity.refresh_sleep_guard();
                } else {
                    activity.local_peer_id = Some(status.peer_id.clone());
                }
            }
            DaemonEvent::AppLocked => {
                activity.voice = None;
                activity.active_transfers.clear();
                activity.local_peer_id = None;
                activity.refresh_sleep_guard();
            }
            DaemonEvent::VoicePresenceChanged(snap) => {
                let includes_local = match activity.local_peer_id.as_ref() {
                    Some(me) => snap.participants.iter().any(|p| &p.peer_id == me),
                    None => !snap.participants.is_empty(),
                };
                if !includes_local {
                    if activity
                        .voice
                        .as_ref()
                        .is_some_and(|v| v.channel_id == snap.channel_id)
                    {
                        activity.voice = None;
                    }
                } else {
                    activity.voice = Some(snap.clone());
                }
                activity.refresh_sleep_guard();
            }
            DaemonEvent::BlobProgress(progress) => {
                match progress.state {
                    BlobTransferState::Queued | BlobTransferState::Transferring => {
                        activity.active_transfers.insert(progress.blob_hash.clone());
                    }
                    BlobTransferState::Completed
                    | BlobTransferState::Failed
                    | BlobTransferState::Unavailable => {
                        activity.active_transfers.remove(&progress.blob_hash);
                    }
                }
                activity.refresh_sleep_guard();
            }
            _ => {}
        }
    }
}
