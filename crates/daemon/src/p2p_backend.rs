//! Real P2P + CRDT + SQLite WAL/FTS5 [`DaemonBackend`] powered by [`TruongP2pService`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use truongchat_net_p2p::{BlobStoreConfig, NetP2pError, P2pConfig, TruongP2pService};
use truongchat_protocol::{
    BlobHash, BlobTransferDirection, BlobTransferProgress, BlobTransferState, ChannelId,
    ChannelKind, DaemonEvent, DaemonRequest, DaemonResponse, DaemonStatus, DevicePairingChallenge,
    DeviceRecord, GroupId, LocalIdentitySummary, MAX_ATTACHMENTS_PER_MESSAGE, MAX_EMOTE_NAME_LEN,
    MAX_GROUP_MEMBERS, MAX_LINK_PREVIEW_THUMB_BYTES, MAX_MESSAGE_BYTES, PROTOCOL_VERSION, PeerId,
    SoundboardClip, StorageQuotaConfig, UserProfile, UserStatus, VoiceConfig,
    VoicePresenceSnapshot, VoiceRosterEntry,
};
use truongchat_state_crdt::{
    KeyringSecretStore, LocalIdentity, MemorySecretStore, SecretStore, StateCrdtError, StateStore,
    now_ms,
};

use crate::DaemonError;
use crate::backend::{BackendFuture, DaemonBackend};

const PROFILE_FILE: &str = "profile.json";
const FALLBACK_KEY_FILE: &str = "identity_seed.bin";
const DEFAULT_SECRET_ACCOUNT: &str = "default";
const MAX_MESSAGES_PAGE: u32 = 200;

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
}

impl std::fmt::Debug for P2pBackendOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("P2pBackendOptions")
            .field("data_dir", &self.data_dir)
            .field("secret_account", &self.secret_account)
            .field("use_relays", &self.use_relays)
            .finish_non_exhaustive()
    }
}

