//! Real P2P + CRDT + SQLite WAL/FTS5 [`DaemonBackend`] powered by [`TruongP2pService`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::{RwLock as AsyncRwLock, broadcast, mpsc as tokio_mpsc, watch};
use tokio::task::JoinHandle;
use truongchat_media_transport::{
    IrohMediaConfig, IrohMediaTransport, MediaControlMessage, MediaTransport, ReceivedMediaEvent,
};
use truongchat_net_p2p::{
    BlobStoreConfig, NetP2pError, P2pConfig, TruongP2pService, VOICE_ROSTER_REFRESH,
};
use truongchat_protocol::{
    AppLockStatus, AudioDeviceInfo, BlobHash, BlobTransferDirection, BlobTransferProgress,
    BlobTransferState, ChannelId, ChannelKind, ConnectionHealth, DaemonEvent, DaemonRequest,
    DaemonResponse, DaemonStatus, DeviceId, DevicePairingChallenge, DeviceRecord, GroupId,
    LocalIdentitySummary, MAX_ATTACHMENTS_PER_MESSAGE, MAX_CHANNEL_NAME_LEN,
    MAX_CHANNELS_PER_GROUP, MAX_EMOTE_NAME_LEN, MAX_EMOTES_PER_GROUP, MAX_GROUP_MEMBERS,
    MAX_GROUP_NAME_LEN, MAX_LINK_PREVIEW_THUMB_BYTES, MAX_MESSAGE_BYTES,
    MAX_SOUNDBOARD_CLIPS_PER_GROUP, PROTOCOL_VERSION, PeerId, ScreenShareConfig, SignatureHex,
    SoundboardClip, StorageQuotaConfig, StreamQualityRung, UserProfile, UserStatus, VideoCodec,
    VoiceConfig, VoiceDatagramPacket, VoicePresenceSnapshot, VoiceRosterEntry,
};
use truongchat_state_crdt::{
    AppVault, KeyringWithFallbackStore, LocalIdentity, MemorySecretStore, SecretStore,
    StateCrdtError, StateStore, StorageKey, VaultKdfParams, now_ms, sweep_orphan_temp_files,
    verify_device_record, verify_peer_signature, zeroize_bytes,
};

use crate::backend::{BackendFuture, DaemonBackend};
use crate::link_preview::{LinkPreviewError, generate_link_preview};
use crate::loopback_ws::LoopbackWsHandle;
use crate::video_session::VideoSessionManager;
use crate::voice_controller::{VoiceController, load_or_synthesize_soundboard_clip};
use crate::{DaemonError, validate_download_destination};

const PROFILE_FILE: &str = "profile.json";
const VOICE_CONFIG_FILE: &str = "voice_config.json";
const SOUNDBOARD_FILE: &str = "soundboard.json";
const STORAGE_QUOTAS_FILE: &str = "storage_quotas.json";
const DEVICES_FILE: &str = "devices.json";
const PROFILE_AAD: &[u8] = b"truongchat-profile-v1\0";
const VOICE_CONFIG_AAD: &[u8] = b"truongchat-voice-config-v1\0";
const SOUNDBOARD_AAD: &[u8] = b"truongchat-soundboard-v1\0";
const STORAGE_QUOTAS_AAD: &[u8] = b"truongchat-storage-quotas-v1\0";
const DEVICES_AAD: &[u8] = b"truongchat-devices-v1\0";
const FALLBACK_KEY_FILE: &str = "identity_seed.bin";
const DEFAULT_SECRET_ACCOUNT: &str = "default";
const MAX_MESSAGES_PAGE: u32 = 200;
const PAIRING_TTL_MS: u64 = 5 * 60 * 1000;
const PAIRING_CHALLENGE_PREFIX: &[u8] = b"truongchat-device-pairing-v1\0";
const LOCKED_ERROR_CODE: &str = "app_locked";
const LOCKED_ERROR_MESSAGE: &str = "TruongChat is locked. Enter your passcode to continue.";

/// Options controlling storage, secret persistence, and networking for [`P2pDaemonBackend`].
#[derive(Clone)]
pub struct P2pBackendOptions {
    /// Persistent data directory for SQLite WAL/FTS5, Loro snapshots, `FsStore` blobs, and profile.
    ///
    /// When `None`, runs with an in-memory [`StateStore`] and `iroh-blobs` `MemStore`.
    pub data_dir: Option<PathBuf>,
    /// Secret store used to load and persist the node's Ed25519 root identity.
    pub secret_store: Arc<dyn SecretStore>,
    /// Account identifier within [`Self::secret_store`].
    pub secret_account: String,
    /// Whether to enable `iroh` n0 relays and DNS discovery (`false` for offline/loopback tests).
    pub use_relays: bool,
    /// Whether to attempt opening live OS `cpal` audio devices when joining voice (`true` in
    /// production desktop builds; `false` in headless tests/CI). Always falls back cleanly to
    /// headless mode when no audio hardware or mic permission is available.
    pub live_audio: bool,
    /// Optional Argon2id parameter override for [`AppVault`] (`None` uses full production defaults:
    /// `m=65536 KiB, t=3, p=1`). Use [`VaultKdfParams::for_tests()`] strictly in tests.
    pub vault_kdf: Option<VaultKdfParams>,
}

impl std::fmt::Debug for P2pBackendOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("P2pBackendOptions")
            .field("data_dir", &self.data_dir)
            .field("secret_account", &self.secret_account)
            .field("use_relays", &self.use_relays)
            .field("live_audio", &self.live_audio)
            .field("has_custom_kdf", &self.vault_kdf.is_some())
            .finish_non_exhaustive()
    }
}

impl P2pBackendOptions {
    /// Production persistent configuration rooted at `data_dir` with OS keychain identity storage,
    /// SQLite WAL/FTS5, on-disk `iroh-blobs` `FsStore`, and n0 relays enabled.
    pub fn persistent(data_dir: PathBuf) -> Self {
        let secret_store = Arc::new(KeyringWithFallbackStore::new(&data_dir));
        Self {
            data_dir: Some(data_dir),
            secret_store,
            secret_account: DEFAULT_SECRET_ACCOUNT.to_owned(),
            use_relays: true,
            live_audio: true,
            vault_kdf: None,
        }
    }

    /// Ephemeral test configuration using [`MemorySecretStore`], in-memory SQLite WAL/FTS5,
    /// in-memory `iroh-blobs` `MemStore`, and offline loopback networking (`use_relays = false`).
    ///
    /// Guarantees `cargo test` never prompts the macOS Keychain or contacts external relays.
    pub fn ephemeral() -> Self {
        Self {
            data_dir: None,
            secret_store: Arc::new(MemorySecretStore::new()),
            secret_account: "test-ephemeral".to_owned(),
            use_relays: false,
            live_audio: false,
            vault_kdf: Some(VaultKdfParams::for_tests()),
        }
    }

    /// Disk-backed test configuration using [`MemorySecretStore`] (never touches OS keychain)
    /// and offline loopback networking (`use_relays = false`) while exercising persistent SQLite
    /// and `FsStore` blobs under `data_dir`.
    pub fn disk_without_keyring(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            secret_store: Arc::new(MemorySecretStore::new()),
            secret_account: "test-disk".to_owned(),
            use_relays: false,
            live_audio: false,
            vault_kdf: Some(VaultKdfParams::for_tests()),
        }
    }

    /// Overrides whether joining voice attempts live OS `cpal` capture/playback.
    pub fn with_live_audio(mut self, live_audio: bool) -> Self {
        self.live_audio = live_audio;
        self
    }

    /// Overrides the [`AppVault`] Argon2id KDF parameters (e.g. [`VaultKdfParams::for_tests()`]).
    pub fn with_vault_kdf(mut self, kdf: VaultKdfParams) -> Self {
        self.vault_kdf = Some(kdf);
        self
    }

    /// Uses a caller-provided [`SecretStore`] (useful for restart tests without OS Keychain).
    pub fn with_secret_store(mut self, secret_store: Arc<dyn SecretStore>) -> Self {
        self.secret_store = secret_store;
        self
    }
}

struct ActiveVoiceState {
    group_id: GroupId,
    channel_id: ChannelId,
    muted: bool,
    deafened: bool,
    screen_sharing: bool,
    screen_fps: Option<u8>,
    screen_resolution: Option<String>,
    joined_at_ms: u64,
}

impl ActiveVoiceState {
    fn roster_entry(&self, my_peer: PeerId) -> VoiceRosterEntry {
        VoiceRosterEntry {
            peer_id: my_peer,
            channel_id: self.channel_id.clone(),
            muted: self.muted,
            deafened: self.deafened,
            speaking: false,
            screen_sharing: self.screen_sharing,
            screen_fps: self.screen_fps,
            screen_resolution: self.screen_resolution.clone(),
            joined_at_ms: self.joined_at_ms,
        }
    }
}

struct PendingPairingChallenge {
    code: String,
    expires_at_ms: u64,
    signature: SignatureHex,
}

#[derive(Default)]
struct RuntimeState {
    voice: Option<ActiveVoiceState>,
    soundboard_clips: BTreeMap<GroupId, Vec<SoundboardClip>>,
    soundboard_paths: BTreeMap<String, PathBuf>,
    storage_quotas: BTreeMap<GroupId, StorageQuotaConfig>,
    group_blob_hashes: BTreeMap<GroupId, BTreeSet<BlobHash>>,
    loopback_ws_url: Option<String>,
    loopback_ws_token: Option<String>,
    loopback_ws_handle: Option<LoopbackWsHandle>,
    devices: Vec<DeviceRecord>,
    pending_pairings: BTreeMap<String, PendingPairingChallenge>,
}

struct UnlockedSession {
    service: Arc<TruongP2pService>,
    identity: LocalIdentity,
    voice: Arc<VoiceController>,
    storage_key: StorageKey,
    event_forwarder: Option<JoinHandle<()>>,
    media_pump: Option<JoinHandle<()>>,
}

/// Production [`DaemonBackend`] backed by [`TruongP2pService`] (`iroh` QUIC + `iroh-gossip` +
/// `iroh-blobs`), encrypted-at-rest [`StateStore`] (Loro CRDT shards + SQLite + `:memory:` FTS5),
/// Argon2id [`AppVault`] hard passcode lock, real Phase 2 [`VoiceController`], and Phase 3
/// [`VideoSessionManager`].
pub struct P2pDaemonBackend {
    vault: Mutex<Option<AppVault>>,
    session: AsyncRwLock<Option<UnlockedSession>>,
    last_status: Mutex<DaemonStatus>,
    started_at: Instant,
    video: Arc<VideoSessionManager>,
    data_dir: Option<PathBuf>,
    use_relays: bool,
    live_audio: bool,
    secret_store: Arc<dyn SecretStore>,
    secret_account: String,
    runtime: Arc<Mutex<RuntimeState>>,
    active_transfers: AtomicUsize,
    last_activity_ms: AtomicU64,
    events: broadcast::Sender<DaemonEvent>,
    shutdown_tx: watch::Sender<bool>,
}