impl P2pBackendOptions {
    /// Production persistent configuration rooted at `data_dir` with OS keychain identity storage,
    /// SQLite WAL/FTS5, on-disk `iroh-blobs` `FsStore`, and n0 relays enabled.
    pub fn persistent(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            secret_store: Arc::new(KeyringSecretStore::new()),
            secret_account: DEFAULT_SECRET_ACCOUNT.to_owned(),
            use_relays: true,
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
        }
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

#[derive(Default)]
struct RuntimeState {
    voice: Option<ActiveVoiceState>,
    voice_config: VoiceConfig,
    peer_volumes: BTreeMap<PeerId, f32>,
    ptt_active: bool,
    soundboard_clips: BTreeMap<GroupId, Vec<SoundboardClip>>,
    storage_quotas: BTreeMap<GroupId, StorageQuotaConfig>,
    loopback_ws_url: Option<String>,
    loopback_ws_token: Option<String>,
    local_device: Option<DeviceRecord>,
}

/// Production [`DaemonBackend`] backed by [`TruongP2pService`] (`iroh` QUIC + `iroh-gossip` +
/// `iroh-blobs`) and [`StateStore`] (Loro CRDT shards + SQLite WAL/FTS5).
pub struct P2pDaemonBackend {
    service: Arc<TruongP2pService>,
    data_dir: Option<PathBuf>,
    secret_store: Arc<dyn SecretStore>,
    secret_account: String,
    runtime: Mutex<RuntimeState>,
    active_transfers: AtomicUsize,
    events: broadcast::Sender<DaemonEvent>,
    shutdown_tx: watch::Sender<bool>,
    event_forwarder: Mutex<Option<JoinHandle<()>>>,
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
    pub async fn start(
        options: P2pBackendOptions,
        events: broadcast::Sender<DaemonEvent>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Result<Self, DaemonError> {
        if let Some(ref dir) = options.data_dir {
            std::fs::create_dir_all(dir)?;
        }

        let identity = match LocalIdentity::load_or_create(
            options.secret_store.as_ref(),
            &options.secret_account,
        ) {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "secret store unavailable; falling back to local identity file"
                );
                load_or_create_fallback_identity(options.data_dir.as_deref())?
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

        let profile = load_profile(options.data_dir.as_deref()).unwrap_or_else(default_profile);

        let (state_store, blob_store) = match &options.data_dir {
            Some(dir) => (
                StateStore::open(dir, identity.peer_id())?,
                BlobStoreConfig::Disk(dir.join("blobs")),
            ),
            None => (
                StateStore::open_in_memory(identity.peer_id())?,
                BlobStoreConfig::Memory,
            ),
        };

        let p2p_config = P2pConfig {
            use_relays: options.use_relays,
            blob_store,
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
        };

        let service = Arc::new(
            TruongP2pService::start(identity, profile, Arc::new(state_store), p2p_config).await?,
        );

        let mut svc_rx = service.subscribe_events();
        let ipc_tx = events.clone();
        let forwarder = tokio::spawn(async move {
            loop {
                match svc_rx.recv().await {
                    Ok(evt) => {
                        let _ = ipc_tx.send(evt);
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::warn!(skipped, "P2P->IPC event forwarder lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Ok(Self {
            service,
            data_dir: options.data_dir,
            secret_store: options.secret_store,
            secret_account: options.secret_account,
            runtime: Mutex::new(RuntimeState {
                voice: None,
                voice_config: VoiceConfig::default(),
                peer_volumes: BTreeMap::new(),
                ptt_active: false,
                soundboard_clips: BTreeMap::new(),
                storage_quotas: BTreeMap::new(),
                loopback_ws_url: None,
                loopback_ws_token: None,
                local_device,
            }),
            active_transfers: AtomicUsize::new(0),
            events,
            shutdown_tx,
            event_forwarder: Mutex::new(Some(forwarder)),
        })
    }

    /// Exposes the underlying [`TruongP2pService`] for diagnostics and multi-node tests.
    pub fn service(&self) -> &TruongP2pService {
        &self.service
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
        let code = match &err {
            NetP2pError::NotFound(_) => "not_found",
            NetP2pError::InviteRejected(_) => "invalid_ticket",
            NetP2pError::RevokedPeer(_) => "revoked_peer",
            NetP2pError::VersionSkew { .. } => "version_skew",
            NetP2pError::FrameTooLarge { .. } => "frame_too_large",
            NetP2pError::Blob(_) => "blob_error",
            NetP2pError::State(StateCrdtError::MemberLimitExceeded { .. }) => "group_full",
            NetP2pError::State(StateCrdtError::Unauthorized(_)) => "forbidden",
            NetP2pError::State(StateCrdtError::ExpiredTicket) => "ticket_expired",
            NetP2pError::State(StateCrdtError::MediaGuard(_)) => "media_rejected",
            NetP2pError::State(StateCrdtError::InvalidArgument(_)) => "invalid_argument",
            NetP2pError::State(StateCrdtError::NotFound(_)) => "not_found",
            _ => "p2p_error",
        };
        Self::err(code, err.to_string())
    }

    fn identity_summary(&self) -> LocalIdentitySummary {
        let mut summary = self.service.identity_summary();
        if summary.devices.is_empty()
            && let Some(device) = self.runtime.lock().local_device.clone()
        {
            summary.devices.push(device);
        }
        summary
    }

    fn build_local_voice_snapshot(&self, group_id: &GroupId) -> Option<VoicePresenceSnapshot> {
        let rt = self.runtime.lock();
        let v = rt.voice.as_ref()?;
        if &v.group_id != group_id {
            return None;
        }
        let my_peer = self.service.identity_summary().peer_id;
        let local_entry = VoiceRosterEntry {
            peer_id: my_peer.clone(),
            channel_id: v.channel_id.clone(),
            muted: v.muted,
            deafened: v.deafened,
            speaking: false,
            screen_sharing: v.screen_sharing,
            screen_fps: v.screen_fps,
            screen_resolution: v.screen_resolution.clone(),
            joined_at_ms: v.joined_at_ms,
        };
        let mut participants = vec![local_entry];
        for remote in self.service.ephemeral().active_voice_roster(group_id) {
            if remote.channel_id == v.channel_id && remote.peer_id != my_peer {
                participants.push(remote);
            }
        }
        let active_screen_sharer = participants
            .iter()
            .find(|p| p.screen_sharing)
            .map(|p| p.peer_id.clone());
        Some(VoicePresenceSnapshot {
            group_id: v.group_id.clone(),
            channel_id: v.channel_id.clone(),
            participants,
            active_screen_sharer,
            loopback_ws_url: rt.loopback_ws_url.clone(),
            loopback_ws_token: rt.loopback_ws_token.clone(),
        })
    }

    async fn dispatch(&self, request: DaemonRequest) -> DaemonResponse {
        match request {
            DaemonRequest::Ping => DaemonResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                timestamp_ms: now_ms(),
            },
            DaemonRequest::GetStatus => DaemonResponse::Status(self.status()),
            DaemonRequest::GetIdentity => DaemonResponse::Identity(self.identity_summary()),
            DaemonRequest::UpdateProfile { profile } => {
                self.service.update_profile(profile.clone());
                if let Some(ref dir) = self.data_dir {
                    save_profile(dir, &profile);
                }
                let peer_id = self.service.identity_summary().peer_id;
                if let Ok(groups) = self.service.list_groups() {
                    for g in groups {
                        let _ = self
                            .service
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
                DaemonResponse::Identity(self.identity_summary())
            }
            DaemonRequest::ExportRecoveryBundle { passphrase } => {
                if passphrase.trim().is_empty() {
                    return Self::err("invalid_passphrase", "Recovery passphrase cannot be empty");
                }
                match self.service.export_recovery_bundle(&passphrase) {
                    Ok(bundle) => DaemonResponse::RecoveryBundle(bundle),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::ImportRecoveryBundle { bundle, passphrase } => {
                if passphrase.trim().is_empty() {
                    return Self::err("invalid_passphrase", "Recovery passphrase cannot be empty");
                }
                let current_device_id = self.service.identity_summary().device_id;
                let recovered = match LocalIdentity::import_recovery_bundle(
                    &bundle,
                    &passphrase,
                    current_device_id,
                ) {
                    Ok(id) => id,
                    Err(err) => return Self::err("invalid_recovery_bundle", err.to_string()),
                };
                if let Err(err) =
                    recovered.persist(self.secret_store.as_ref(), &self.secret_account)
                {
                    tracing::warn!(error = %err, "failed to persist recovered identity to secret store");
                }
                let mut summary = self.identity_summary();
                summary.peer_id = recovered.peer_id();
                summary.x25519_pubkey = recovered.x25519_pubkey();
                DaemonResponse::Identity(summary)
            }
            DaemonRequest::ListGroups => match self.service.list_groups() {
                Ok(groups) => DaemonResponse::Groups(groups),
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::CreateGroup { name, description } => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Self::err("invalid_name", "Group name cannot be empty");
                }
                let summary = match self
                    .service
                    .create_group(trimmed.to_owned(), description)
                    .await
                {
                    Ok(s) => s,
                    Err(err) => return Self::map_p2p_err(err),
                };
                // Provision a default voice channel alongside #general so voice/4K60 stage works out of the box.
                if let Err(err) = self
                    .service
                    .create_channel(
                        &summary.id,
                        "Lounge".to_owned(),
                        ChannelKind::Voice,
                        Some("Voice & 4K60 screen share".to_owned()),
                    )
                    .await
                {
                    tracing::warn!(group = %summary.id, error = %err, "failed to create default voice channel");
                }
                tokio::task::yield_now().await;
                self.emit(DaemonEvent::StatusChanged(self.status()));
                DaemonResponse::GroupCreated(summary)
            }
            DaemonRequest::JoinGroupByTicket { ticket } => {
                match self.service.join_group_by_ticket(&ticket).await {
                    Ok(summary) => {
                        self.emit(DaemonEvent::StatusChanged(self.status()));
                        DaemonResponse::GroupCreated(summary)
                    }
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::CreateInviteTicket { group_id, ttl_secs } => {
                if let Ok(members) = self.service.list_members(&group_id) {
                    let active = members.iter().filter(|m| !m.revoked).count();
                    if active >= MAX_GROUP_MEMBERS {
                        return Self::err(
                            "group_full",
                            format!("Group has reached the {MAX_GROUP_MEMBERS}-member cap"),
                        );
                    }
                }
                let ttl = ttl_secs.clamp(60, 7 * 24 * 3600);
                match self.service.create_invite_ticket(&group_id, ttl) {
                    Ok((ticket, expires_at_ms)) => DaemonResponse::InviteTicket {
                        ticket,
                        expires_at_ms,
                    },
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::LeaveGroup { group_id } => {
                let left_voice = {
                    let mut rt = self.runtime.lock();
                    if rt.voice.as_ref().is_some_and(|v| v.group_id == group_id) {
                        rt.voice.take()
                    } else {
                        None
                    }
                };
                if let Some(v) = left_voice {
                    self.emit(DaemonEvent::VoicePresenceChanged(VoicePresenceSnapshot {
                        group_id: v.group_id,
                        channel_id: v.channel_id,
                        participants: Vec::new(),
                        active_screen_sharer: None,
                        loopback_ws_url: None,
                        loopback_ws_token: None,
                    }));
                }
                match self.service.leave_group(&group_id).await {
                    Ok(()) => {
                        self.emit(DaemonEvent::StatusChanged(self.status()));
                        DaemonResponse::Ack
                    }
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::ListChannels { group_id } => match self.service.list_channels(&group_id)
            {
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
                    return Self::err("invalid_name", "Channel name cannot be empty");
                }
                match self
                    .service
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
            } => match self.service.delete_channel(&group_id, &channel_id).await {
                Ok(()) => DaemonResponse::Ack,
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::ListMembers { group_id } => match self.service.list_members(&group_id) {
                Ok(members) => DaemonResponse::Members(members),
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::SetMemberRole {
                group_id,
                target_peer,
                role,
            } => match self
                .service
                .set_member_role(&group_id, target_peer, role)
                .await
            {
                Ok(()) => DaemonResponse::Ack,
                Err(err) => Self::map_p2p_err(err),
            },
            DaemonRequest::KickMember {
                group_id,
                target_peer,
                reason,
            } => match self
                .service
                .kick_member(&group_id, target_peer.clone(), reason)
                .await
            {
                Ok(()) => {
                    if let Ok(members) = self.service.list_members(&group_id)
                        && let Some(member) = members.into_iter().find(|m| m.peer_id == target_peer)
                    {
                        self.emit(DaemonEvent::MemberUpdated {
                            group_id: group_id.clone(),
                            member,
                        });
                    }
                    if let Ok(Some(group)) = self.service.state().db().get_group(&group_id) {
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
                match self
                    .service
                    .get_messages(&group_id, &channel_id, before_timestamp_ms, capped)
                {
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
                match self
                    .service
                    .send_message(
                        group_id,
                        channel_id,
                        content,
                        reply_to,
                        attachments,
                        link_preview,
                    )
                    .await
                {
                    Ok(msg) => DaemonResponse::MessageSent(msg),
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
                match self
                    .service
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
            } => match self
                .service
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
            } => match self
                .service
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
            } => match self
                .service
                .set_pinned_message(&group_id, &channel_id, &message_id, pinned)
                .await
            {
                Ok(()) => {
                    if let Ok(Some(msg)) = self.service.state().db().get_message(&message_id) {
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
                let peer_id = self.service.identity_summary().peer_id;
                let _ = self
                    .service
                    .send_typing(&group_id, &channel_id, is_typing)
                    .await;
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
                match self.service.search_messages(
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
            } => {
                let path = Path::new(&file_path);
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("attachment")
                    .to_owned();
                let group_id = GroupId::new("local");
                self.active_transfers.fetch_add(1, Ordering::SeqCst);
                let res = self.service.upload_blob(&group_id, path, &mime_type).await;
                self.active_transfers.fetch_sub(1, Ordering::SeqCst);
                match res {
                    Ok(meta) => {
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
                let dest = Path::new(&destination_path);
                let filename = dest
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("download.bin")
                    .to_owned();
                let cache_entry = self
                    .service
                    .state()
                    .db()
                    .get_blob_cache_entry(&blob_hash)
                    .ok()
                    .flatten();
                let group_id = cache_entry
                    .as_ref()
                    .map(|e| e.group_id.clone())
                    .unwrap_or_else(|| GroupId::new("local"));
                let size_hint = cache_entry.map(|e| e.size_bytes).unwrap_or(0);
                let seeders = self.service.node().blobs().seeders_for(&blob_hash);
                self.active_transfers.fetch_add(1, Ordering::SeqCst);
                let res = self
                    .service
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
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::ListCustomEmotes { group_id } => {
                match self.service.list_custom_emotes(&group_id) {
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
                if trimmed.is_empty() || trimmed.len() > MAX_EMOTE_NAME_LEN {
                    return Self::err(
                        "invalid_emote_name",
                        format!("Emote name must be 1..={MAX_EMOTE_NAME_LEN} characters"),
                    );
                }
                if let Err(err) = self.service.add_custom_emote(
                    group_id.clone(),
                    trimmed.to_owned(),
                    blob_hash,
                    animated,
                    mime_type,
                ) {
                    return Self::map_p2p_err(err);
                }
                match self.service.list_custom_emotes(&group_id) {
                    Ok(emotes) => DaemonResponse::CustomEmotes(emotes),
                    Err(err) => Self::map_p2p_err(err),
                }
            }
            DaemonRequest::JoinVoiceChannel {
                group_id,
                channel_id,
            } => {
                let channels = match self.service.list_channels(&group_id) {
                    Ok(c) => c,
                    Err(err) => return Self::map_p2p_err(err),
                };
                if !channels
                    .iter()
                    .any(|c| c.id == channel_id && c.kind == ChannelKind::Voice)
                {
                    return Self::err("channel_not_found", "Voice channel not found");
                }
                {
                    let mut rt = self.runtime.lock();
                    rt.voice = Some(ActiveVoiceState {
                        group_id: group_id.clone(),
                        channel_id,
                        muted: false,
                        deafened: false,
                        screen_sharing: false,
                        screen_fps: None,
                        screen_resolution: None,
                        joined_at_ms: now_ms(),
                    });
                }
                let snap = self
                    .build_local_voice_snapshot(&group_id)
                    .expect("voice state just set");
                self.emit(DaemonEvent::VoicePresenceChanged(snap.clone()));
                DaemonResponse::VoiceJoined(snap)
            }
            DaemonRequest::LeaveVoiceChannel => {
                let prev = self.runtime.lock().voice.take();
                if let Some(v) = prev {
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
                if let Some(snap) = self.build_local_voice_snapshot(&group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::GetVoicePresence { group_id } => {
                let mut by_channel: BTreeMap<ChannelId, VoicePresenceSnapshot> = BTreeMap::new();
                if let Some(local) = self.build_local_voice_snapshot(&group_id) {
                    by_channel.insert(local.channel_id.clone(), local);
                }
                for entry in self.service.ephemeral().active_voice_roster(&group_id) {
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
                target_id: _,
                fps,
                max_bitrate_kbps: _,
                capture_audio: _,
            } => {
                let group_id = {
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
                    v.group_id.clone()
                };
                if let Some(snap) = self.build_local_voice_snapshot(&group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::StopScreenShare => {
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
                if let Some(snap) = self.build_local_voice_snapshot(&group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::Shutdown => {
                let _ = self.shutdown_tx.send(true);
                DaemonResponse::Ack
            }
            DaemonRequest::ListAudioDevices => DaemonResponse::AudioDevices(Vec::new()),
            DaemonRequest::GetVoiceConfig => {
                DaemonResponse::VoiceConfig(self.runtime.lock().voice_config.clone())
            }
            DaemonRequest::UpdateVoiceConfig(config) => {
                self.runtime.lock().voice_config = config.clone();
                DaemonResponse::VoiceConfig(config)
            }
            DaemonRequest::SetPeerVolume { peer_id, volume } => {
                self.runtime
                    .lock()
                    .peer_volumes
                    .insert(peer_id, volume.clamp(0.0, 2.0));
                DaemonResponse::Ack
            }
            DaemonRequest::SetPttActive(active) => {
                self.runtime.lock().ptt_active = active;
                DaemonResponse::Ack
            }
            DaemonRequest::ListCaptureSources => DaemonResponse::CaptureSources(Vec::new()),
            DaemonRequest::StartScreenShareWithConfig {
                group_id,
                channel_id,
                config,
            } => {
                {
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
                }
                if let Some(snap) = self.build_local_voice_snapshot(&group_id) {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::WatchStream { .. } | DaemonRequest::StopWatchingStream => {
                DaemonResponse::Ack
            }
            DaemonRequest::GetStreamStats => DaemonResponse::StreamStats(None),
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
                let played_by = self.service.identity_summary().peer_id;
                self.emit(DaemonEvent::SoundboardPlayed {
                    group_id,
                    clip_id,
                    played_by,
                });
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
                    return Self::err("invalid_name", "Soundboard clip name cannot be empty");
                }
                let hash = blake3::hash(file_path.as_bytes());
                let clip = SoundboardClip {
                    id: uuid::Uuid::now_v7().to_string(),
                    group_id: group_id.clone(),
                    name: trimmed.to_owned(),
                    blob_hash: BlobHash::from_bytes(*hash.as_bytes()),
                    duration_ms: 0,
                    volume: 1.0,
                    is_join_sound,
                };
                let mut rt = self.runtime.lock();
                let clips = rt.soundboard_clips.entry(group_id).or_default();
                clips.push(clip);
                DaemonResponse::SoundboardClips(clips.clone())
            }
            DaemonRequest::GetStorageQuota { group_id } => {
                let quota = self
                    .runtime
                    .lock()
                    .storage_quotas
                    .get(&group_id)
                    .cloned()
                    .unwrap_or_default();
                DaemonResponse::StorageQuota(quota)
            }
            DaemonRequest::UpdateStorageQuota {
                group_id,
                max_cache_bytes,
                max_blob_age_days,
            } => {
                let mut rt = self.runtime.lock();
                let entry = rt.storage_quotas.entry(group_id).or_default();
                entry.max_cache_bytes = max_cache_bytes;
                entry.max_blob_age_days = max_blob_age_days;
                DaemonResponse::StorageQuota(entry.clone())
            }
            DaemonRequest::ClearGroupBlobCache { group_id } => {
                let mut rt = self.runtime.lock();
                if let Some(entry) = rt.storage_quotas.get_mut(&group_id) {
                    entry.used_cache_bytes = entry.pinned_bytes;
                }
                DaemonResponse::Ack
            }
            DaemonRequest::GenerateLinkPreview { .. } => DaemonResponse::LinkPreview(None),
            DaemonRequest::CreateDevicePairingChallenge => {
                use rand::Rng as _;
                let mut raw = [0u8; 4];
                rand::rng().fill_bytes(&mut raw);
                let num = u32::from_le_bytes(raw) % 1_000_000;
                DaemonResponse::DevicePairing(DevicePairingChallenge {
                    code: format!("{num:06}"),
                    device_name: std::env::consts::OS.to_owned(),
                    expires_at_ms: now_ms().saturating_add(5 * 60 * 1000),
                })
            }
            DaemonRequest::CompleteDevicePairing { .. } => DaemonResponse::Ack,
        }
    }
}

impl DaemonBackend for P2pDaemonBackend {
    fn handle_request(&self, request: DaemonRequest) -> BackendFuture<'_, DaemonResponse> {
        Box::pin(async move { self.dispatch(request).await })
    }

    fn status(&self) -> DaemonStatus {
        self.service.status()
    }

    fn busy_reason(&self) -> Option<String> {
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

    fn shutdown(&self) -> BackendFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.service.shutdown().await;
            if let Some(handle) = self.event_forwarder.lock().take() {
                handle.abort();
            }
        })
    }
}

fn default_profile() -> UserProfile {
    let display_name = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "TruongChat User".to_owned());
    UserProfile {
        display_name,
        status: UserStatus::Online,
        status_text: None,
        avatar_blob: None,
        banner_blob: None,
        group_nicknames: BTreeMap::new(),
    }
}

fn load_profile(data_dir: Option<&Path>) -> Option<UserProfile> {
    let path = data_dir?.join(PROFILE_FILE);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_profile(data_dir: &Path, profile: &UserProfile) {
    let path = data_dir.join(PROFILE_FILE);
    if let Ok(json) = serde_json::to_string_pretty(profile) {
        let _ = std::fs::write(path, json);
    }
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