impl P2pDaemonBackend {
    /// Starts a production persistent [`P2pDaemonBackend`] rooted at `data_dir`.
    pub async fn start_persistent(
        data_dir: PathBuf,
        events: broadcast::Sender<DaemonEvent>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Result<Self, DaemonError> {
        Self::start(P2pBackendOptions::persistent(data_dir), events, shutdown_tx).await
    }

    /// Starts an ephemeral [`P2pDaemonBackend`] using in-memory secrets, SQLite, and blobs.
    pub async fn start_ephemeral(
        events: broadcast::Sender<DaemonEvent>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Result<Self, DaemonError> {
        Self::start(P2pBackendOptions::ephemeral(), events, shutdown_tx).await
    }

    /// Starts a [`P2pDaemonBackend`] with explicit [`P2pBackendOptions`].
    ///
    /// - When passcode lock is OFF (default), transparently loads/creates the at-rest
    ///   [`StorageKey`], opens encrypted [`StateStore`], and boots [`TruongP2pService`].
    /// - When passcode lock is ON, starts **fail-closed locked**: neither [`StateStore`],
    ///   [`TruongP2pService`], nor encrypted profile/soundboard files are touched until
    ///   [`DaemonRequest::UnlockApp`] succeeds.
    pub async fn start(
        options: P2pBackendOptions,
        events: broadcast::Sender<DaemonEvent>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Result<Self, DaemonError> {
        if let Some(ref dir) = options.data_dir {
            std::fs::create_dir_all(dir)?;
            let swept_root = sweep_orphan_temp_files(dir);
            let swept_shards = sweep_orphan_temp_files(&dir.join("shards"));
            if swept_root + swept_shards > 0 {
                tracing::info!(
                    swept_root,
                    swept_shards,
                    "cleaned up orphaned atomic-write temp files on startup"
                );
            }
        }

        let kdf_params = options.vault_kdf.unwrap_or_default();
        let mut vault = match options.data_dir.as_deref() {
            Some(dir) => Some(AppVault::open_with_kdf(
                dir,
                options.secret_account.clone(),
                kdf_params,
            )?),
            None => None,
        };

        let start_locked = vault.as_ref().is_some_and(AppVault::is_passcode_enabled);
        let started_at = Instant::now();
        let video = Arc::new(VideoSessionManager::new());

        let backend = Self {
            vault: Mutex::new(vault.take()),
            session: AsyncRwLock::new(None),
            last_status: Mutex::new(sanitized_locked_status(started_at)),
            started_at,
            video,
            data_dir: options.data_dir,
            use_relays: options.use_relays,
            live_audio: options.live_audio,
            secret_store: options.secret_store,
            secret_account: options.secret_account,
            runtime: Arc::new(Mutex::new(RuntimeState::default())),
            active_transfers: AtomicUsize::new(0),
            last_activity_ms: AtomicU64::new(now_ms()),
            events,
            shutdown_tx,
        };

        if !start_locked {
            let storage_key = match backend.vault.lock().as_mut() {
                Some(v) => v.load_or_init_transparent(backend.secret_store.as_ref())?,
                None => StorageKey::generate(),
            };
            let unlocked = backend.open_unlocked_session(storage_key).await?;
            *backend.last_status.lock() = unlocked.service.status();
            *backend.session.write().await = Some(unlocked);
        } else {
            tracing::info!("passcode lock enabled; starting TruongChat daemon locked");
        }

        Ok(backend)
    }

    async fn open_unlocked_session(
        &self,
        storage_key: StorageKey,
    ) -> Result<UnlockedSession, DaemonError> {
        let identity =
            match LocalIdentity::load_or_create(self.secret_store.as_ref(), &self.secret_account) {
                Ok(id) => id,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "secret store unavailable; falling back to local identity file"
                    );
                    load_or_create_fallback_identity(self.data_dir.as_deref())?
                }
            };

        let ts = now_ms();
        let local_device = identity
            .sign_device_record(
                identity.device_id().clone(),
                std::env::consts::OS.to_owned(),
                std::env::consts::OS.to_owned(),
                identity.peer_id(),
                identity.x25519_pubkey(),
                ts,
                ts,
                false,
            )
            .ok();

        let mut devices = load_encrypted_json::<Vec<DeviceRecord>>(
            self.data_dir.as_deref(),
            DEVICES_FILE,
            DEVICES_AAD,
            &storage_key,
        )
        .unwrap_or_default();
        if let Some(local_dev) = local_device
            && !devices.iter().any(|d| d.device_id == local_dev.device_id)
        {
            devices.insert(0, local_dev);
        }

        let profile = load_profile_encrypted(self.data_dir.as_deref(), &storage_key)
            .unwrap_or_else(default_profile);
        let initial_voice_cfg = load_encrypted_json::<VoiceConfig>(
            self.data_dir.as_deref(),
            VOICE_CONFIG_FILE,
            VOICE_CONFIG_AAD,
            &storage_key,
        )
        .unwrap_or_default();
        let local_ssrc = derive_local_ssrc(&identity.peer_id());
        let voice = Arc::new(VoiceController::spawn(initial_voice_cfg, local_ssrc, 1));
        let (out_voice_tx, out_voice_rx) = tokio_mpsc::unbounded_channel::<VoiceDatagramPacket>();
        voice.set_outbound_datagram_sink(Some(out_voice_tx));
        let (dev_chg_tx, dev_chg_rx) = tokio_mpsc::unbounded_channel::<Vec<AudioDeviceInfo>>();
        voice.set_device_change_sink(Some(dev_chg_tx));
        let soundboard_clips = load_encrypted_json::<BTreeMap<GroupId, Vec<SoundboardClip>>>(
            self.data_dir.as_deref(),
            SOUNDBOARD_FILE,
            SOUNDBOARD_AAD,
            &storage_key,
        )
        .unwrap_or_default();
        let storage_quotas = load_encrypted_json::<BTreeMap<GroupId, StorageQuotaConfig>>(
            self.data_dir.as_deref(),
            STORAGE_QUOTAS_FILE,
            STORAGE_QUOTAS_AAD,
            &storage_key,
        )
        .unwrap_or_default();

        let (service, media_transport_opt) = {
            let mut attempt = 0u32;
            loop {
                let (state_store, blob_store) = match &self.data_dir {
                    Some(dir) => (
                        StateStore::open_encrypted(dir, identity.peer_id(), storage_key.clone())?,
                        BlobStoreConfig::Disk(dir.join("blobs")),
                    ),
                    None => (
                        StateStore::open_in_memory_encrypted(
                            identity.peer_id(),
                            storage_key.clone(),
                        )?,
                        BlobStoreConfig::Memory,
                    ),
                };

                let p2p_config = P2pConfig {
                    use_relays: self.use_relays,
                    blob_store,
                    app_version: env!("CARGO_PKG_VERSION").to_owned(),
                };

                match TruongP2pService::start_with_shared_media(
                    identity.clone(),
                    profile.clone(),
                    Arc::new(state_store),
                    p2p_config,
                    IrohMediaConfig::default(),
                    self.video.access_control(),
                    self.video.media_cipher(),
                )
                .await
                {
                    Ok((svc, media_transport)) => {
                        let media_arc = Arc::new(media_transport);
                        self.video.attach_media_transport(Arc::clone(&media_arc));
                        break (Arc::new(svc), Some(media_arc));
                    }
                    Err(err) if attempt < 15 && is_transient_store_lock_error(&err) => {
                        attempt += 1;
                        tracing::debug!(
                            attempt,
                            error = %err,
                            "blob store lock still releasing after restart; retrying"
                        );
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        };

        {
            let mut rt = self.runtime.lock();
            rt.voice = None;
            rt.soundboard_clips = soundboard_clips;
            rt.soundboard_paths.clear();
            rt.storage_quotas = storage_quotas;
            rt.group_blob_hashes.clear();
            rt.devices = devices;
            rt.pending_pairings.clear();
        }

        let mut svc_rx = service.subscribe_events();
        let ipc_tx = self.events.clone();
        let fwd_service = Arc::clone(&service);
        let fwd_video = Arc::clone(&self.video);
        let fwd_voice = Arc::clone(&voice);
        let fwd_runtime = Arc::clone(&self.runtime);
        let my_peer_id = identity.peer_id();
        let forwarder = tokio::spawn(async move {
            let mut roster_refresh = tokio::time::interval(VOICE_ROSTER_REFRESH);
            roster_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let received = tokio::select! {
                    received = svc_rx.recv() => received,
                    _ = roster_refresh.tick() => {
                        // Other peers forget a voice entry that isn't repeated, and with it stop
                        // sending and playing this peer's audio.
                        let local = {
                            let rt = fwd_runtime.lock();
                            rt.voice.as_ref().map(|v| {
                                (v.group_id.clone(), v.roster_entry(my_peer_id.clone()))
                            })
                        };
                        if let Some((group_id, entry)) = local {
                            let _ = fwd_service.send_voice_roster(&group_id, vec![entry]).await;
                        }
                        continue;
                    }
                };
                match received {
                    Ok(mut evt) => {
                        if let DaemonEvent::VoicePresenceChanged(snap) = &mut evt {
                            let rt = fwd_runtime.lock();
                            *snap = voice_channel_snapshot(
                                &rt,
                                &fwd_service,
                                &snap.group_id,
                                &snap.channel_id,
                            );
                        }
                        match &evt {
                            DaemonEvent::EpochRotated { group_id, epoch_id }
                                if fwd_video.security_group().as_ref() == Some(group_id) =>
                            {
                                sync_media_security_for_group(&fwd_service, &fwd_video, group_id);
                                fwd_voice.set_epoch_id(epoch_id.value() as u32);
                            }
                            DaemonEvent::MemberUpdated { group_id, member }
                                if fwd_video.security_group().as_ref() == Some(group_id) =>
                            {
                                if member.revoked {
                                    fwd_video
                                        .revoke_media_peer_with_events(&member.peer_id, &ipc_tx)
                                        .await;
                                    fwd_voice.remove_peer(member.peer_id.clone());
                                } else {
                                    sync_media_security_for_group(
                                        &fwd_service,
                                        &fwd_video,
                                        group_id,
                                    );
                                }
                            }
                            DaemonEvent::VoicePresenceChanged(snap) => {
                                let in_same_room = {
                                    let rt = fwd_runtime.lock();
                                    rt.voice.as_ref().is_some_and(|v| {
                                        v.group_id == snap.group_id
                                            && v.channel_id == snap.channel_id
                                    })
                                };
                                if in_same_room {
                                    let transport = fwd_video.media_transport();
                                    for entry in &snap.participants {
                                        if entry.peer_id != my_peer_id {
                                            fwd_voice.add_peer(
                                                entry.peer_id.clone(),
                                                derive_local_ssrc(&entry.peer_id),
                                            );
                                            if let Some(ref t) = transport
                                                && let Some(addr) = fwd_service
                                                    .known_peer_addr(&snap.group_id, &entry.peer_id)
                                            {
                                                let _ = t.connect_peer(addr).await;
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                        let _ = ipc_tx.send(evt);
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "P2P->IPC event forwarder lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let media_pump = media_transport_opt.map(|transport| {
            let pump_service = Arc::clone(&service);
            let pump_voice = Arc::clone(&voice);
            let pump_video = Arc::clone(&self.video);
            let pump_runtime = Arc::clone(&self.runtime);
            let pump_events = self.events.clone();
            let pump_my_peer = identity.peer_id();
            let media_rx = transport.take_event_rx();
            tokio::spawn(run_media_pump(
                transport,
                media_rx,
                out_voice_rx,
                Some(dev_chg_rx),
                pump_service,
                pump_voice,
                pump_video,
                pump_runtime,
                pump_events,
                pump_my_peer,
            ))
        });

        self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
        Ok(UnlockedSession {
            service,
            identity,
            voice,
            storage_key,
            event_forwarder: Some(forwarder),
            media_pump,
        })
    }

    async fn lock_internal(&self) -> bool {
        let taken = self.session.write().await.take();
        let Some(mut unlocked) = taken else {
            return false;
        };

        // Immediately tear down voice, screen share, remote watch, and media allowlist/cipher.
        let remote_watch = self.video.watching_target();
        self.video.clear_viewer_watch();
        self.video.stop_share();
        self.video.clear_media_security();
        if let Some(transport) = self.video.detach_media_transport() {
            if let Some((_gid, _cid, streamer)) = remote_watch {
                let _ = transport
                    .send_control_message(
                        &streamer,
                        &MediaControlMessage::UnsubscribeTrack {
                            rung: StreamQualityRung::Primary4k60,
                        },
                    )
                    .await;
            }
            let _ = transport.shutdown().await;
        }
        unlocked.voice.set_outbound_datagram_sink(None);
        unlocked.voice.set_device_change_sink(None);
        unlocked.voice.stop_voice_session();
        unlocked.voice.shutdown();

        // Scrub sensitive in-memory runtime caches while preserving loopback WS handle.
        {
            let mut rt = self.runtime.lock();
            rt.voice = None;
            rt.soundboard_clips.clear();
            rt.soundboard_paths.clear();
            rt.storage_quotas.clear();
            rt.group_blob_hashes.clear();
            rt.devices.clear();
            rt.pending_pairings.clear();
        }
        self.active_transfers.store(0, Ordering::SeqCst);

        if let Some(handle) = unlocked.media_pump.take() {
            handle.abort();
            let _ = handle.await;
        }
        if let Some(handle) = unlocked.event_forwarder.take() {
            handle.abort();
            let _ = handle.await;
        }
        let _ = unlocked.service.shutdown().await;
        if let Err(err) = unlocked
            .service
            .state()
            .maintenance_checkpoint_with_truncate(true)
        {
            tracing::warn!(error = %err, "lock-time WAL truncate checkpoint failed");
        }
        // Dropping `unlocked` drops `StateStore` (`:memory:` FTS5 + Loro shards) and zeroizes `StorageKey`.
        drop(unlocked);

        *self.last_status.lock() = sanitized_locked_status(self.started_at);
        self.emit(DaemonEvent::AppLocked);
        true
    }

    async fn is_locked(&self) -> bool {
        self.session.read().await.is_none()
    }

    fn current_lock_status(&self, locked: bool) -> AppLockStatus {
        match self.vault.lock().as_ref() {
            Some(v) => v.status(locked),
            None => AppLockStatus {
                enabled: false,
                locked: false,
                auto_lock_minutes: 0,
                failed_attempts: 0,
                retry_after_ms: 0,
                storage_encrypted_at_rest: true,
            },
        }
    }

    /// Evaluates idle auto-lock immediately (also invoked every 10s by `supervise_auto_lock`).
    pub async fn check_idle_lock(&self) -> bool {
        let (enabled, auto_lock_minutes) = match self.vault.lock().as_ref() {
            Some(v) => (v.is_passcode_enabled(), v.auto_lock_minutes()),
            None => return false,
        };
        if !enabled || auto_lock_minutes == 0 {
            return false;
        }
        if self.is_locked().await {
            return false;
        }
        let last = self.last_activity_ms.load(Ordering::Relaxed);
        let timeout_ms = u64::from(auto_lock_minutes).saturating_mul(60_000);
        if now_ms().saturating_sub(last) >= timeout_ms {
            return self.lock_internal().await;
        }
        false
    }

    /// Exposes the underlying [`TruongP2pService`] while unlocked (`None` when locked).
    pub fn service(&self) -> Option<Arc<TruongP2pService>> {
        self.session
            .try_read()
            .ok()
            .and_then(|g| g.as_ref().map(|s| Arc::clone(&s.service)))
    }

    /// Exposes the [`VideoSessionManager`] (including media allowlist and epoch AEAD cipher).
    pub fn video_session(&self) -> &Arc<VideoSessionManager> {
        &self.video
    }

    fn map_vault_err(err: StateCrdtError) -> DaemonResponse {
        let msg = err.to_string();
        let lower = msg.to_ascii_lowercase();
        let (code, user_msg) = if lower.contains("too many failed attempts") {
            ("passcode_rate_limited", msg)
        } else {
            match err {
                StateCrdtError::Unauthorized(detail) => ("invalid_passcode", detail),
                StateCrdtError::InvalidArgument(detail) => ("invalid_passcode_input", detail),
                other => {
                    tracing::warn!(error = %other, "app vault operation failed");
                    (
                        "vault_error",
                        "Couldn't update your passcode right now. Please try again.".to_owned(),
                    )
                }
            }
        };
        Self::err(code, user_msg)
    }

    fn emit(&self, event: DaemonEvent) {
        let _ = self.events.send(event);
    }

    fn err(code: &str, message: impl Into<String>) -> DaemonResponse {
        DaemonResponse::Error {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    fn map_p2p_err(err: NetP2pError) -> DaemonResponse {
        let (code, user_message) = match &err {
            NetP2pError::NotFound(_) => (
                "not_found",
                "Couldn't find that item. It may have been deleted.".to_owned(),
            ),
            NetP2pError::InviteRejected(_) => (
                "invalid_ticket",
                "That invite code looks invalid. Ask your friend to copy a fresh invite."
                    .to_owned(),
            ),
            NetP2pError::RevokedPeer(_) => (
                "revoked_peer",
                "You can't access this group right now. Ask the group owner for help.".to_owned(),
            ),
            NetP2pError::VersionSkew { .. } => (
                "version_skew",
                "This was created with a different version of TruongChat. Please update the app."
                    .to_owned(),
            ),
            NetP2pError::FrameTooLarge { .. } => (
                "frame_too_large",
                "That item is too large to send.".to_owned(),
            ),
            NetP2pError::Blob(_) => (
                "blob_error",
                "Couldn't process that file. Make sure it exists and try again.".to_owned(),
            ),
            NetP2pError::Io(_) => (
                "io_error",
                "Couldn't read or save that file. Check your permissions and try again.".to_owned(),
            ),
            NetP2pError::State(StateCrdtError::MemberLimitExceeded { .. }) => (
                "group_full",
                format!("This group is full ({MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} members)."),
            ),
            NetP2pError::State(StateCrdtError::Unauthorized(_)) => (
                "forbidden",
                "You don't have permission to do that.".to_owned(),
            ),
            NetP2pError::State(StateCrdtError::ExpiredTicket) => (
                "ticket_expired",
                "This invite has expired. Ask your friend to copy a fresh invite.".to_owned(),
            ),
            NetP2pError::State(StateCrdtError::MediaGuard(detail)) => {
                let lower = detail.to_ascii_lowercase();
                let msg = if lower.contains("svg") {
                    "SVG images aren't supported for safety reasons. Try PNG, JPEG, or WebP instead."
                } else {
                    "That file type isn't supported for safety reasons."
                };
                ("media_rejected", msg.to_owned())
            }
            NetP2pError::State(StateCrdtError::InvalidArgument(_)) => (
                "invalid_argument",
                "Some of the provided details aren't valid. Please check and try again.".to_owned(),
            ),
            NetP2pError::State(StateCrdtError::NotFound(_)) => (
                "not_found",
                "Couldn't find that item. It may have been deleted.".to_owned(),
            ),
            NetP2pError::Protocol(_) => (
                "invalid_ticket",
                "That request couldn't be understood. Please try again.".to_owned(),
            ),
            NetP2pError::Transport(_) => (
                "unreachable",
                "Couldn't reach the group right now. Check your internet connection and try again."
                    .to_owned(),
            ),
            _ => (
                "p2p_error",
                "Something went wrong. Please try again.".to_owned(),
            ),
        };
        tracing::warn!(code, error = %err, "daemon backend request failed");
        Self::err(code, user_message)
    }

    fn map_join_ticket_err(err: NetP2pError) -> DaemonResponse {
        let lower = err.to_string().to_ascii_lowercase();
        let (code, user_message) = match &err {
            NetP2pError::State(StateCrdtError::ExpiredTicket) => (
                "ticket_expired",
                "This invite has expired. Ask your friend to copy a fresh invite.".to_owned(),
            ),
            NetP2pError::State(StateCrdtError::MemberLimitExceeded { .. }) => (
                "group_full",
                format!("This group is full ({MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} members)."),
            ),
            NetP2pError::VersionSkew { .. }
            | NetP2pError::Protocol(truongchat_protocol::ProtocolError::UnsupportedProtocolVersion { .. }) => (
                "version_skew",
                "This invite was created with a different version of TruongChat. Make sure everyone is on the latest version.".to_owned(),
            ),
            NetP2pError::RevokedPeer(_) => (
                "revoked_peer",
                "You can't join this group right now. Ask the group owner for help.".to_owned(),
            ),
            NetP2pError::Transport(_) => (
                "group_unreachable",
                "Couldn't reach anyone in this group right now — make sure at least one member has TruongChat open.".to_owned(),
            ),
            _ if lower.contains("expired") => (
                "ticket_expired",
                "This invite has expired. Ask your friend to copy a fresh invite.".to_owned(),
            ),
            _ if lower.contains("maximum") || lower.contains("limit") || lower.contains("full") => (
                "group_full",
                format!("This group is full ({MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} members)."),
            ),
            _ if lower.contains("connect")
                || lower.contains("unreachable")
                || lower.contains("timeout")
                || lower.contains("timed out")
                || lower.contains("relay")
                || lower.contains("closed") => (
                "group_unreachable",
                "Couldn't reach anyone in this group right now — make sure at least one member has TruongChat open.".to_owned(),
            ),
            _ if lower.contains("revoked") => (
                "revoked_peer",
                "You can't join this group right now. Ask the group owner for help.".to_owned(),
            ),
            _ => (
                "invalid_ticket",
                "That invite code looks invalid. Ask your friend to copy a fresh invite."
                    .to_owned(),
            ),
        };
        tracing::warn!(code, error = %err, "join group by invite ticket failed");
        Self::err(code, user_message)
    }

    fn identity_summary(&self, service: &TruongP2pService) -> LocalIdentitySummary {
        let mut summary = service.identity_summary();
        let devices = self.runtime.lock().devices.clone();
        if !devices.is_empty() {
            summary.devices = devices;
        }
        summary
    }

    fn find_group_for_blob(
        &self,
        service: &TruongP2pService,
        blob_hash: &BlobHash,
    ) -> Option<GroupId> {
        {
            let rt = self.runtime.lock();
            if let Some((gid, _)) = rt
                .group_blob_hashes
                .iter()
                .find(|(_, hashes)| hashes.contains(blob_hash))
            {
                return Some(gid.clone());
            }
        }
        if let Ok(groups) = service.list_groups() {
            for g in groups {
                if self
                    .collect_group_blob_hashes(service, &g.id)
                    .contains(blob_hash)
                {
                    return Some(g.id);
                }
            }
        }
        None
    }

    fn map_download_blob_err(err: NetP2pError) -> DaemonResponse {
        let lower = err.to_string().to_ascii_lowercase();
        if matches!(err, NetP2pError::NotFound(_) | NetP2pError::Transport(_))
            || lower.contains("no seeder")
            || lower.contains("no online seeder")
            || lower.contains("invalid seeder")
            || lower.contains("unreachable")
            || lower.contains("not found")
            || lower.contains("timed out")
            || lower.contains("timeout")
            || lower.contains("offline")
        {
            tracing::warn!(code = "no_seeder_online", error = %err, "blob download failed: no online seeder");
            return Self::err(
                "no_seeder_online",
                "No one with this file is online right now. Ask a group member to open TruongChat and try again.",
            );
        }
        Self::map_p2p_err(err)
    }

    fn collect_group_blob_hashes(
        &self,
        service: &TruongP2pService,
        group_id: &GroupId,
    ) -> BTreeSet<BlobHash> {
        let mut hashes = BTreeSet::new();
        if let Ok(channels) = service.list_channels(group_id) {
            for ch in channels {
                if let Ok((msgs, _)) = service.get_messages(group_id, &ch.id, None, 200) {
                    for msg in msgs {
                        for att in msg.attachments {
                            hashes.insert(att.blob_hash);
                            if let Some(thumb) = att.thumb_blob_hash {
                                hashes.insert(thumb);
                            }
                        }
                    }
                }
            }
        }
        if let Ok(emotes) = service.list_custom_emotes(group_id) {
            for emote in emotes {
                hashes.insert(emote.blob_hash);
            }
        }
        let rt = self.runtime.lock();
        if let Some(clips) = rt.soundboard_clips.get(group_id) {
            for clip in clips {
                hashes.insert(clip.blob_hash.clone());
            }
        }
        if let Some(tracked) = rt.group_blob_hashes.get(group_id) {
            for hash in tracked {
                hashes.insert(hash.clone());
            }
        }
        hashes
    }

    fn compute_storage_quota(
        &self,
        service: &TruongP2pService,
        group_id: &GroupId,
    ) -> StorageQuotaConfig {
        let mut quota = self
            .runtime
            .lock()
            .storage_quotas
            .get(group_id)
            .cloned()
            .unwrap_or_default();

        let hashes = self.collect_group_blob_hashes(service, group_id);
        let db = service.state().db();
        let mut used = 0u64;
        let mut pinned = 0u64;
        for hash in hashes {
            if let Ok(Some(entry)) = db.get_blob_cache_entry(&hash) {
                used = used.saturating_add(entry.size_bytes);
                if entry.pinned {
                    pinned = pinned.saturating_add(entry.size_bytes);
                }
            }
        }
        quota.used_cache_bytes = used;
        quota.pinned_bytes = pinned;
        quota
    }

    fn trigger_soundboard_clip(
        &self,
        service: &TruongP2pService,
        voice: &VoiceController,
        group_id: &GroupId,
        clip: &SoundboardClip,
    ) {
        let file_path = self.runtime.lock().soundboard_paths.get(&clip.id).cloned();
        let decoded =
            load_or_synthesize_soundboard_clip(&clip.id, file_path.as_deref(), clip.volume);
        voice.play_soundboard_clip(decoded);
        let played_by = service.identity_summary().peer_id;
        self.emit(DaemonEvent::SoundboardPlayed {
            group_id: group_id.clone(),
            clip_id: clip.id.clone(),
            played_by,
        });
    }

    /// Tells the group this peer left voice, and the UI who is still in the channel.
    async fn announce_voice_leave(&self, service: &TruongP2pService, left: &ActiveVoiceState) {
        let _ = service.send_voice_roster(&left.group_id, Vec::new()).await;
        let snap = voice_channel_snapshot(
            &self.runtime.lock(),
            service,
            &left.group_id,
            &left.channel_id,
        );
        self.emit(DaemonEvent::VoicePresenceChanged(snap));
    }

    fn local_voice_roster_entry(&self, my_peer: PeerId) -> Option<VoiceRosterEntry> {
        let rt = self.runtime.lock();
        rt.voice.as_ref().map(|v| v.roster_entry(my_peer))
    }

    fn build_local_voice_snapshot(
        &self,
        service: &TruongP2pService,
        group_id: &GroupId,
    ) -> Option<VoicePresenceSnapshot> {
        let rt = self.runtime.lock();
        let v = rt.voice.as_ref()?;
        if &v.group_id != group_id {
            return None;
        }
        Some(voice_channel_snapshot(
            &rt,
            service,
            group_id,
            &v.channel_id,
        ))
    }

    async fn dispatch(&self, request: DaemonRequest) -> DaemonResponse {
        // Commands allowed even while locked (or requiring exclusive session lock).
        match request {
            DaemonRequest::Ping => DaemonResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                timestamp_ms: now_ms(),
            },
            DaemonRequest::Shutdown => {
                let _ = self.shutdown_tx.send(true);
                DaemonResponse::Ack
            }
            DaemonRequest::GetLockStatus => {
                let locked = self.is_locked().await;
                DaemonResponse::LockStatus(self.current_lock_status(locked))
            }
            DaemonRequest::GetStatus => DaemonResponse::Status(self.status()),
            DaemonRequest::TouchActivity => {
                if !self.is_locked().await {
                    self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                }
                DaemonResponse::Ack
            }
            DaemonRequest::UnlockApp { passcode } => {
                if !self.is_locked().await {
                    zeroize_string(passcode);
                    return DaemonResponse::LockStatus(self.current_lock_status(false));
                }
                let unlock_res = {
                    let mut guard = self.vault.lock();
                    let Some(vault) = guard.as_mut() else {
                        drop(guard);
                        zeroize_string(passcode);
                        return Self::err("passcode_not_enabled", "Passcode lock is not enabled.");
                    };
                    vault.unlock(&passcode)
                };
                zeroize_string(passcode);
                let storage_key = match unlock_res {
                    Ok(key) => key,
                    Err(err) => return Self::map_vault_err(err),
                };
                let unlocked = match self.open_unlocked_session(storage_key).await {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::error!(error = %err, "failed to open encrypted session after unlock");
                        return Self::err(
                            "unlock_failed",
                            "Couldn't unlock your messages right now. Please try again.",
                        );
                    }
                };
                *self.last_status.lock() = unlocked.service.status();
                *self.session.write().await = Some(unlocked);
                self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                let status = self.current_lock_status(false);
                self.emit(DaemonEvent::AppUnlocked(status.clone()));
                DaemonResponse::LockStatus(status)
            }
            DaemonRequest::LockApp => {
                let enabled = self
                    .vault
                    .lock()
                    .as_ref()
                    .is_some_and(AppVault::is_passcode_enabled);
                if !enabled {
                    return Self::err(
                        "passcode_not_enabled",
                        "Enable a passcode in Privacy & Security settings first.",
                    );
                }
                self.lock_internal().await;
                DaemonResponse::LockStatus(self.current_lock_status(true))
            }
            DaemonRequest::EnablePasscode {
                passcode,
                auto_lock_minutes,
            } => {
                let storage_key = {
                    let guard = self.session.read().await;
                    let Some(session) = guard.as_ref() else {
                        drop(guard);
                        zeroize_string(passcode);
                        return Self::err(LOCKED_ERROR_CODE, LOCKED_ERROR_MESSAGE);
                    };
                    session.storage_key.clone()
                };
                let mut guard = self.vault.lock();
                let Some(vault) = guard.as_mut() else {
                    drop(guard);
                    zeroize_string(passcode);
                    return Self::err("unsupported", "Passcode lock requires persistent storage.");
                };
                let res = vault.enable_passcode_with_key(
                    &storage_key,
                    &passcode,
                    auto_lock_minutes,
                    self.secret_store.as_ref(),
                );
                zeroize_string(passcode);
                if let Err(err) = res {
                    return Self::map_vault_err(err);
                }
                self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                DaemonResponse::LockStatus(vault.status(false))
            }
            DaemonRequest::ChangePasscode {
                current_passcode,
                new_passcode,
            } => {
                if self.is_locked().await {
                    zeroize_string(current_passcode);
                    zeroize_string(new_passcode);
                    return Self::err(LOCKED_ERROR_CODE, LOCKED_ERROR_MESSAGE);
                }
                let mut guard = self.vault.lock();
                let Some(vault) = guard.as_mut() else {
                    drop(guard);
                    zeroize_string(current_passcode);
                    zeroize_string(new_passcode);
                    return Self::err("passcode_not_enabled", "Passcode lock is not enabled.");
                };
                let res = vault.change_passcode(&current_passcode, &new_passcode);
                zeroize_string(current_passcode);
                zeroize_string(new_passcode);
                if let Err(err) = res {
                    return Self::map_vault_err(err);
                }
                self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                DaemonResponse::LockStatus(vault.status(false))
            }
            DaemonRequest::DisablePasscode { current_passcode } => {
                if self.is_locked().await {
                    zeroize_string(current_passcode);
                    return Self::err(LOCKED_ERROR_CODE, LOCKED_ERROR_MESSAGE);
                }
                let mut guard = self.vault.lock();
                let Some(vault) = guard.as_mut() else {
                    drop(guard);
                    zeroize_string(current_passcode);
                    return Self::err("passcode_not_enabled", "Passcode lock is not enabled.");
                };
                let res = vault.disable_passcode(&current_passcode, self.secret_store.as_ref());
                zeroize_string(current_passcode);
                if let Err(err) = res {
                    return Self::map_vault_err(err);
                }
                self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                DaemonResponse::LockStatus(vault.status(false))
            }
            DaemonRequest::SetAutoLockMinutes { minutes } => {
                if self.is_locked().await {
                    return Self::err(LOCKED_ERROR_CODE, LOCKED_ERROR_MESSAGE);
                }
                let mut guard = self.vault.lock();
                let Some(vault) = guard.as_mut() else {
                    return Self::err("unsupported", "Passcode lock requires persistent storage.");
                };
                if let Err(err) = vault.set_auto_lock_minutes(minutes) {
                    return Self::map_vault_err(err);
                }
                self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
                DaemonResponse::LockStatus(vault.status(false))
            }
            other => {
                let guard = self.session.read().await;
                let Some(session) = guard.as_ref() else {
                    return Self::err(LOCKED_ERROR_CODE, LOCKED_ERROR_MESSAGE);
                };
                let resp = self.dispatch_unlocked(session, other).await;
                *self.last_status.lock() = session.service.status();
                resp
            }
        }
    }

    async fn dispatch_unlocked(
        &self,
        session: &UnlockedSession,
        request: DaemonRequest,
    ) -> DaemonResponse {
        let service = &session.service;
        let identity = &session.identity;
        let voice = &session.voice;
        let storage_key = &session.storage_key;
        match request {
            DaemonRequest::GetIdentity => DaemonResponse::Identity(self.identity_summary(service)),
            DaemonRequest::UpdateProfile { mut profile } => {
                let trimmed = profile.display_name.trim().to_owned();
                if trimmed.is_empty() {
                    return Self::err("invalid_name", "Please enter a display name.");
                }
                profile.display_name = trimmed;
                service.update_profile(profile.clone());
                if let Some(ref dir) = self.data_dir {
                    save_profile_encrypted(dir, storage_key, &profile);
                }
                let peer_id = service.identity_summary().peer_id;
                if let Ok(groups) = service.list_groups() {
                    for g in groups {
                        let _ = service
                            .send_presence(&g.id, profile.status, profile.status_text.clone())
                            .await;
                        self.emit(DaemonEvent::PresenceChanged {
                            group_id: g.id,
                            peer_id: peer_id.clone(),
                            status: profile.status,
                            status_text: profile.status_text.clone(),
                        });
                    }
                }
                DaemonResponse::Identity(self.identity_summary(service))
            }
            DaemonRequest::ExportRecoveryBundle { passphrase } => {
                if passphrase.trim().is_empty() {
                    zeroize_string(passphrase);
                    return Self::err("invalid_passphrase", "Recovery passphrase cannot be empty");
                }
                let res = service.export_recovery_bundle(&passphrase);
                zeroize_string(passphrase);
                match res {
                    Ok(bundle) => DaemonResponse::RecoveryBundle(bundle),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::ImportRecoveryBundle { bundle, passphrase } => {
                if passphrase.trim().is_empty() {
                    zeroize_string(passphrase);
                    return Self::err("invalid_passphrase", "Recovery passphrase cannot be empty");
                }
                let current_device_id = service.identity_summary().device_id;
                let res =
                    LocalIdentity::import_recovery_bundle(&bundle, &passphrase, current_device_id);
                zeroize_string(passphrase);
                let recovered = match res {
                    Ok(id) => id,
                    Err(err) => {
                        tracing::warn!(error = %err, "import recovery bundle failed");
                        return Self::err(
                            "invalid_recovery_bundle",
                            "Couldn't unlock that backup. Double-check your passphrase and try again.",
                        );
                    }
                };
                if let Err(err) =
                    recovered.persist(self.secret_store.as_ref(), &self.secret_account)
                {
                    tracing::warn!(error = %err, "failed to persist recovered identity to secret store");
                    return Self::err(
                        "recovery_persist_failed",
                        "Unlocked your backup, but couldn't save it to your device keychain. Please check permissions and try again.",
                    );
                }
                let mut summary = self.identity_summary(service);
                summary.peer_id = recovered.peer_id();
                summary.x25519_pubkey = recovered.x25519_pubkey();
                DaemonResponse::Identity(summary)
            }
            DaemonRequest::ListGroups => match service.list_groups() {
                Ok(groups) => DaemonResponse::Groups(groups),
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::CreateGroup { name, description } => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Self::err("invalid_name", "Please enter a group name.");
                }
                if trimmed.chars().count() > MAX_GROUP_NAME_LEN
                    || trimmed.len() > MAX_GROUP_NAME_LEN * 4
                {
                    return Self::err(
                        "invalid_name",
                        format!("Group name must be {MAX_GROUP_NAME_LEN} characters or fewer."),
                    );
                }
                let summary = match service.create_group(trimmed.to_owned(), description).await {
                    Ok(s) => s,
                    Err(err) => return Self::map_p2p_err(err),
                };
                // Provision a default voice channel alongside #general so voice/screen share works out of the box.
                if let Err(err) = service
                    .create_channel(
                        &summary.id,
                        "Lounge".to_owned(),
                        ChannelKind::Voice,
                        Some("Voice & screen share".to_owned()),
                    )
                    .await
                {
                    tracing::warn!(group = %summary.id, error = %err, "failed to create default voice channel");
                }
                tokio::task::yield_now().await;
                self.emit(DaemonEvent::StatusChanged(service.status()));
                DaemonResponse::GroupCreated(summary)
            }
            DaemonRequest::JoinGroupByTicket { ticket } => {
                let trimmed = ticket.trim();
                if trimmed.is_empty() {
                    return Self::err(
                        "invalid_ticket",
                        "Please paste an invite code to join a group.",
                    );
                }
                match service.join_group_by_ticket(trimmed).await {
                    Ok(summary) => {
                        self.emit(DaemonEvent::StatusChanged(service.status()));
                        DaemonResponse::GroupCreated(summary)
                    }
                    Err(err) => Self::map_join_ticket_err(err),
                }
            }
            DaemonRequest::CreateInviteTicket { group_id, ttl_secs } => {
                if let Ok(members) = service.list_members(&group_id) {
                    let active = members.iter().filter(|m| !m.revoked).count();
                    if active >= MAX_GROUP_MEMBERS {
                        return Self::err(
                            "group_full",
                            format!(
                                "This group is full ({MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} members)."
                            ),
                        );
                    }
                }
                // Wait briefly on fresh launches so relay hints are embedded in open-internet invites.
                if self.use_relays && service.node().local_bootstrap_peer().relay_url.is_none() {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(2500),
                        service.node().endpoint().online(),
                    )
                    .await;
                }
                let ttl = ttl_secs.clamp(60, 7 * 24 * 3600);
                match service.create_invite_ticket(&group_id, ttl) {
                    Ok((ticket, expires_at_ms)) => DaemonResponse::InviteTicket {
                        ticket,
                        expires_at_ms,
                    },
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::LeaveGroup { group_id } => {
                let (left_voice, soundboard_snapshot, quotas_snapshot) = {
                    let mut rt = self.runtime.lock();
                    let lv = if rt.voice.as_ref().is_some_and(|v| v.group_id == group_id) {
                        rt.voice.take()
                    } else {
                        None
                    };
                    let removed_clips = rt.soundboard_clips.remove(&group_id);
                    if let Some(clips) = &removed_clips {
                        for clip in clips {
                            rt.soundboard_paths.remove(&clip.id);
                        }
                    }
                    let removed_quota = rt.storage_quotas.remove(&group_id);
                    rt.group_blob_hashes.remove(&group_id);
                    (
                        lv,
                        removed_clips.map(|_| rt.soundboard_clips.clone()),
                        removed_quota.map(|_| rt.storage_quotas.clone()),
                    )
                };
                if let Some(ref dir) = self.data_dir {
                    if let Some(ref clips) = soundboard_snapshot {
                        save_encrypted_json(
                            dir,
                            SOUNDBOARD_FILE,
                            SOUNDBOARD_AAD,
                            storage_key,
                            clips,
                        );
                    }
                    if let Some(ref quotas) = quotas_snapshot {
                        save_encrypted_json(
                            dir,
                            STORAGE_QUOTAS_FILE,
                            STORAGE_QUOTAS_AAD,
                            storage_key,
                            quotas,
                        );
                    }
                }
                if let Some((wg, _wc, streamer)) = self.video.watching_target()
                    && wg == group_id
                {
                    self.video.clear_viewer_watch_for_group(&group_id);
                    if let Some(transport) = self.video.media_transport() {
                        let _ = transport
                            .send_control_message(
                                &streamer,
                                &MediaControlMessage::UnsubscribeTrack {
                                    rung: StreamQualityRung::Primary4k60,
                                },
                            )
                            .await;
                    }
                }
                if left_voice.is_some() {
                    self.video.stop_share();
                    self.video.clear_media_security();
                    voice.stop_voice_session();
                } else if self.video.security_group().as_ref() == Some(&group_id) {
                    self.video.clear_media_security();
                }
                if let Some(v) = left_voice {
                    let _ = service.send_voice_roster(&v.group_id, Vec::new()).await;
                    self.emit(DaemonEvent::VoicePresenceChanged(VoicePresenceSnapshot {
                        group_id: v.group_id,
                        channel_id: v.channel_id,
                        participants: Vec::new(),
                        active_screen_sharer: None,
                        loopback_ws_url: None,
                        loopback_ws_token: None,
                    }));
                }
                match service.leave_group(&group_id).await {
                    Ok(()) => {
                        self.emit(DaemonEvent::StatusChanged(service.status()));
                        DaemonResponse::Ack
                    }
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::ListChannels { group_id } => match service.list_channels(&group_id) {
                Ok(channels) => DaemonResponse::Channels(channels),
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::CreateChannel {
                group_id,
                name,
                kind,
                topic,
            } => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Self::err("invalid_name", "Channel name cannot be empty.");
                }
                if trimmed.chars().count() > MAX_CHANNEL_NAME_LEN
                    || trimmed.len() > MAX_CHANNEL_NAME_LEN * 4
                {
                    return Self::err(
                        "invalid_name",
                        format!("Channel name must be {MAX_CHANNEL_NAME_LEN} characters or fewer."),
                    );
                }
                if let Ok(existing) = service.list_channels(&group_id)
                    && existing.len() >= MAX_CHANNELS_PER_GROUP
                {
                    return Self::err(
                        "channel_limit_reached",
                        format!(
                            "This group already has the maximum of {MAX_CHANNELS_PER_GROUP} channels."
                        ),
                    );
                }
                match service
                    .create_channel(&group_id, trimmed.to_owned(), kind, topic)
                    .await
                {
                    Ok(channel) => DaemonResponse::ChannelCreated(channel),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::DeleteChannel {
                group_id,
                channel_id,
            } => match service.delete_channel(&group_id, &channel_id).await {
                Ok(()) => {
                    let left_voice =
                        {
                            let mut rt = self.runtime.lock();
                            if rt.voice.as_ref().is_some_and(|v| {
                                v.group_id == group_id && v.channel_id == channel_id
                            }) {
                                rt.voice.take()
                            } else {
                                None
                            }
                        };
                    if let Some((wg, wc, streamer)) = self.video.watching_target()
                        && wg == group_id
                        && wc == channel_id
                    {
                        self.video
                            .clear_viewer_watch_for_channel(&group_id, &channel_id);
                        if let Some(transport) = self.video.media_transport() {
                            let _ = transport
                                .send_control_message(
                                    &streamer,
                                    &MediaControlMessage::UnsubscribeTrack {
                                        rung: StreamQualityRung::Primary4k60,
                                    },
                                )
                                .await;
                        }
                    }
                    if let Some(v) = left_voice {
                        self.video.stop_share();
                        self.video.clear_media_security();
                        voice.stop_voice_session();
                        let _ = service.send_voice_roster(&v.group_id, Vec::new()).await;
                        self.emit(DaemonEvent::VoicePresenceChanged(VoicePresenceSnapshot {
                            group_id: v.group_id,
                            channel_id: v.channel_id,
                            participants: Vec::new(),
                            active_screen_sharer: None,
                            loopback_ws_url: None,
                            loopback_ws_token: None,
                        }));
                    }
                    DaemonResponse::Ack
                }
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::ListMembers { group_id } => match service.list_members(&group_id) {
                Ok(members) => DaemonResponse::Members(members),
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::SetMemberRole {
                group_id,
                target_peer,
                role,
            } => match service.set_member_role(&group_id, target_peer, role).await {
                Ok(()) => DaemonResponse::Ack,
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::KickMember {
                group_id,
                target_peer,
                reason,
            } => match service
                .kick_member(&group_id, target_peer.clone(), reason)
                .await
            {
                Ok(()) => {
                    // Only cut off the kicked peer on /truongchat/media/1 when this group owns the
                    // active media security context, so kicking from Group A never disrupts an
                    // active call in Group B where the peer remains an active member.
                    if self.video.security_group().as_ref() == Some(&group_id) {
                        self.video
                            .revoke_media_peer_with_events(&target_peer, &self.events)
                            .await;
                        voice.remove_peer(target_peer.clone());
                        sync_media_security_for_group(service, &self.video, &group_id);
                    }
                    if let Ok(members) = service.list_members(&group_id)
                        && let Some(member) = members.into_iter().find(|m| m.peer_id == target_peer)
                    {
                        self.emit(DaemonEvent::MemberUpdated {
                            group_id: group_id.clone(),
                            member,
                        });
                    }
                    if let Ok(Some(group)) = service.state().db().get_group(&group_id) {
                        self.emit(DaemonEvent::GroupUpdated(group));
                    }
                    DaemonResponse::Ack
                }
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::GetMessages {
                group_id,
                channel_id,
                before_timestamp_ms,
                limit,
            } => {
                let capped = limit.clamp(1, MAX_MESSAGES_PAGE);
                match service.get_messages(&group_id, &channel_id, before_timestamp_ms, capped) {
                    Ok((messages, has_more)) => DaemonResponse::Messages { messages, has_more },
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::SendMessage {
                group_id,
                channel_id,
                content,
                reply_to,
                attachments,
                link_preview,
            } => {
                if content.len() > MAX_MESSAGE_BYTES {
                    return Self::err(
                        "message_too_large",
                        format!("Message exceeds {MAX_MESSAGE_BYTES} bytes"),
                    );
                }
                if attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
                    return Self::err(
                        "too_many_attachments",
                        format!("At most {MAX_ATTACHMENTS_PER_MESSAGE} attachments per message"),
                    );
                }
                if let Some(ref preview) = link_preview
                    && preview
                        .thumb_data_url
                        .as_ref()
                        .is_some_and(|u| u.len() > MAX_LINK_PREVIEW_THUMB_BYTES)
                {
                    return Self::err(
                        "preview_too_large",
                        format!(
                            "Link preview thumbnail exceeds {MAX_LINK_PREVIEW_THUMB_BYTES} bytes"
                        ),
                    );
                }
                match service
                    .send_message(
                        group_id.clone(),
                        channel_id,
                        content,
                        reply_to,
                        attachments.clone(),
                        link_preview,
                    )
                    .await
                {
                    Ok(msg) => {
                        if !attachments.is_empty() {
                            let mut rt = self.runtime.lock();
                            let tracked = rt.group_blob_hashes.entry(group_id.clone()).or_default();
                            for att in &attachments {
                                tracked.insert(att.blob_hash.clone());
                                if service
                                    .state()
                                    .db()
                                    .get_blob_cache_entry(&att.blob_hash)
                                    .ok()
                                    .flatten()
                                    .is_none()
                                {
                                    let _ = service.state().db().record_blob_access(
                                        &att.blob_hash,
                                        &group_id,
                                        att.size_bytes,
                                        now_ms(),
                                        false,
                                    );
                                }
                            }
                        }
                        DaemonResponse::MessageSent(msg)
                    }
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::EditMessage {
                group_id,
                channel_id,
                message_id,
                new_content,
            } => {
                if new_content.len() > MAX_MESSAGE_BYTES {
                    return Self::err(
                        "message_too_large",
                        format!("Message exceeds {MAX_MESSAGE_BYTES} bytes"),
                    );
                }
                match service
                    .edit_message(&group_id, &channel_id, &message_id, &new_content)
                    .await
                {
                    Ok(updated) => DaemonResponse::MessageSent(updated),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::DeleteMessage {
                group_id,
                channel_id,
                message_id,
            } => match service
                .delete_message(&group_id, &channel_id, &message_id)
                .await
            {
                Ok(()) => DaemonResponse::Ack,
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::ToggleReaction {
                group_id,
                channel_id,
                message_id,
                emoji,
                emote_id,
            } => match service
                .toggle_reaction(group_id, channel_id, message_id, emoji, emote_id)
                .await
            {
                Ok(_) => DaemonResponse::Ack,
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::SetPinnedMessage {
                group_id,
                channel_id,
                message_id,
                pinned,
            } => match service
                .set_pinned_message(&group_id, &channel_id, &message_id, pinned)
                .await
            {
                Ok(()) => {
                    if let Ok(Some(msg)) = service.state().db().get_message(&message_id) {
                        for att in &msg.attachments {
                            let _ = service.state().db().set_blob_pinned(&att.blob_hash, pinned);
                            if let Some(ref thumb) = att.thumb_blob_hash {
                                let _ = service.state().db().set_blob_pinned(thumb, pinned);
                            }
                        }
                        self.emit(DaemonEvent::MessageEdited(msg));
                    }
                    DaemonResponse::Ack
                }
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::SendTyping {
                group_id,
                channel_id,
                is_typing,
            } => {
                let peer_id = service.identity_summary().peer_id;
                let _ = service.send_typing(&group_id, &channel_id, is_typing).await;
                self.emit(DaemonEvent::TypingChanged {
                    group_id,
                    channel_id,
                    peer_id,
                    is_typing,
                });
                DaemonResponse::Ack
            }
            DaemonRequest::SearchMessages {
                group_id,
                channel_id,
                query,
                limit,
            } => {
                if query.trim().is_empty() {
                    return DaemonResponse::SearchResults(Vec::new());
                }
                match service.search_messages(
                    &group_id,
                    channel_id.as_ref(),
                    &query,
                    limit.clamp(1, 100),
                ) {
                    Ok(hits) => DaemonResponse::SearchResults(hits),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::UploadBlob {
                file_path,
                mime_type,
                group_id,
            } => {
                let path = Path::new(&file_path);
                if !path.is_file() {
                    return Self::err(
                        "io_error",
                        "Couldn't find that file. Make sure it hasn't been moved or deleted.",
                    );
                }
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("attachment")
                    .to_owned();
                let target_group = match group_id {
                    Some(gid) => {
                        if gid.as_str().trim().is_empty() {
                            return Self::err("invalid_group", "Group ID cannot be empty.");
                        }
                        gid
                    }
                    None => GroupId::new("local"),
                };
                self.active_transfers.fetch_add(1, Ordering::SeqCst);
                let res = service.upload_blob(&target_group, path, &mime_type).await;
                self.active_transfers.fetch_sub(1, Ordering::SeqCst);
                match res {
                    Ok(meta) => {
                        if target_group.as_str() != "local" {
                            self.runtime
                                .lock()
                                .group_blob_hashes
                                .entry(target_group)
                                .or_default()
                                .insert(meta.blob_hash.clone());
                        }
                        self.emit(DaemonEvent::BlobProgress(BlobTransferProgress {
                            blob_hash: meta.blob_hash.clone(),
                            filename,
                            direction: BlobTransferDirection::Upload,
                            state: BlobTransferState::Completed,
                            bytes_transferred: meta.size_bytes,
                            total_bytes: meta.size_bytes,
                            seeder_count: meta.seeder_count,
                            error: None,
                        }));
                        DaemonResponse::BlobUploaded(meta)
                    }
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::DownloadBlob {
                blob_hash,
                destination_path,
            } => {
                let dest = match validate_download_destination(&destination_path) {
                    Ok(p) => p,
                    Err(msg) => return Self::err("invalid_destination", msg),
                };
                let filename = dest
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("download.bin")
                    .to_owned();
                let cache_entry = service
                    .state()
                    .db()
                    .get_blob_cache_entry(&blob_hash)
                    .ok()
                    .flatten();
                let group_id = cache_entry
                    .as_ref()
                    .map(|e| e.group_id.clone())
                    .or_else(|| self.find_group_for_blob(service, &blob_hash))
                    .unwrap_or_else(|| GroupId::new("local"));
                let size_hint = cache_entry.map(|e| e.size_bytes).unwrap_or(0);
                let seeders = service.node().blobs().seeders_for(&blob_hash);
                self.active_transfers.fetch_add(1, Ordering::SeqCst);
                let res = service
                    .download_blob(
                        &group_id,
                        &blob_hash,
                        &filename,
                        &seeders,
                        size_hint,
                        Some(dest),
                        None,
                    )
                    .await;
                self.active_transfers.fetch_sub(1, Ordering::SeqCst);
                match res {
                    Ok(_) => DaemonResponse::BlobDownloadStarted { blob_hash },
                    Err(err) => Self::map_download_blob_err(err),
                }
            }
            DaemonRequest::ListCustomEmotes { group_id } => {
                match service.list_custom_emotes(&group_id) {
                    Ok(emotes) => DaemonResponse::CustomEmotes(emotes),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::AddCustomEmote {
                group_id,
                name,
                blob_hash,
                animated,
                mime_type,
            } => {
                let trimmed = name.trim();
                if trimmed.is_empty()
                    || trimmed.chars().count() > MAX_EMOTE_NAME_LEN
                    || trimmed.len() > MAX_EMOTE_NAME_LEN * 4
                {
                    return Self::err(
                        "invalid_emote_name",
                        format!("Emote name must be 1 to {MAX_EMOTE_NAME_LEN} characters."),
                    );
                }
                if let Ok(existing) = service.list_custom_emotes(&group_id)
                    && existing.len() >= MAX_EMOTES_PER_GROUP
                {
                    return Self::err(
                        "emote_limit_reached",
                        format!(
                            "This group already has the maximum of {MAX_EMOTES_PER_GROUP} custom emotes."
                        ),
                    );
                }
                if let Err(err) = service.add_custom_emote(
                    group_id.clone(),
                    trimmed.to_owned(),
                    blob_hash,
                    animated,
                    mime_type,
                ) {
                    return Self::map_p2p_err(err);
                }
                match service.list_custom_emotes(&group_id) {
                    Ok(emotes) => DaemonResponse::CustomEmotes(emotes),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::JoinVoiceChannel {
                group_id,
                channel_id,
            } => {
                let channels = match service.list_channels(&group_id) {
                    Ok(c) => c,
                    Err(err) => return Self::map_p2p_err(err),
                };
                if !channels
                    .iter()
                    .any(|c| c.id == channel_id && c.kind == ChannelKind::Voice)
                {
                    return Self::err("channel_not_found", "That voice channel couldn't be found.");
                }
                let epoch_id = service
                    .state()
                    .db()
                    .get_group(&group_id)
                    .ok()
                    .flatten()
                    .map(|g| g.current_epoch.value() as u32)
                    .unwrap_or(1);
                voice.start_voice_session_with_mode(epoch_id, self.live_audio);
                sync_media_security_for_group(service, &self.video, &group_id);
                let (left, join_clips) = {
                    let mut rt = self.runtime.lock();
                    let left = rt.voice.replace(ActiveVoiceState {
                        group_id: group_id.clone(),
                        channel_id: channel_id.clone(),
                        muted: false,
                        deafened: false,
                        screen_sharing: false,
                        screen_fps: None,
                        screen_resolution: None,
                        joined_at_ms: now_ms(),
                    });
                    let join_clips: Vec<SoundboardClip> = rt
                        .soundboard_clips
                        .get(&group_id)
                        .map(|clips| clips.iter().filter(|c| c.is_join_sound).cloned().collect())
                        .unwrap_or_default();
                    (left, join_clips)
                };
                if let Some(left) = left.filter(|v| v.group_id != group_id) {
                    self.announce_voice_leave(service, &left).await;
                }
                let my_peer = identity.peer_id();
                let transport = self.video.media_transport();
                for remote in service.ephemeral().active_voice_roster(&group_id) {
                    if remote.channel_id == channel_id && remote.peer_id != my_peer {
                        voice.add_peer(remote.peer_id.clone(), derive_local_ssrc(&remote.peer_id));
                        if let Some(ref t) = transport
                            && let Some(addr) = service.known_peer_addr(&group_id, &remote.peer_id)
                        {
                            let _ = t.connect_peer(addr).await;
                        }
                    }
                }
                if let Some(local_entry) = self.local_voice_roster_entry(my_peer) {
                    let _ = service
                        .send_voice_roster(&group_id, vec![local_entry])
                        .await;
                }
                let Some(snap) = self.build_local_voice_snapshot(service, &group_id) else {
                    return Self::err("internal_error", "Failed to build voice snapshot");
                };
                self.emit(DaemonEvent::VoicePresenceChanged(snap.clone()));
                for clip in &join_clips {
                    self.trigger_soundboard_clip(service, voice, &group_id, clip);
                }
                DaemonResponse::VoiceJoined(snap)
            }
            DaemonRequest::LeaveVoiceChannel => {
                let local_peer = identity.peer_id();
                let remote_watch = self.video.watching_target();
                self.video.clear_viewer_watch();
                if let Some((_gid, _cid, streamer)) = remote_watch
                    && streamer != local_peer
                    && let Some(transport) = self.video.media_transport()
                {
                    let _ = transport
                        .send_control_message(
                            &streamer,
                            &MediaControlMessage::UnsubscribeTrack {
                                rung: StreamQualityRung::Primary4k60,
                            },
                        )
                        .await;
                }
                self.video.stop_share();
                self.video.clear_media_security();
                voice.stop_voice_session();
                let prev = self.runtime.lock().voice.take();
                if let Some(v) = prev {
                    self.announce_voice_leave(service, &v).await;
                }
                DaemonResponse::Ack
            }
            DaemonRequest::SetVoiceState { muted, deafened } => {
                let group_id = {
                    let mut rt = self.runtime.lock();
                    let Some(ref mut v) = rt.voice else {
                        return Self::err(
                            "not_in_voice",
                            "Not currently connected to a voice channel",
                        );
                    };
                    v.muted = muted || deafened;
                    v.deafened = deafened;
                    v.group_id.clone()
                };
                voice.set_voice_state(muted, deafened);
                if let Some(local_entry) = self.local_voice_roster_entry(identity.peer_id()) {
                    let _ = service
                        .send_voice_roster(&group_id, vec![local_entry])
                        .await;
                }
                if let Some(snap) = self.build_local_voice_snapshot(service, &group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::GetVoicePresence { group_id } => {
                let mut by_channel: BTreeMap<ChannelId, VoicePresenceSnapshot> = BTreeMap::new();
                if let Some(local) = self.build_local_voice_snapshot(service, &group_id) {
                    by_channel.insert(local.channel_id.clone(), local);
                }
                for entry in service.ephemeral().active_voice_roster(&group_id) {
                    let snap = by_channel
                        .entry(entry.channel_id.clone())
                        .or_insert_with(|| VoicePresenceSnapshot {
                            group_id: group_id.clone(),
                            channel_id: entry.channel_id.clone(),
                            participants: Vec::new(),
                            active_screen_sharer: None,
                            loopback_ws_url: None,
                            loopback_ws_token: None,
                        });
                    if !snap.participants.iter().any(|p| p.peer_id == entry.peer_id) {
                        if entry.screen_sharing && snap.active_screen_sharer.is_none() {
                            snap.active_screen_sharer = Some(entry.peer_id.clone());
                        }
                        snap.participants.push(entry);
                    }
                }
                DaemonResponse::VoicePresence(by_channel.into_values().collect())
            }
            DaemonRequest::StartScreenShare {
                target_id,
                fps,
                max_bitrate_kbps,
                capture_audio,
            } => {
                let (group_id, channel_id, ws_handle) = {
                    let mut rt = self.runtime.lock();
                    let Some(ref mut v) = rt.voice else {
                        return Self::err(
                            "not_in_voice",
                            "Join a voice channel before sharing your screen",
                        );
                    };
                    v.screen_sharing = true;
                    v.screen_fps = Some(fps);
                    v.screen_resolution = Some("3840x2160".to_owned());
                    (
                        v.group_id.clone(),
                        v.channel_id.clone(),
                        rt.loopback_ws_handle.clone(),
                    )
                };
                let config = ScreenShareConfig {
                    source_id: target_id,
                    include_app_audio: capture_audio,
                    target_fps: fps,
                    max_bitrate_kbps,
                    preferred_codec: VideoCodec::Hevc,
                    hdr_to_sdr: false,
                };
                sync_media_security_for_group(service, &self.video, &group_id);
                let streamer = identity.peer_id();
                let _ = self.video.start_share(
                    streamer.clone(),
                    group_id.clone(),
                    channel_id,
                    config,
                    ws_handle,
                    self.events.clone(),
                );
                if let Some(local_entry) = self.local_voice_roster_entry(streamer) {
                    let _ = service
                        .send_voice_roster(&group_id, vec![local_entry])
                        .await;
                }
                if let Some(snap) = self.build_local_voice_snapshot(service, &group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::StopScreenShare => {
                self.video.stop_share();
                let group_id = {
                    let mut rt = self.runtime.lock();
                    let Some(ref mut v) = rt.voice else {
                        return DaemonResponse::Ack;
                    };
                    v.screen_sharing = false;
                    v.screen_fps = None;
                    v.screen_resolution = None;
                    v.group_id.clone()
                };
                if let Some(local_entry) = self.local_voice_roster_entry(identity.peer_id()) {
                    let _ = service
                        .send_voice_roster(&group_id, vec![local_entry])
                        .await;
                }
                if let Some(snap) = self.build_local_voice_snapshot(service, &group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::ListAudioDevices => DaemonResponse::AudioDevices(voice.list_devices()),
            DaemonRequest::GetVoiceConfig => DaemonResponse::VoiceConfig(voice.config()),
            DaemonRequest::UpdateVoiceConfig(config) => match voice.update_config(config) {
                Ok(updated) => {
                    if let Some(ref dir) = self.data_dir {
                        save_encrypted_json(
                            dir,
                            VOICE_CONFIG_FILE,
                            VOICE_CONFIG_AAD,
                            storage_key,
                            &updated,
                        );
                    }
                    DaemonResponse::VoiceConfig(updated)
                }
                Err(msg) => Self::err("voice_config_error", msg),
            },
            DaemonRequest::SetPeerVolume { peer_id, volume } => {
                let _ = voice.set_peer_volume(peer_id, volume);
                DaemonResponse::Ack
            }
            DaemonRequest::SetPttActive(active) => {
                voice.set_ptt_active(active);
                DaemonResponse::Ack
            }
            DaemonRequest::ListCaptureSources => {
                let sources =
                    tokio::task::spawn_blocking(VideoSessionManager::list_capture_sources)
                        .await
                        .unwrap_or_default();
                DaemonResponse::CaptureSources(sources)
            }
            DaemonRequest::StartScreenShareWithConfig {
                group_id,
                channel_id,
                config,
            } => {
                let ws_handle = {
                    let mut rt = self.runtime.lock();
                    let Some(ref mut v) = rt.voice else {
                        return Self::err(
                            "not_in_voice",
                            "Join a voice channel before sharing your screen",
                        );
                    };
                    if v.group_id != group_id || v.channel_id != channel_id {
                        return Self::err(
                            "channel_mismatch",
                            "Not connected to the requested voice channel",
                        );
                    }
                    v.screen_sharing = true;
                    v.screen_fps = Some(config.target_fps);
                    v.screen_resolution = Some("3840x2160".to_owned());
                    rt.loopback_ws_handle.clone()
                };
                sync_media_security_for_group(service, &self.video, &group_id);
                let streamer = identity.peer_id();
                let _ = self.video.start_share(
                    streamer.clone(),
                    group_id.clone(),
                    channel_id,
                    config,
                    ws_handle,
                    self.events.clone(),
                );
                if let Some(local_entry) = self.local_voice_roster_entry(streamer) {
                    let _ = service
                        .send_voice_roster(&group_id, vec![local_entry])
                        .await;
                }
                if let Some(snap) = self.build_local_voice_snapshot(service, &group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::WatchStream {
                group_id,
                channel_id,
                streamer_peer_id,
                capabilities,
            } => {
                let local_peer = identity.peer_id();
                if streamer_peer_id != local_peer {
                    sync_media_security_for_group(service, &self.video, &group_id);
                }
                let _ = self.video.watch_stream(
                    local_peer.clone(),
                    group_id.clone(),
                    channel_id,
                    streamer_peer_id.clone(),
                    capabilities.clone(),
                    &self.events,
                );
                if streamer_peer_id != local_peer
                    && let Some(transport) = self.video.media_transport()
                    && let Some(addr) = service.known_peer_addr(&group_id, &streamer_peer_id)
                    && transport.connect_peer(addr).await.is_ok()
                {
                    let _ = transport
                        .send_control_message(
                            &streamer_peer_id,
                            &MediaControlMessage::SubscribeTrack {
                                rung: StreamQualityRung::Primary4k60,
                                viewer_caps: capabilities,
                            },
                        )
                        .await;
                    let _ = transport
                        .send_control_message(
                            &streamer_peer_id,
                            &MediaControlMessage::PliKeyframeRequest {
                                gop_id: 0,
                                rung: StreamQualityRung::Primary4k60,
                                requester: local_peer,
                            },
                        )
                        .await;
                }
                DaemonResponse::Ack
            }
            DaemonRequest::StopWatchingStream => {
                let local_peer = identity.peer_id();
                let remote_target = self.video.watching_target();
                self.video.stop_watching(&local_peer, &self.events);
                if let Some((_gid, _cid, streamer)) = remote_target
                    && streamer != local_peer
                    && let Some(transport) = self.video.media_transport()
                {
                    let _ = transport
                        .send_control_message(
                            &streamer,
                            &MediaControlMessage::UnsubscribeTrack {
                                rung: StreamQualityRung::Primary4k60,
                            },
                        )
                        .await;
                }
                DaemonResponse::Ack
            }
            DaemonRequest::GetStreamStats => {
                DaemonResponse::StreamStats(self.video.current_stats())
            }
            DaemonRequest::ListSoundboardClips { group_id } => {
                let clips = self
                    .runtime
                    .lock()
                    .soundboard_clips
                    .get(&group_id)
                    .cloned()
                    .unwrap_or_default();
                DaemonResponse::SoundboardClips(clips)
            }
            DaemonRequest::PlaySoundboardClip { group_id, clip_id } => {
                let existing = self
                    .runtime
                    .lock()
                    .soundboard_clips
                    .get(&group_id)
                    .and_then(|list| list.iter().find(|c| c.id == clip_id).cloned());
                if let Some(clip) = existing {
                    self.trigger_soundboard_clip(service, voice, &group_id, &clip);
                } else {
                    let decoded = load_or_synthesize_soundboard_clip(&clip_id, None, 1.0);
                    voice.play_soundboard_clip(decoded);
                    let played_by = identity.peer_id();
                    self.emit(DaemonEvent::SoundboardPlayed {
                        group_id,
                        clip_id,
                        played_by,
                    });
                }
                DaemonResponse::Ack
            }
            DaemonRequest::AddSoundboardClip {
                group_id,
                name,
                file_path,
                is_join_sound,
            } => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Self::err("invalid_name", "Soundboard clip name cannot be empty.");
                }
                if trimmed.chars().count() > MAX_CHANNEL_NAME_LEN
                    || trimmed.len() > MAX_CHANNEL_NAME_LEN * 4
                {
                    return Self::err(
                        "invalid_name",
                        format!(
                            "Soundboard clip name must be {MAX_CHANNEL_NAME_LEN} characters or fewer."
                        ),
                    );
                }
                {
                    let rt = self.runtime.lock();
                    if rt
                        .soundboard_clips
                        .get(&group_id)
                        .is_some_and(|clips| clips.len() >= MAX_SOUNDBOARD_CLIPS_PER_GROUP)
                    {
                        return Self::err(
                            "soundboard_limit_reached",
                            format!(
                                "This group already has the maximum of {MAX_SOUNDBOARD_CLIPS_PER_GROUP} soundboard clips."
                            ),
                        );
                    }
                }
                let path = PathBuf::from(&file_path);
                let (blob_hash, duration_ms) = if path.is_file() {
                    if let Ok(bytes) = std::fs::read(&path) {
                        let hash = BlobHash::from_bytes(*blake3::hash(&bytes).as_bytes());
                        let dur =
                            truongchat_audio_engine::DecodedSoundboardClip::from_ogg_opus_bytes(
                                trimmed, &bytes, 1.0,
                            )
                            .map(|d| d.duration_ms())
                            .unwrap_or(0);
                        (hash, dur)
                    } else {
                        (
                            BlobHash::from_bytes(*blake3::hash(file_path.as_bytes()).as_bytes()),
                            0,
                        )
                    }
                } else {
                    (
                        BlobHash::from_bytes(*blake3::hash(file_path.as_bytes()).as_bytes()),
                        0,
                    )
                };
                let clip_id = uuid::Uuid::now_v7().to_string();
                let clip = SoundboardClip {
                    id: clip_id.clone(),
                    group_id: group_id.clone(),
                    name: trimmed.to_owned(),
                    blob_hash,
                    duration_ms,
                    volume: 1.0,
                    is_join_sound,
                };
                let (clips_snapshot, all_clips) = {
                    let mut rt = self.runtime.lock();
                    if path.is_file() {
                        rt.soundboard_paths.insert(clip_id, path);
                    }
                    let clips = rt.soundboard_clips.entry(group_id).or_default();
                    if is_join_sound {
                        for existing in clips.iter_mut() {
                            existing.is_join_sound = false;
                        }
                    }
                    clips.push(clip);
                    (clips.clone(), rt.soundboard_clips.clone())
                };
                if let Some(ref dir) = self.data_dir {
                    save_encrypted_json(
                        dir,
                        SOUNDBOARD_FILE,
                        SOUNDBOARD_AAD,
                        storage_key,
                        &all_clips,
                    );
                }
                DaemonResponse::SoundboardClips(clips_snapshot)
            }
            DaemonRequest::GetStorageQuota { group_id } => {
                DaemonResponse::StorageQuota(self.compute_storage_quota(service, &group_id))
            }
            DaemonRequest::UpdateStorageQuota {
                group_id,
                max_cache_bytes,
                max_blob_age_days,
            } => {
                let all_quotas = {
                    let mut rt = self.runtime.lock();
                    let entry = rt.storage_quotas.entry(group_id.clone()).or_default();
                    entry.max_cache_bytes = max_cache_bytes;
                    entry.max_blob_age_days = max_blob_age_days;
                    rt.storage_quotas.clone()
                };
                if let Some(ref dir) = self.data_dir {
                    save_encrypted_json(
                        dir,
                        STORAGE_QUOTAS_FILE,
                        STORAGE_QUOTAS_AAD,
                        storage_key,
                        &all_quotas,
                    );
                }
                let max_age_ms = (max_blob_age_days > 0)
                    .then(|| u64::from(max_blob_age_days).saturating_mul(86_400_000));
                if let Err(err) = service
                    .node()
                    .blobs()
                    .evict_lru_blobs(
                        Some(&group_id),
                        max_cache_bytes,
                        max_age_ms,
                        service.state().db(),
                    )
                    .await
                {
                    tracing::warn!(group = %group_id, error = %err, "LRU blob eviction failed");
                }
                let updated = self.compute_storage_quota(service, &group_id);
                if let Some(entry) = self.runtime.lock().storage_quotas.get_mut(&group_id) {
                    entry.used_cache_bytes = updated.used_cache_bytes;
                    entry.pinned_bytes = updated.pinned_bytes;
                }
                DaemonResponse::StorageQuota(updated)
            }
            DaemonRequest::ClearGroupBlobCache { group_id } => {
                if let Err(err) = service
                    .node()
                    .blobs()
                    .evict_lru_blobs(Some(&group_id), 0, None, service.state().db())
                    .await
                {
                    return Self::map_p2p_err(err);
                }
                // Attachments staged via `UploadBlob` (which carries no group_id) are initially
                // recorded under the `"local"` bucket in `blob_cache`. Evict unpinned `"local"`
                // entries belonging to this group unless another group still references them.
                let local_bucket = GroupId::new("local");
                let group_hashes = self.collect_group_blob_hashes(service, &group_id);
                let has_unpinned_local = group_hashes.iter().any(|h| {
                    service
                        .state()
                        .db()
                        .get_blob_cache_entry(h)
                        .ok()
                        .flatten()
                        .is_some_and(|e| e.group_id == local_bucket && !e.pinned)
                });
                if has_unpinned_local {
                    let other_groups_use_local = service
                        .list_groups()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|g| g.id != group_id)
                        .any(|g| {
                            self.collect_group_blob_hashes(service, &g.id)
                                .iter()
                                .any(|h| {
                                    service
                                        .state()
                                        .db()
                                        .get_blob_cache_entry(h)
                                        .ok()
                                        .flatten()
                                        .is_some_and(|e| e.group_id == local_bucket && !e.pinned)
                                })
                        });
                    if !other_groups_use_local {
                        let _ = service
                            .node()
                            .blobs()
                            .evict_lru_blobs(Some(&local_bucket), 0, None, service.state().db())
                            .await;
                    }
                }
                let updated = self.compute_storage_quota(service, &group_id);
                let mut rt = self.runtime.lock();
                let entry = rt.storage_quotas.entry(group_id).or_default();
                entry.used_cache_bytes = updated.used_cache_bytes;
                entry.pinned_bytes = updated.pinned_bytes;
                DaemonResponse::Ack
            }
            DaemonRequest::GenerateLinkPreview { url } => match generate_link_preview(&url).await {
                Ok(preview) => DaemonResponse::LinkPreview(preview),
                Err(LinkPreviewError::SsrfBlocked(msg)) => Self::err("ssrf_blocked", msg),
                Err(LinkPreviewError::InvalidUrl(msg)) => Self::err("invalid_url", msg),
                Err(LinkPreviewError::FetchFailed(msg)) => {
                    tracing::debug!(url = %url, error = %msg, "link preview fetch unavailable");
                    DaemonResponse::LinkPreview(None)
                }
            },
            DaemonRequest::CreateDevicePairingChallenge => {
                use rand::Rng as _;
                let mut raw = [0u8; 4];
                rand::rng().fill_bytes(&mut raw);
                let num = u32::from_le_bytes(raw) % 1_000_000;
                let code = format!("{num:06}");
                let now = now_ms();
                let expires_at_ms = now.saturating_add(PAIRING_TTL_MS);
                let payload = pairing_challenge_bytes(&code, expires_at_ms);
                let signature = identity.sign(&payload);

                {
                    let mut rt = self.runtime.lock();
                    rt.pending_pairings.retain(|_, p| p.expires_at_ms > now);
                    rt.pending_pairings.insert(
                        code.clone(),
                        PendingPairingChallenge {
                            code: code.clone(),
                            expires_at_ms,
                            signature,
                        },
                    );
                }

                DaemonResponse::DevicePairing(DevicePairingChallenge {
                    code,
                    device_name: std::env::consts::OS.to_owned(),
                    expires_at_ms,
                })
            }
            DaemonRequest::CompleteDevicePairing { code, device_name } => {
                let trimmed_name = device_name.trim();
                if trimmed_name.is_empty() {
                    return Self::err("invalid_device_name", "Device name cannot be empty");
                }
                let trimmed_code = code.trim();
                let pending = {
                    let mut rt = self.runtime.lock();
                    rt.pending_pairings.remove(trimmed_code)
                };
                let Some(challenge) = pending else {
                    return Self::err(
                        "invalid_pairing_code",
                        "That pairing code isn't valid. Generate a new code and try again.",
                    );
                };
                let now = now_ms();
                if now > challenge.expires_at_ms {
                    return Self::err(
                        "pairing_expired",
                        "That pairing code has expired. Generate a new code and try again.",
                    );
                }
                let payload = pairing_challenge_bytes(&challenge.code, challenge.expires_at_ms);
                if let Err(err) =
                    verify_peer_signature(&identity.peer_id(), &payload, &challenge.signature)
                {
                    tracing::warn!(error = %err, "pairing signature verification failed");
                    return Self::err(
                        "invalid_pairing_signature",
                        "Couldn't verify that pairing code. Generate a new code and try again.",
                    );
                }

                let secondary_device_id = DeviceId::generate();
                let secondary_keys = LocalIdentity::generate(secondary_device_id.clone());
                let record = match identity.sign_device_record(
                    secondary_device_id,
                    trimmed_name.to_owned(),
                    std::env::consts::OS.to_owned(),
                    secondary_keys.peer_id(),
                    secondary_keys.x25519_pubkey(),
                    now,
                    now,
                    false,
                ) {
                    Ok(rec) => rec,
                    Err(err) => {
                        tracing::warn!(error = %err, "pairing device record signing failed");
                        return Self::err(
                            "pairing_sign_failed",
                            "Couldn't link that device right now. Please try again.",
                        );
                    }
                };
                if let Err(err) = verify_device_record(&identity.peer_id(), &record) {
                    tracing::warn!(error = %err, "pairing device record verification failed");
                    return Self::err(
                        "pairing_verify_failed",
                        "Couldn't verify the new device. Please try again.",
                    );
                }

                let devices_snapshot = {
                    let mut rt = self.runtime.lock();
                    rt.devices.push(record);
                    rt.devices.clone()
                };
                if let Some(ref dir) = self.data_dir {
                    save_encrypted_json(
                        dir,
                        DEVICES_FILE,
                        DEVICES_AAD,
                        storage_key,
                        &devices_snapshot,
                    );
                }
                DaemonResponse::Ack
            }
            DaemonRequest::GetPeerSafetyNumber { peer_id } => {
                match service.state().get_peer_safety_number(&peer_id) {
                    Ok(sn) => DaemonResponse::PeerSafetyNumber(sn),
                    Err(err) => {
                        tracing::warn!(error = %err, peer = %peer_id, "failed to compute safety number");
                        Self::err(
                            "safety_number_error",
                            "Couldn't compute the safety number right now. Please try again.",
                        )
                    }
                }
            }
            DaemonRequest::SetPeerVerified { peer_id, verified } => {
                match service.state().set_peer_verified(&peer_id, verified) {
                    Ok(sn) => {
                        self.emit(DaemonEvent::PeerVerificationChanged { peer_id, verified });
                        DaemonResponse::PeerSafetyNumber(sn)
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, peer = %peer_id, "failed to update peer verification");
                        Self::err(
                            "verification_error",
                            "Couldn't update verification status right now. Please try again.",
                        )
                    }
                }
            }
            DaemonRequest::Ping
            | DaemonRequest::GetStatus
            | DaemonRequest::Shutdown
            | DaemonRequest::GetLockStatus
            | DaemonRequest::EnablePasscode { .. }
            | DaemonRequest::ChangePasscode { .. }
            | DaemonRequest::DisablePasscode { .. }
            | DaemonRequest::SetAutoLockMinutes { .. }
            | DaemonRequest::LockApp
            | DaemonRequest::UnlockApp { .. }
            | DaemonRequest::TouchActivity => unreachable!("handled in dispatch()"),
        }
    }
}

impl DaemonBackend for P2pDaemonBackend {
    fn handle_request(&self, request: DaemonRequest) -> BackendFuture<'_, DaemonResponse> {
        Box::pin(async move { self.dispatch(request).await })
    }

    fn status(&self) -> DaemonStatus {
        self.last_status.lock().clone()
    }

    fn busy_reason(&self) -> Option<String> {
        if self.video.is_sharing() {
            return Some("Screen sharing is active".to_owned());
        }
        if let Some(ref v) = self.runtime.lock().voice {
            if v.screen_sharing {
                return Some("Screen sharing is active".to_owned());
            }
            return Some("You are in a voice call".to_owned());
        }
        if self.active_transfers.load(Ordering::SeqCst) > 0 {
            return Some("File transfers are in progress".to_owned());
        }
        None
    }

    fn set_loopback_ws(&self, url: String, token: String) {
        let mut rt = self.runtime.lock();
        rt.loopback_ws_url = Some(url);
        rt.loopback_ws_token = Some(token);
    }

    fn set_loopback_ws_handle(&self, handle: LoopbackWsHandle) {
        self.video.set_loopback_ws_handle(handle.clone());
        let mut rt = self.runtime.lock();
        rt.loopback_ws_url = Some(handle.url().to_owned());
        rt.loopback_ws_token = Some(handle.token().to_owned());
        rt.loopback_ws_handle = Some(handle);
    }

    fn check_auto_lock(&self) -> BackendFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.check_idle_lock().await;
        })
    }

    fn shutdown(&self) -> BackendFuture<'_, ()> {
        Box::pin(async move {
            let taken = self.session.write().await.take();
            self.video.clear_viewer_watch();
            let media = self.video.detach_media_transport();
            self.video.shutdown();
            if let Some(transport) = media {
                let _ = transport.shutdown().await;
            }
            if let Some(mut unlocked) = taken {
                unlocked.voice.set_outbound_datagram_sink(None);
                unlocked.voice.set_device_change_sink(None);
                unlocked.voice.shutdown();
                if let Some(handle) = unlocked.media_pump.take() {
                    handle.abort();
                    let _ = handle.await;
                }
                if let Some(handle) = unlocked.event_forwarder.take() {
                    handle.abort();
                    let _ = handle.await;
                }
                let _ = unlocked.service.shutdown().await;
                if let Err(err) = unlocked
                    .service
                    .state()
                    .maintenance_checkpoint_with_truncate(true)
                {
                    tracing::warn!(error = %err, "clean shutdown WAL truncate checkpoint failed");
                }
            }
            *self.last_status.lock() = sanitized_locked_status(self.started_at);
        })
    }
}

fn sync_media_security_for_group(
    service: &TruongP2pService,
    video: &VideoSessionManager,
    group_id: &GroupId,
) {
    let active_members: Vec<PeerId> = service
        .list_members(group_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|m| !m.revoked)
        .map(|m| m.peer_id)
        .collect();
    match service.state().current_epoch_key(group_id) {
        Ok(Some((epoch_id, epoch_key))) => {
            video.sync_group_media_security(
                group_id,
                epoch_id.value() as u32,
                *epoch_key.as_bytes(),
                active_members,
            );
        }
        Ok(None) => {
            tracing::warn!(group = %group_id, "no epoch key found for group; failing closed on media security");
            video.clear_media_security();
        }
        Err(err) => {
            tracing::warn!(group = %group_id, error = %err, "failed to load group epoch key; failing closed on media security");
            video.clear_media_security();
        }
    }
}

fn zeroize_string(secret: String) {
    let mut bytes = secret.into_bytes();
    zeroize_bytes(&mut bytes);
}

/// Everyone in a voice channel: this peer when it is there, plus the peers heard over gossip
/// (which never carries this peer's own entry back).
fn voice_channel_snapshot(
    rt: &RuntimeState,
    service: &TruongP2pService,
    group_id: &GroupId,
    channel_id: &ChannelId,
) -> VoicePresenceSnapshot {
    let my_peer = service.identity_summary().peer_id;
    let local = rt
        .voice
        .as_ref()
        .filter(|v| &v.group_id == group_id && &v.channel_id == channel_id)
        .map(|v| v.roster_entry(my_peer.clone()));
    let joined = local.is_some();
    let participants: Vec<VoiceRosterEntry> = local
        .into_iter()
        .chain(
            service
                .ephemeral()
                .active_voice_roster(group_id)
                .into_iter()
                .filter(|e| &e.channel_id == channel_id && e.peer_id != my_peer),
        )
        .collect();
    let active_screen_sharer = participants
        .iter()
        .find(|p| p.screen_sharing)
        .map(|p| p.peer_id.clone());
    VoicePresenceSnapshot {
        group_id: group_id.clone(),
        channel_id: channel_id.clone(),
        participants,
        active_screen_sharer,
        loopback_ws_url: rt.loopback_ws_url.clone().filter(|_| joined),
        loopback_ws_token: rt.loopback_ws_token.clone().filter(|_| joined),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_media_pump(
    transport: Arc<IrohMediaTransport>,
    mut media_rx: Option<tokio_mpsc::UnboundedReceiver<ReceivedMediaEvent>>,
    mut out_voice_rx: tokio_mpsc::UnboundedReceiver<VoiceDatagramPacket>,
    mut dev_chg_rx: Option<tokio_mpsc::UnboundedReceiver<Vec<AudioDeviceInfo>>>,
    service: Arc<TruongP2pService>,
    voice: Arc<VoiceController>,
    video: Arc<VideoSessionManager>,
    runtime: Arc<Mutex<RuntimeState>>,
    events: broadcast::Sender<DaemonEvent>,
    my_peer: PeerId,
) {
    let mut levels_tick = tokio::time::interval(Duration::from_millis(120));
    levels_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            outbound = out_voice_rx.recv() => {
                let Some(pkt) = outbound else {
                    break;
                };
                let room = {
                    let rt = runtime.lock();
                    rt.voice.as_ref().map(|v| (v.group_id.clone(), v.channel_id.clone()))
                };
                let Some((group_id, channel_id)) = room else {
                    continue;
                };
                let targets: Vec<PeerId> = service
                    .ephemeral()
                    .active_voice_roster(&group_id)
                    .into_iter()
                    .filter(|e| e.channel_id == channel_id && e.peer_id != my_peer)
                    .map(|e| e.peer_id)
                    .collect();
                for target in targets {
                    if let Err(truongchat_media_transport::MediaTransportError::PeerNotConnected(_)) =
                        transport.send_voice_datagram(&target, &pkt).await
                        && let Some(addr) = service.known_peer_addr(&group_id, &target)
                        && transport.connect_peer(addr).await.is_ok()
                    {
                        let _ = transport.send_voice_datagram(&target, &pkt).await;
                    }
                }
            }
            inbound = async {
                match media_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(evt) = inbound else {
                    media_rx = None;
                    continue;
                };
                match evt {
                    ReceivedMediaEvent::VoiceDatagram { from, packet } => {
                        let room = {
                            let rt = runtime.lock();
                            rt.voice
                                .as_ref()
                                .map(|v| (v.group_id.clone(), v.channel_id.clone()))
                        };
                        if let Some((group_id, channel_id)) = room
                            && service
                                .ephemeral()
                                .active_voice_roster(&group_id)
                                .iter()
                                .any(|e| e.channel_id == channel_id && e.peer_id == from)
                        {
                            voice.add_peer(from.clone(), derive_local_ssrc(&from));
                            voice.push_inbound_datagram(packet);
                        }
                    }
                    ReceivedMediaEvent::ControlMessage { from, message } => {
                        match message {
                            MediaControlMessage::SubscribeTrack { viewer_caps, .. } => {
                                if let Some(upstream_peer) = video
                                    .register_remote_viewer_with_relay_pli(
                                        from,
                                        viewer_caps,
                                        &events,
                                    )
                                    .1
                                {
                                    let _ = transport
                                        .send_control_message(
                                            &upstream_peer,
                                            &MediaControlMessage::PliKeyframeRequest {
                                                gop_id: 0,
                                                rung: StreamQualityRung::Primary4k60,
                                                requester: my_peer.clone(),
                                            },
                                        )
                                        .await;
                                }
                            }
                            MediaControlMessage::UnsubscribeTrack { .. } => {
                                video.unregister_remote_viewer(&from, &events);
                            }
                            MediaControlMessage::PliKeyframeRequest { gop_id, rung, .. } => {
                                if video.is_active_remote_viewer(&from)
                                    && let Some(upstream_peer) = video.request_keyframe_or_upstream()
                                {
                                    let _ = transport
                                        .send_control_message(
                                            &upstream_peer,
                                            &MediaControlMessage::PliKeyframeRequest {
                                                gop_id,
                                                rung,
                                                requester: my_peer.clone(),
                                            },
                                        )
                                        .await;
                                }
                            }
                            MediaControlMessage::TelemetryHeartbeat(telemetry) => {
                                if telemetry.peer_id == from {
                                    video.update_viewer_telemetry(telemetry, &events);
                                }
                            }
                            MediaControlMessage::TreeAssignment(tree) => {
                                let _ = events.send(DaemonEvent::RelayTreeUpdated(tree));
                            }
                            MediaControlMessage::ActiveSpeaker { .. } => {}
                        }
                    }
                    ReceivedMediaEvent::VideoFrame { from, frame } => {
                        let relay_children =
                            video.forward_remote_video_frame_with_relay(&from, &frame);
                        if !relay_children.is_empty() {
                            let ttl = transport.gop_ttl();
                            for child in relay_children {
                                if let Err(err) = transport
                                    .send_video_frame_with_ttl(&child, &frame, ttl, None)
                                    .await
                                {
                                    tracing::debug!(
                                        child = %child,
                                        error = %err,
                                        "multi-hop relay frame forward skipped"
                                    );
                                }
                            }
                        }
                    }
                    ReceivedMediaEvent::VideoGopHeader { .. }
                    | ReceivedMediaEvent::VideoGopReset { .. }
                    | ReceivedMediaEvent::ScreenShareAudio { .. } => {}
                }
            }
            changed_devices = async {
                match dev_chg_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(devices) = changed_devices else {
                    dev_chg_rx = None;
                    continue;
                };
                let _ = events.send(DaemonEvent::AudioDeviceChanged(devices));
            }
            _ = levels_tick.tick() => {
                let in_voice = runtime.lock().voice.is_some();
                if in_voice {
                    let levels = voice.speaking_levels();
                    if !levels.is_empty() {
                        let _ = events.send(DaemonEvent::AudioLevels(levels));
                    }
                }
            }
        }
    }
}

fn derive_local_ssrc(peer_id: &PeerId) -> u32 {
    let digest = blake3::hash(peer_id.as_str().as_bytes());
    let b = digest.as_bytes();
    u32::from_le_bytes([b[0], b[1], b[2], b[3]]).max(1)
}

fn pairing_challenge_bytes(code: &str, expires_at_ms: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(PAIRING_CHALLENGE_PREFIX.len() + code.len() + 8);
    out.extend_from_slice(PAIRING_CHALLENGE_PREFIX);
    out.extend_from_slice(code.as_bytes());
    out.extend_from_slice(&expires_at_ms.to_le_bytes());
    out
}

fn is_transient_store_lock_error(err: &NetP2pError) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("database already open") || lower.contains("cannot acquire lock")
}

fn sanitized_locked_status(started_at: Instant) -> DaemonStatus {
    DaemonStatus {
        running: true,
        protocol_version: PROTOCOL_VERSION,
        peer_id: PeerId(String::new()),
        device_id: DeviceId::from(""),
        health: ConnectionHealth::Offline,
        connected_peers: 0,
        active_groups: 0,
        uptime_secs: started_at.elapsed().as_secs(),
        relay_url: None,
    }
}

fn atomic_write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = truongchat_ipc::replace_file_atomic(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn load_encrypted_json<T: serde::de::DeserializeOwned + serde::Serialize>(
    data_dir: Option<&Path>,
    filename: &str,
    aad: &[u8],
    storage_key: &StorageKey,
) -> Option<T> {
    let dir = data_dir?;
    let path = dir.join(filename);
    let raw = std::fs::read(&path).ok()?;
    if StorageKey::is_encrypted_at_rest(&raw) {
        let plain = storage_key.decrypt_at_rest(aad, &raw).ok()?;
        serde_json::from_slice(&plain).ok()
    } else {
        // Auto-upgrade legacy plaintext JSON file in place on first encrypted load.
        let parsed: T = serde_json::from_slice(&raw).ok()?;
        save_encrypted_json(dir, filename, aad, storage_key, &parsed);
        Some(parsed)
    }
}

fn save_encrypted_json<T: serde::Serialize>(
    data_dir: &Path,
    filename: &str,
    aad: &[u8],
    storage_key: &StorageKey,
    value: &T,
) {
    let path = data_dir.join(filename);
    let json = match serde_json::to_vec_pretty(value) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(error = %err, file = filename, "failed to serialize encrypted daemon file");
            return;
        }
    };
    let ciphertext = match storage_key.encrypt_at_rest(aad, &json) {
        Ok(ct) => ct,
        Err(err) => {
            tracing::warn!(error = %err, file = filename, "failed to encrypt daemon file");
            return;
        }
    };
    if let Err(err) = atomic_write_private(&path, &ciphertext) {
        tracing::warn!(error = %err, path = %path.display(), "failed to write encrypted daemon file");
    }
}

fn default_profile() -> UserProfile {
    UserProfile {
        display_name: crate::friendly_default_display_name(),
        status: UserStatus::Online,
        status_text: None,
        avatar_blob: None,
        banner_blob: None,
        group_nicknames: BTreeMap::new(),
    }
}

fn load_profile_encrypted(
    data_dir: Option<&Path>,
    storage_key: &StorageKey,
) -> Option<UserProfile> {
    let mut profile: UserProfile =
        load_encrypted_json(data_dir, PROFILE_FILE, PROFILE_AAD, storage_key)?;
    if profile.display_name.trim().is_empty() {
        profile.display_name = crate::friendly_default_display_name();
    }
    Some(profile)
}

fn save_profile_encrypted(data_dir: &Path, storage_key: &StorageKey, profile: &UserProfile) {
    save_encrypted_json(data_dir, PROFILE_FILE, PROFILE_AAD, storage_key, profile);
}

fn load_or_create_fallback_identity(data_dir: Option<&Path>) -> Result<LocalIdentity, DaemonError> {
    let Some(dir) = data_dir else {
        let mem = MemorySecretStore::new();
        return Ok(LocalIdentity::load_or_create(&mem, "fallback")?);
    };
    let path = dir.join(FALLBACK_KEY_FILE);
    let mem = MemorySecretStore::new();
    if let Ok(raw) = std::fs::read(&path) {
        mem.set(
            truongchat_state_crdt::DEFAULT_KEYRING_SERVICE,
            "fallback",
            &raw,
        )?;
        if let Ok(id) = LocalIdentity::load_or_create(&mem, "fallback") {
            return Ok(id);
        }
    }
    let id = LocalIdentity::load_or_create(&mem, "fallback")?;
    if let Ok(Some(bytes)) = mem.get(truongchat_state_crdt::DEFAULT_KEYRING_SERVICE, "fallback") {
        let _ = std::fs::write(&path, &bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(id)
}
