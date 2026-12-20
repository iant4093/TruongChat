//! Complete local [`DaemonBackend`] implementation powering Phase 1 end-to-end UI + IPC.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use rand::Rng;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};
use truongchat_protocol::{
    AppLockStatus, AttachmentMeta, BlobHash, BlobTransferDirection, BlobTransferProgress,
    BlobTransferState, BootstrapPeer, ChannelId, ChannelKind, ChannelMeta, ChatMessage,
    ConnectionHealth, CustomEmote, DaemonEvent, DaemonRequest, DaemonResponse, DaemonStatus,
    DeviceId, DevicePairingChallenge, DeviceRecord, EpochId, GroupId, GroupSummary,
    IdentityRecoveryBundle, InviteTicket, LocalIdentitySummary, MAX_ATTACHMENTS_PER_MESSAGE,
    MAX_CHANNEL_NAME_LEN, MAX_CHANNELS_PER_GROUP, MAX_EMOTE_NAME_LEN, MAX_EMOTES_PER_GROUP,
    MAX_GROUP_MEMBERS, MAX_GROUP_NAME_LEN, MAX_LINK_PREVIEW_THUMB_BYTES, MAX_MESSAGE_BYTES,
    MAX_SOUNDBOARD_CLIPS_PER_GROUP, MemberRecord, MemberRole, MessageId, PROTOCOL_VERSION, PeerId,
    PeerSafetyNumber, ReactionSummary, ReactionUpdate, ScreenShareConfig, SearchResult,
    SignatureHex, SoundboardClip, StorageQuotaConfig, UserProfile, UserStatus, VideoCodec,
    VoiceConfig, VoicePresenceSnapshot, VoiceRosterEntry, X25519PublicKey,
};
use truongchat_state_crdt::{AppVault, MemorySecretStore, StateCrdtError, compute_safety_number};

use crate::backend::{BackendFuture, DaemonBackend};
use crate::link_preview::{LinkPreviewError, generate_link_preview};
use crate::loopback_ws::LoopbackWsHandle;
use crate::video_session::VideoSessionManager;
use crate::voice_controller::sanitize_voice_config;

const IDENTITY_FILE: &str = "daemon_identity.json";
const PROFILE_FILE: &str = "profile.json";
const MAX_MESSAGES_PAGE: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedIdentity {
    peer_id: PeerId,
    device_id: DeviceId,
    x25519_pubkey: X25519PublicKey,
}

#[derive(Debug, Clone)]
struct GroupState {
    summary: GroupSummary,
    channels: Vec<ChannelMeta>,
    members: Vec<MemberRecord>,
    messages: BTreeMap<ChannelId, Vec<ChatMessage>>,
    emotes: Vec<CustomEmote>,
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

struct LocalState {
    identity: LocalIdentitySummary,
    groups: BTreeMap<GroupId, GroupState>,
    voice: Option<ActiveVoiceState>,
    voice_config: VoiceConfig,
    peer_volumes: BTreeMap<PeerId, f32>,
    ptt_active: bool,
    soundboard_clips: BTreeMap<GroupId, Vec<SoundboardClip>>,
    storage_quotas: BTreeMap<GroupId, StorageQuotaConfig>,
    pending_pairings: BTreeMap<String, u64>,
    active_transfers: usize,
    verified_peers: BTreeMap<PeerId, (String, u64)>,
    loopback_ws_url: Option<String>,
    loopback_ws_token: Option<String>,
    loopback_ws_handle: Option<LoopbackWsHandle>,
}

/// Self-contained in-memory + local-blob [`DaemonBackend`] handling every [`DaemonRequest`].
///
/// Persists only local identity metadata and content-addressed blobs under `data_dir` so restarts
/// preserve the node's peer ID without requiring `net-p2p` or `state-crdt` wiring yet.
pub struct LocalDaemonBackend {
    data_dir: PathBuf,
    started_at: Instant,
    state: Arc<RwLock<LocalState>>,
    vault: Mutex<AppVault>,
    secret_store: MemorySecretStore,
    locked: AtomicBool,
    last_activity_ms: AtomicU64,
    video: VideoSessionManager,
    events: broadcast::Sender<DaemonEvent>,
    shutdown_tx: watch::Sender<bool>,
}

impl LocalDaemonBackend {
    /// Creates a new local backend rooted at `data_dir`.
    pub fn new(
        data_dir: PathBuf,
        events: broadcast::Sender<DaemonEvent>,
        shutdown_tx: watch::Sender<bool>,
    ) -> Self {
        let _ = std::fs::create_dir_all(data_dir.join("blobs"));
        let secret_store = MemorySecretStore::new();
        let mut vault =
            AppVault::open(&data_dir, "local-backend").expect("open local backend vault");
        let start_locked = vault.is_passcode_enabled();
        if !start_locked {
            let _ = vault.load_or_init_transparent(&secret_store);
        }
        let persisted = load_or_create_identity(&data_dir);
        let now_ms = unix_now_ms();
        let profile = load_local_profile(&data_dir).unwrap_or_else(|| UserProfile {
            display_name: default_display_name(),
            status: UserStatus::Online,
            status_text: None,
            avatar_blob: None,
            banner_blob: None,
            group_nicknames: BTreeMap::new(),
        });
        let device = DeviceRecord {
            device_id: persisted.device_id.clone(),
            device_name: std::env::consts::OS.to_string(),
            platform: std::env::consts::OS.to_string(),
            ed25519_pubkey: persisted.peer_id.clone(),
            x25519_pubkey: persisted.x25519_pubkey.clone(),
            added_at_ms: now_ms,
            last_seen_ms: now_ms,
            revoked: false,
            owner_signature: SignatureHex::from_bytes([0u8; 64]),
        };
        let identity = LocalIdentitySummary {
            peer_id: persisted.peer_id,
            device_id: persisted.device_id,
            x25519_pubkey: persisted.x25519_pubkey,
            profile,
            devices: vec![device],
        };

        Self {
            data_dir,
            started_at: Instant::now(),
            state: Arc::new(RwLock::new(LocalState {
                identity,
                groups: BTreeMap::new(),
                voice: None,
                voice_config: VoiceConfig::default(),
                peer_volumes: BTreeMap::new(),
                ptt_active: false,
                soundboard_clips: BTreeMap::new(),
                storage_quotas: BTreeMap::new(),
                pending_pairings: BTreeMap::new(),
                active_transfers: 0,
                verified_peers: BTreeMap::new(),
                loopback_ws_url: None,
                loopback_ws_token: None,
                loopback_ws_handle: None,
            })),
            vault: Mutex::new(vault),
            secret_store,
            locked: AtomicBool::new(start_locked),
            last_activity_ms: AtomicU64::new(now_ms),
            video: VideoSessionManager::new(),
            events,
            shutdown_tx,
        }
    }

    fn emit(&self, event: DaemonEvent) {
        let _ = self.events.send(event);
    }

    fn err(code: &str, message: impl Into<String>) -> DaemonResponse {
        DaemonResponse::Error {
            code: code.to_string(),
            message: message.into(),
        }
    }

    fn build_status(state: &LocalState, started_at: Instant) -> DaemonStatus {
        DaemonStatus {
            running: true,
            protocol_version: PROTOCOL_VERSION,
            peer_id: state.identity.peer_id.clone(),
            device_id: state.identity.device_id.clone(),
            health: ConnectionHealth::Offline,
            connected_peers: 0,
            active_groups: state.groups.len() as u32,
            uptime_secs: started_at.elapsed().as_secs(),
            relay_url: None,
        }
    }

    fn build_voice_snapshot(
        state: &LocalState,
        group_id: &GroupId,
    ) -> Option<VoicePresenceSnapshot> {
        let v = state.voice.as_ref()?;
        if &v.group_id != group_id {
            return None;
        }
        let participant = VoiceRosterEntry {
            peer_id: state.identity.peer_id.clone(),
            channel_id: v.channel_id.clone(),
            muted: v.muted,
            deafened: v.deafened,
            speaking: false,
            screen_sharing: v.screen_sharing,
            screen_fps: v.screen_fps,
            screen_resolution: v.screen_resolution.clone(),
            joined_at_ms: v.joined_at_ms,
        };
        Some(VoicePresenceSnapshot {
            group_id: v.group_id.clone(),
            channel_id: v.channel_id.clone(),
            participants: vec![participant],
            active_screen_sharer: v.screen_sharing.then(|| state.identity.peer_id.clone()),
            loopback_ws_url: state.loopback_ws_url.clone(),
            loopback_ws_token: state.loopback_ws_token.clone(),
        })
    }

    fn map_vault_err(err: StateCrdtError) -> DaemonResponse {
        let msg = err.to_string();
        let code = if msg
            .to_ascii_lowercase()
            .contains("too many failed attempts")
        {
            "passcode_rate_limited"
        } else if matches!(err, StateCrdtError::Unauthorized(_)) {
            "invalid_passcode"
        } else {
            "invalid_passcode_input"
        };
        Self::err(code, msg)
    }

    fn current_lock_status(&self) -> AppLockStatus {
        self.vault
            .lock()
            .status(self.locked.load(Ordering::Relaxed))
    }

    fn handle_sync(&self, request: DaemonRequest) -> DaemonResponse {
        match &request {
            DaemonRequest::Ping
            | DaemonRequest::GetStatus
            | DaemonRequest::Shutdown
            | DaemonRequest::GetLockStatus
            | DaemonRequest::TouchActivity
            | DaemonRequest::UnlockApp { .. } => {}
            _ if self.locked.load(Ordering::Relaxed) => {
                return Self::err(
                    "app_locked",
                    "TruongChat is locked. Enter your passcode to continue.",
                );
            }
            _ => {}
        }
        match request {
            DaemonRequest::Ping => DaemonResponse::Pong {
                protocol_version: PROTOCOL_VERSION,
                timestamp_ms: unix_now_ms(),
            },
            DaemonRequest::GetStatus => DaemonResponse::Status(self.status()),
            DaemonRequest::GetIdentity => {
                let state = self.state.read();
                DaemonResponse::Identity(state.identity.clone())
            }
            DaemonRequest::UpdateProfile { mut profile } => {
                let trimmed = profile.display_name.trim().to_owned();
                if trimmed.is_empty() {
                    return Self::err("invalid_name", "Please enter a display name.");
                }
                profile.display_name = trimmed;
                save_local_profile(&self.data_dir, &profile);
                let (identity, events) = {
                    let mut state = self.state.write();
                    state.identity.profile = profile.clone();
                    let peer_id = state.identity.peer_id.clone();
                    let mut events = Vec::new();
                    for (group_id, group) in &mut state.groups {
                        if let Some(member) =
                            group.members.iter_mut().find(|m| m.peer_id == peer_id)
                        {
                            member.profile = profile.clone();
                            events.push(DaemonEvent::MemberUpdated {
                                group_id: group_id.clone(),
                                member: member.clone(),
                            });
                            events.push(DaemonEvent::PresenceChanged {
                                group_id: group_id.clone(),
                                peer_id: peer_id.clone(),
                                status: profile.status,
                                status_text: profile.status_text.clone(),
                            });
                        }
                    }
                    (state.identity.clone(), events)
                };
                for evt in events {
                    self.emit(evt);
                }
                DaemonResponse::Identity(identity)
            }
            DaemonRequest::ExportRecoveryBundle { passphrase } => {
                if passphrase.trim().is_empty() {
                    let mut bytes = passphrase.into_bytes();
                    truongchat_state_crdt::zeroize_bytes(&mut bytes);
                    return Self::err("invalid_passphrase", "Recovery passphrase cannot be empty");
                }
                let state = self.state.read();
                let mut salt = [0u8; 16];
                let mut nonce = [0u8; 12];
                rand::rng().fill_bytes(&mut salt);
                rand::rng().fill_bytes(&mut nonce);
                let marker = format!("local-dev-bundle:{}", state.identity.peer_id);
                let ciphertext = blake3::keyed_hash(
                    blake3::hash(passphrase.as_bytes()).as_bytes(),
                    marker.as_bytes(),
                )
                .as_bytes()
                .to_vec();
                let mut bytes = passphrase.into_bytes();
                truongchat_state_crdt::zeroize_bytes(&mut bytes);
                DaemonResponse::RecoveryBundle(IdentityRecoveryBundle {
                    version: PROTOCOL_VERSION,
                    peer_id: state.identity.peer_id.clone(),
                    kdf_salt: salt.to_vec(),
                    kdf_m_cost_kib: 64 * 1024,
                    kdf_t_cost: 3,
                    kdf_p_cost: 1,
                    nonce,
                    ciphertext,
                    created_at_ms: unix_now_ms(),
                })
            }
            DaemonRequest::ImportRecoveryBundle { bundle, passphrase } => {
                if passphrase.trim().is_empty() {
                    return Self::err("invalid_passphrase", "Recovery passphrase cannot be empty");
                }
                if bundle.version != PROTOCOL_VERSION {
                    return Self::err(
                        "unsupported_version",
                        format!("Unsupported recovery bundle version {}", bundle.version),
                    );
                }
                let state = self.state.read();
                DaemonResponse::Identity(state.identity.clone())
            }
            DaemonRequest::ListGroups => {
                let state = self.state.read();
                let mut groups: Vec<GroupSummary> =
                    state.groups.values().map(|g| g.summary.clone()).collect();
                groups.sort_by_key(|g| g.created_at_ms);
                DaemonResponse::Groups(groups)
            }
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
                let now = unix_now_ms();
                let group_id = GroupId::generate();
                let text_ch = ChannelMeta {
                    id: ChannelId::generate(),
                    group_id: group_id.clone(),
                    name: "general".into(),
                    topic: Some("General chat".into()),
                    kind: ChannelKind::Text,
                    position: 0,
                    created_at_ms: now,
                    archived: false,
                };
                let voice_ch = ChannelMeta {
                    id: ChannelId::generate(),
                    group_id: group_id.clone(),
                    name: "Lounge".into(),
                    topic: Some("Voice & screen share".into()),
                    kind: ChannelKind::Voice,
                    position: 1,
                    created_at_ms: now,
                    archived: false,
                };
                let summary = GroupSummary {
                    id: group_id.clone(),
                    name: trimmed.to_string(),
                    description,
                    icon_blob: None,
                    current_epoch: EpochId::INITIAL,
                    member_count: 1,
                    unread_count: 0,
                    mention_count: 0,
                    created_at_ms: now,
                };
                let status = {
                    let mut state = self.state.write();
                    let owner = MemberRecord {
                        peer_id: state.identity.peer_id.clone(),
                        x25519_pubkey: state.identity.x25519_pubkey.clone(),
                        role: MemberRole::Owner,
                        profile: state.identity.profile.clone(),
                        joined_at_ms: now,
                        revoked: false,
                        revoked_at_ms: None,
                        devices: state.identity.devices.clone(),
                    };
                    let mut messages = BTreeMap::new();
                    messages.insert(text_ch.id.clone(), Vec::new());
                    state.groups.insert(
                        group_id.clone(),
                        GroupState {
                            summary: summary.clone(),
                            channels: vec![text_ch.clone(), voice_ch.clone()],
                            members: vec![owner],
                            messages,
                            emotes: Vec::new(),
                        },
                    );
                    Self::build_status(&state, self.started_at)
                };
                self.emit(DaemonEvent::GroupUpdated(summary.clone()));
                self.emit(DaemonEvent::ChannelUpdated(text_ch));
                self.emit(DaemonEvent::ChannelUpdated(voice_ch));
                self.emit(DaemonEvent::StatusChanged(status));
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
                let decoded = match InviteTicket::decode_ticket(trimmed) {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::warn!(error = %e, "invalid invite ticket");
                        return Self::err(
                            "invalid_ticket",
                            "That invite code looks invalid. Ask your friend to copy a fresh invite.",
                        );
                    }
                };
                let now = unix_now_ms();
                if decoded.is_expired(now) {
                    return Self::err(
                        "ticket_expired",
                        "This invite has expired. Ask your friend to copy a fresh invite.",
                    );
                }
                let (summary, channels, status) = {
                    let mut state = self.state.write();
                    let self_peer = state.identity.peer_id.clone();
                    let self_x25519 = state.identity.x25519_pubkey.clone();
                    let self_profile = state.identity.profile.clone();
                    let self_devices = state.identity.devices.clone();

                    let entry = state
                        .groups
                        .entry(decoded.group_id.clone())
                        .or_insert_with(|| {
                            let ch = ChannelMeta {
                                id: ChannelId::generate(),
                                group_id: decoded.group_id.clone(),
                                name: "general".into(),
                                topic: Some("General chat".into()),
                                kind: ChannelKind::Text,
                                position: 0,
                                created_at_ms: now,
                                archived: false,
                            };
                            let mut messages = BTreeMap::new();
                            messages.insert(ch.id.clone(), Vec::new());
                            GroupState {
                                summary: GroupSummary {
                                    id: decoded.group_id.clone(),
                                    name: decoded.group_name.clone(),
                                    description: None,
                                    icon_blob: None,
                                    current_epoch: EpochId::INITIAL,
                                    member_count: 0,
                                    unread_count: 0,
                                    mention_count: 0,
                                    created_at_ms: now,
                                },
                                channels: vec![ch],
                                members: Vec::new(),
                                messages,
                                emotes: Vec::new(),
                            }
                        });

                    if !entry
                        .members
                        .iter()
                        .any(|m| m.peer_id == self_peer && !m.revoked)
                    {
                        let active_count = entry.members.iter().filter(|m| !m.revoked).count();
                        if active_count >= MAX_GROUP_MEMBERS {
                            return Self::err(
                                "group_full",
                                format!(
                                    "This group is full ({MAX_GROUP_MEMBERS}/{MAX_GROUP_MEMBERS} members)."
                                ),
                            );
                        }
                        entry.members.push(MemberRecord {
                            peer_id: self_peer,
                            x25519_pubkey: self_x25519,
                            role: MemberRole::Member,
                            profile: self_profile,
                            joined_at_ms: now,
                            revoked: false,
                            revoked_at_ms: None,
                            devices: self_devices,
                        });
                        entry.summary.member_count =
                            entry.members.iter().filter(|m| !m.revoked).count() as u8;
                    }
                    let summary = entry.summary.clone();
                    let channels = entry.channels.clone();
                    let status = Self::build_status(&state, self.started_at);
                    (summary, channels, status)
                };
                self.emit(DaemonEvent::GroupUpdated(summary.clone()));
                for ch in channels {
                    self.emit(DaemonEvent::ChannelUpdated(ch));
                }
                self.emit(DaemonEvent::StatusChanged(status));
                DaemonResponse::GroupCreated(summary)
            }
            DaemonRequest::CreateInviteTicket { group_id, ttl_secs } => {
                let state = self.state.read();
                let Some(group) = state.groups.get(&group_id) else {
                    return Self::err("group_not_found", "Group not found");
                };
                let me = group
                    .members
                    .iter()
                    .find(|m| m.peer_id == state.identity.peer_id && !m.revoked);
                if !me.is_some_and(|m| m.role.can_create_invite()) {
                    return Self::err(
                        "forbidden",
                        "Only admins or owners can create invite tickets",
                    );
                }
                let mut invite_secret = [0u8; 32];
                rand::rng().fill_bytes(&mut invite_secret);
                let expires_at_ms = unix_now_ms().saturating_add(ttl_secs.saturating_mul(1000));
                let ticket = InviteTicket {
                    version: PROTOCOL_VERSION,
                    group_id: group.summary.id.clone(),
                    group_name: group.summary.name.clone(),
                    invite_secret,
                    expires_at_ms,
                    inviter_peer_id: state.identity.peer_id.clone(),
                    admin_sig: SignatureHex::from_bytes([0u8; 64]),
                    bootstrap_peers: vec![BootstrapPeer {
                        peer_id: state.identity.peer_id.clone(),
                        relay_url: None,
                        direct_addrs: Vec::new(),
                    }],
                };
                match ticket.encode_ticket() {
                    Ok(encoded) => DaemonResponse::InviteTicket {
                        ticket: encoded,
                        expires_at_ms,
                    },
                    Err(e) => Self::err("codec_error", e.to_string()),
                }
            }
            DaemonRequest::LeaveGroup { group_id } => {
                let (removed, left_voice, status) = {
                    let mut state = self.state.write();
                    let removed = state.groups.remove(&group_id).is_some();
                    let left_voice = state.voice.as_ref().is_some_and(|v| v.group_id == group_id);
                    if left_voice {
                        state.voice = None;
                    }
                    let status = Self::build_status(&state, self.started_at);
                    (removed, left_voice, status)
                };
                if !removed {
                    return Self::err("group_not_found", "Group not found");
                }
                self.emit(DaemonEvent::GroupRemoved {
                    group_id: group_id.clone(),
                });
                if left_voice {
                    self.video.stop_share();
                    self.emit(DaemonEvent::VoicePresenceChanged(VoicePresenceSnapshot {
                        group_id,
                        channel_id: ChannelId::new(""),
                        participants: Vec::new(),
                        active_screen_sharer: None,
                        loopback_ws_url: None,
                        loopback_ws_token: None,
                    }));
                }
                self.emit(DaemonEvent::StatusChanged(status));
                DaemonResponse::Ack
            }
            DaemonRequest::ListChannels { group_id } => {
                let state = self.state.read();
                let Some(group) = state.groups.get(&group_id) else {
                    return Self::err("group_not_found", "Group not found");
                };
                let mut channels = group.channels.clone();
                channels.sort_by_key(|c| c.position);
                DaemonResponse::Channels(channels)
            }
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
                let channel = {
                    let mut state = self.state.write();
                    let self_peer = state.identity.peer_id.clone();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let allowed = group
                        .members
                        .iter()
                        .find(|m| m.peer_id == self_peer && !m.revoked)
                        .is_some_and(|m| m.role.can_manage_channels());
                    if !allowed {
                        return Self::err(
                            "forbidden",
                            "Insufficient permissions to create channel",
                        );
                    }
                    if group.channels.len() >= MAX_CHANNELS_PER_GROUP {
                        return Self::err(
                            "channel_limit_reached",
                            format!(
                                "This group already has the maximum of {MAX_CHANNELS_PER_GROUP} channels."
                            ),
                        );
                    }
                    let position = group.channels.len() as u32;
                    let ch = ChannelMeta {
                        id: ChannelId::generate(),
                        group_id: group_id.clone(),
                        name: trimmed.to_string(),
                        topic,
                        kind,
                        position,
                        created_at_ms: unix_now_ms(),
                        archived: false,
                    };
                    if kind == ChannelKind::Text {
                        group.messages.insert(ch.id.clone(), Vec::new());
                    }
                    group.channels.push(ch.clone());
                    ch
                };
                self.emit(DaemonEvent::ChannelUpdated(channel.clone()));
                DaemonResponse::ChannelCreated(channel)
            }
            DaemonRequest::DeleteChannel {
                group_id,
                channel_id,
            } => {
                {
                    let mut state = self.state.write();
                    let self_peer = state.identity.peer_id.clone();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let allowed = group
                        .members
                        .iter()
                        .find(|m| m.peer_id == self_peer && !m.revoked)
                        .is_some_and(|m| m.role.can_manage_channels());
                    if !allowed {
                        return Self::err(
                            "forbidden",
                            "Insufficient permissions to delete channel",
                        );
                    }
                    let before = group.channels.len();
                    group.channels.retain(|c| c.id != channel_id);
                    if group.channels.len() == before {
                        return Self::err("channel_not_found", "Channel not found");
                    }
                    group.messages.remove(&channel_id);
                }
                self.emit(DaemonEvent::ChannelRemoved {
                    group_id,
                    channel_id,
                });
                DaemonResponse::Ack
            }
            DaemonRequest::ListMembers { group_id } => {
                let state = self.state.read();
                let Some(group) = state.groups.get(&group_id) else {
                    return Self::err("group_not_found", "Group not found");
                };
                DaemonResponse::Members(group.members.clone())
            }
            DaemonRequest::SetMemberRole {
                group_id,
                target_peer,
                role,
            } => {
                let updated = {
                    let mut state = self.state.write();
                    let self_peer = state.identity.peer_id.clone();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let allowed = group
                        .members
                        .iter()
                        .find(|m| m.peer_id == self_peer && !m.revoked)
                        .is_some_and(|m| m.role.can_manage_roles());
                    if !allowed {
                        return Self::err("forbidden", "Only the owner can change member roles");
                    }
                    let Some(target) = group
                        .members
                        .iter_mut()
                        .find(|m| m.peer_id == target_peer && !m.revoked)
                    else {
                        return Self::err("member_not_found", "Member not found");
                    };
                    target.role = role;
                    target.clone()
                };
                self.emit(DaemonEvent::MemberUpdated {
                    group_id,
                    member: updated,
                });
                DaemonResponse::Ack
            }
            DaemonRequest::KickMember {
                group_id,
                target_peer,
                reason: _,
            } => {
                let (updated, summary, next_epoch) = {
                    let mut state = self.state.write();
                    let self_peer = state.identity.peer_id.clone();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let actor_role = group
                        .members
                        .iter()
                        .find(|m| m.peer_id == self_peer && !m.revoked)
                        .map(|m| m.role);
                    let target_role = group
                        .members
                        .iter()
                        .find(|m| m.peer_id == target_peer && !m.revoked)
                        .map(|m| m.role);
                    let (Some(actor), Some(target)) = (actor_role, target_role) else {
                        return Self::err("member_not_found", "Member not found");
                    };
                    if !actor.can_kick(target) {
                        return Self::err("forbidden", "Insufficient permissions to kick member");
                    }
                    let now = unix_now_ms();
                    let Some(member) = group.members.iter_mut().find(|m| m.peer_id == target_peer)
                    else {
                        return Self::err("member_not_found", "Member not found");
                    };
                    member.revoked = true;
                    member.revoked_at_ms = Some(now);
                    let updated = member.clone();
                    group.summary.current_epoch = group.summary.current_epoch.next();
                    group.summary.member_count =
                        group.members.iter().filter(|m| !m.revoked).count() as u8;
                    (updated, group.summary.clone(), group.summary.current_epoch)
                };
                self.emit(DaemonEvent::MemberUpdated {
                    group_id: group_id.clone(),
                    member: updated,
                });
                self.emit(DaemonEvent::GroupUpdated(summary));
                self.emit(DaemonEvent::EpochRotated {
                    group_id,
                    epoch_id: next_epoch,
                });
                DaemonResponse::Ack
            }
            DaemonRequest::GetMessages {
                group_id,
                channel_id,
                before_timestamp_ms,
                limit,
            } => {
                let state = self.state.read();
                let Some(group) = state.groups.get(&group_id) else {
                    return Self::err("group_not_found", "Group not found");
                };
                let all = group
                    .messages
                    .get(&channel_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let clamped = (limit as usize).clamp(1, MAX_MESSAGES_PAGE);
                let filtered: Vec<ChatMessage> = all
                    .iter()
                    .filter(|m| match before_timestamp_ms {
                        Some(before) => m.timestamp_ms < before,
                        None => true,
                    })
                    .cloned()
                    .collect();
                let has_more = filtered.len() > clamped;
                let start = filtered.len().saturating_sub(clamped);
                DaemonResponse::Messages {
                    messages: filtered[start..].to_vec(),
                    has_more,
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
                        format!("Maximum {MAX_ATTACHMENTS_PER_MESSAGE} attachments per message"),
                    );
                }
                if let Some(ref lp) = link_preview
                    && lp
                        .thumb_data_url
                        .as_ref()
                        .is_some_and(|u| u.len() > MAX_LINK_PREVIEW_THUMB_BYTES)
                {
                    return Self::err(
                        "link_preview_too_large",
                        format!(
                            "Link preview thumbnail exceeds {MAX_LINK_PREVIEW_THUMB_BYTES} bytes"
                        ),
                    );
                }
                let msg = {
                    let mut state = self.state.write();
                    let author_id = state.identity.peer_id.clone();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    if !group.channels.iter().any(|c| c.id == channel_id) {
                        return Self::err("channel_not_found", "Channel not found");
                    }
                    let msg = ChatMessage {
                        id: MessageId::generate(),
                        group_id: group_id.clone(),
                        channel_id: channel_id.clone(),
                        author_id,
                        timestamp_ms: unix_now_ms(),
                        content,
                        edited_at_ms: None,
                        deleted: false,
                        reply_to,
                        attachments,
                        link_preview,
                        reactions: Vec::new(),
                        pinned: false,
                    };
                    group
                        .messages
                        .entry(channel_id)
                        .or_default()
                        .push(msg.clone());
                    msg
                };
                self.emit(DaemonEvent::MessageReceived(msg.clone()));
                DaemonResponse::MessageSent(msg)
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
                let edited = {
                    let mut state = self.state.write();
                    let self_peer = state.identity.peer_id.clone();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let Some(list) = group.messages.get_mut(&channel_id) else {
                        return Self::err("channel_not_found", "Channel not found");
                    };
                    let Some(msg) = list.iter_mut().find(|m| m.id == message_id) else {
                        return Self::err("message_not_found", "Message not found");
                    };
                    if msg.author_id != self_peer {
                        return Self::err("forbidden", "Cannot edit another peer's message");
                    }
                    if msg.deleted {
                        return Self::err("message_deleted", "Cannot edit a deleted message");
                    }
                    msg.content = new_content;
                    msg.edited_at_ms = Some(unix_now_ms());
                    msg.clone()
                };
                self.emit(DaemonEvent::MessageEdited(edited.clone()));
                DaemonResponse::MessageSent(edited)
            }
            DaemonRequest::DeleteMessage {
                group_id,
                channel_id,
                message_id,
            } => {
                {
                    let mut state = self.state.write();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let Some(list) = group.messages.get_mut(&channel_id) else {
                        return Self::err("channel_not_found", "Channel not found");
                    };
                    let Some(msg) = list.iter_mut().find(|m| m.id == message_id) else {
                        return Self::err("message_not_found", "Message not found");
                    };
                    msg.deleted = true;
                    msg.content.clear();
                    msg.attachments.clear();
                    msg.link_preview = None;
                    msg.edited_at_ms = Some(unix_now_ms());
                }
                self.emit(DaemonEvent::MessageDeleted {
                    group_id,
                    channel_id,
                    message_id,
                });
                DaemonResponse::Ack
            }
            DaemonRequest::ToggleReaction {
                group_id,
                channel_id,
                message_id,
                emoji,
                emote_id,
            } => {
                let update = {
                    let mut state = self.state.write();
                    let reactor_id = state.identity.peer_id.clone();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let Some(list) = group.messages.get_mut(&channel_id) else {
                        return Self::err("channel_not_found", "Channel not found");
                    };
                    let Some(msg) = list.iter_mut().find(|m| m.id == message_id) else {
                        return Self::err("message_not_found", "Message not found");
                    };
                    let added = if let Some(summary) = msg
                        .reactions
                        .iter_mut()
                        .find(|r| r.emoji == emoji && r.emote_id == emote_id)
                    {
                        if let Some(pos) = summary.reactors.iter().position(|p| p == &reactor_id) {
                            summary.reactors.remove(pos);
                            false
                        } else {
                            summary.reactors.push(reactor_id.clone());
                            true
                        }
                    } else {
                        msg.reactions.push(ReactionSummary {
                            emoji: emoji.clone(),
                            emote_id: emote_id.clone(),
                            reactors: vec![reactor_id.clone()],
                        });
                        true
                    };
                    msg.reactions.retain(|r| !r.reactors.is_empty());
                    ReactionUpdate {
                        group_id,
                        channel_id,
                        message_id,
                        emoji,
                        emote_id,
                        reactor_id,
                        added,
                        timestamp_ms: unix_now_ms(),
                    }
                };
                self.emit(DaemonEvent::ReactionChanged(update));
                DaemonResponse::Ack
            }
            DaemonRequest::SetPinnedMessage {
                group_id,
                channel_id,
                message_id,
                pinned,
            } => {
                let updated = {
                    let mut state = self.state.write();
                    let Some(group) = state.groups.get_mut(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    let Some(list) = group.messages.get_mut(&channel_id) else {
                        return Self::err("channel_not_found", "Channel not found");
                    };
                    let Some(msg) = list.iter_mut().find(|m| m.id == message_id) else {
                        return Self::err("message_not_found", "Message not found");
                    };
                    msg.pinned = pinned;
                    msg.clone()
                };
                self.emit(DaemonEvent::MessageEdited(updated));
                DaemonResponse::Ack
            }
            DaemonRequest::SendTyping {
                group_id,
                channel_id,
                is_typing,
            } => {
                let peer_id = self.state.read().identity.peer_id.clone();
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
                let needle = query.trim().to_ascii_lowercase();
                if needle.is_empty() {
                    return DaemonResponse::SearchResults(Vec::new());
                }
                let state = self.state.read();
                let Some(group) = state.groups.get(&group_id) else {
                    return Self::err("group_not_found", "Group not found");
                };
                let max_hits = (limit as usize).clamp(1, 100);
                let mut hits = Vec::new();
                for (cid, msgs) in &group.messages {
                    if let Some(ref filter) = channel_id
                        && cid != filter
                    {
                        continue;
                    }
                    for m in msgs.iter().rev() {
                        if m.deleted {
                            continue;
                        }
                        if m.content.to_ascii_lowercase().contains(&needle) {
                            let snippet = if m.content.len() > 140 {
                                format!("{}…", m.content.chars().take(140).collect::<String>())
                            } else {
                                m.content.clone()
                            };
                            hits.push(SearchResult {
                                message: m.clone(),
                                snippet,
                                rank: -(m.timestamp_ms as f64),
                            });
                            if hits.len() >= max_hits {
                                break;
                            }
                        }
                    }
                    if hits.len() >= max_hits {
                        break;
                    }
                }
                DaemonResponse::SearchResults(hits)
            }
            DaemonRequest::UploadBlob {
                file_path,
                mime_type,
                group_id: _,
            } => {
                self.state.write().active_transfers += 1;
                let res = self.upload_blob(&file_path, mime_type);
                let mut state = self.state.write();
                state.active_transfers = state.active_transfers.saturating_sub(1);
                res
            }
            DaemonRequest::DownloadBlob {
                blob_hash,
                destination_path,
            } => {
                self.state.write().active_transfers += 1;
                let res = self.download_blob(blob_hash, &destination_path);
                let mut state = self.state.write();
                state.active_transfers = state.active_transfers.saturating_sub(1);
                res
            }
            DaemonRequest::ListCustomEmotes { group_id } => {
                let state = self.state.read();
                let Some(group) = state.groups.get(&group_id) else {
                    return Self::err("group_not_found", "Group not found");
                };
                DaemonResponse::CustomEmotes(group.emotes.clone())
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
                let mut state = self.state.write();
                let uploader_id = state.identity.peer_id.clone();
                let Some(group) = state.groups.get_mut(&group_id) else {
                    return Self::err("group_not_found", "Group not found");
                };
                if group.emotes.len() >= MAX_EMOTES_PER_GROUP {
                    return Self::err(
                        "emote_limit_reached",
                        format!(
                            "This group already has the maximum of {MAX_EMOTES_PER_GROUP} custom emotes."
                        ),
                    );
                }
                group.emotes.push(CustomEmote {
                    id: uuid::Uuid::now_v7().to_string(),
                    group_id,
                    name: trimmed.to_string(),
                    blob_hash,
                    animated,
                    mime_type,
                    uploader_id,
                    created_at_ms: unix_now_ms(),
                });
                DaemonResponse::CustomEmotes(group.emotes.clone())
            }
            DaemonRequest::JoinVoiceChannel {
                group_id,
                channel_id,
            } => {
                let (snap, join_clips, played_by) = {
                    let mut state = self.state.write();
                    let Some(group) = state.groups.get(&group_id) else {
                        return Self::err("group_not_found", "Group not found");
                    };
                    if !group
                        .channels
                        .iter()
                        .any(|c| c.id == channel_id && c.kind == ChannelKind::Voice)
                    {
                        return Self::err("channel_not_found", "Voice channel not found");
                    }
                    state.voice = Some(ActiveVoiceState {
                        group_id: group_id.clone(),
                        channel_id,
                        muted: false,
                        deafened: false,
                        screen_sharing: false,
                        screen_fps: None,
                        screen_resolution: None,
                        joined_at_ms: unix_now_ms(),
                    });
                    let join_clips: Vec<String> = state
                        .soundboard_clips
                        .get(&group_id)
                        .map(|clips| {
                            clips
                                .iter()
                                .filter(|c| c.is_join_sound)
                                .map(|c| c.id.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    let played_by = state.identity.peer_id.clone();
                    let Some(snapshot) = Self::build_voice_snapshot(&state, &group_id) else {
                        return Self::err("internal_error", "Failed to build voice snapshot");
                    };
                    (snapshot, join_clips, played_by)
                };
                self.emit(DaemonEvent::VoicePresenceChanged(snap.clone()));
                for clip_id in join_clips {
                    self.emit(DaemonEvent::SoundboardPlayed {
                        group_id: group_id.clone(),
                        clip_id,
                        played_by: played_by.clone(),
                    });
                }
                DaemonResponse::VoiceJoined(snap)
            }
            DaemonRequest::LeaveVoiceChannel => {
                self.video.stop_share();
                let prev = {
                    let mut state = self.state.write();
                    state.voice.take()
                };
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
                let snap = {
                    let mut state = self.state.write();
                    let Some(ref mut v) = state.voice else {
                        return Self::err(
                            "not_in_voice",
                            "Not currently connected to a voice channel",
                        );
                    };
                    v.muted = muted || deafened;
                    v.deafened = deafened;
                    let group_id = v.group_id.clone();
                    Self::build_voice_snapshot(&state, &group_id)
                };
                if let Some(snap) = snap {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::GetVoicePresence { group_id } => {
                let state = self.state.read();
                let snapshots = Self::build_voice_snapshot(&state, &group_id)
                    .into_iter()
                    .collect();
                DaemonResponse::VoicePresence(snapshots)
            }
            DaemonRequest::StartScreenShare {
                target_id,
                fps,
                max_bitrate_kbps,
                capture_audio,
            } => {
                let (snap, streamer, group_id, channel_id, ws_handle) = {
                    let mut state = self.state.write();
                    let Some(ref mut v) = state.voice else {
                        return Self::err(
                            "not_in_voice",
                            "Join a voice channel before sharing your screen",
                        );
                    };
                    v.screen_sharing = true;
                    v.screen_fps = Some(fps);
                    v.screen_resolution = Some("3840x2160".into());
                    let group_id = v.group_id.clone();
                    let channel_id = v.channel_id.clone();
                    let streamer = state.identity.peer_id.clone();
                    let ws_handle = state.loopback_ws_handle.clone();
                    (
                        Self::build_voice_snapshot(&state, &group_id),
                        streamer,
                        group_id,
                        channel_id,
                        ws_handle,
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
                let _ = self.video.start_share(
                    streamer,
                    group_id,
                    channel_id,
                    config,
                    ws_handle,
                    self.events.clone(),
                );
                if let Some(snap) = snap {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::StopScreenShare => {
                self.video.stop_share();
                let snap = {
                    let mut state = self.state.write();
                    let Some(ref mut v) = state.voice else {
                        return DaemonResponse::Ack;
                    };
                    v.screen_sharing = false;
                    v.screen_fps = None;
                    v.screen_resolution = None;
                    let group_id = v.group_id.clone();
                    Self::build_voice_snapshot(&state, &group_id)
                };
                if let Some(snap) = snap {
                    self.emit(DaemonEvent::VoicePresenceChanged(snap));
                }
                DaemonResponse::Ack
            }
            DaemonRequest::Shutdown => {
                let _ = self.shutdown_tx.send(true);
                DaemonResponse::Ack
            }
            DaemonRequest::ListAudioDevices => DaemonResponse::AudioDevices(
                truongchat_audio_engine::enumerate_audio_devices().unwrap_or_default(),
            ),
            DaemonRequest::GetVoiceConfig => {
                DaemonResponse::VoiceConfig(self.state.read().voice_config.clone())
            }
            DaemonRequest::UpdateVoiceConfig(config) => {
                let sanitized = sanitize_voice_config(config);
                self.state.write().voice_config = sanitized.clone();
                DaemonResponse::VoiceConfig(sanitized)
            }
            DaemonRequest::SetPeerVolume { peer_id, volume } => {
                let clamped = if volume.is_finite() {
                    volume.clamp(0.0, 2.0)
                } else {
                    1.0
                };
                self.state.write().peer_volumes.insert(peer_id, clamped);
                DaemonResponse::Ack
            }
            DaemonRequest::SetPttActive(active) => {
                self.state.write().ptt_active = active;
                DaemonResponse::Ack
            }
            DaemonRequest::ListCaptureSources => {
                DaemonResponse::CaptureSources(VideoSessionManager::list_capture_sources())
            }
            DaemonRequest::StartScreenShareWithConfig {
                group_id,
                channel_id,
                config,
            } => {
                let (snap, streamer, ws_handle) = {
                    let mut state = self.state.write();
                    let Some(ref mut v) = state.voice else {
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
                    v.screen_resolution = Some("3840x2160".into());
                    let streamer = state.identity.peer_id.clone();
                    let ws_handle = state.loopback_ws_handle.clone();
                    (
                        Self::build_voice_snapshot(&state, &group_id),
                        streamer,
                        ws_handle,
                    )
                };
                let _ = self.video.start_share(
                    streamer,
                    group_id,
                    channel_id,
                    config,
                    ws_handle,
                    self.events.clone(),
                );
                if let Some(snap) = snap {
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
                let local_peer = self.state.read().identity.peer_id.clone();
                let _ = self.video.watch_stream(
                    local_peer,
                    group_id,
                    channel_id,
                    streamer_peer_id,
                    capabilities,
                    &self.events,
                );
                DaemonResponse::Ack
            }
            DaemonRequest::StopWatchingStream => {
                let local_peer = self.state.read().identity.peer_id.clone();
                self.video.stop_watching(&local_peer, &self.events);
                DaemonResponse::Ack
            }
            DaemonRequest::GetStreamStats => {
                DaemonResponse::StreamStats(self.video.current_stats())
            }
            DaemonRequest::ListSoundboardClips { group_id } => {
                let clips = self
                    .state
                    .read()
                    .soundboard_clips
                    .get(&group_id)
                    .cloned()
                    .unwrap_or_default();
                DaemonResponse::SoundboardClips(clips)
            }
            DaemonRequest::PlaySoundboardClip { group_id, clip_id } => {
                let played_by = self.state.read().identity.peer_id.clone();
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
                let hash = blake3::hash(file_path.as_bytes());
                let clip = SoundboardClip {
                    id: uuid::Uuid::now_v7().to_string(),
                    group_id: group_id.clone(),
                    name: trimmed.to_string(),
                    blob_hash: BlobHash::from_bytes(*hash.as_bytes()),
                    duration_ms: 0,
                    volume: 1.0,
                    is_join_sound,
                };
                let mut state = self.state.write();
                let clips = state.soundboard_clips.entry(group_id).or_default();
                if clips.len() >= MAX_SOUNDBOARD_CLIPS_PER_GROUP {
                    return Self::err(
                        "soundboard_limit_reached",
                        format!(
                            "This group already has the maximum of {MAX_SOUNDBOARD_CLIPS_PER_GROUP} soundboard clips."
                        ),
                    );
                }
                if is_join_sound {
                    for existing in clips.iter_mut() {
                        existing.is_join_sound = false;
                    }
                }
                clips.push(clip);
                DaemonResponse::SoundboardClips(clips.clone())
            }
            DaemonRequest::GetStorageQuota { group_id } => {
                let quota = self
                    .state
                    .read()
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
                let mut state = self.state.write();
                let entry = state.storage_quotas.entry(group_id).or_default();
                entry.max_cache_bytes = max_cache_bytes;
                entry.max_blob_age_days = max_blob_age_days;
                DaemonResponse::StorageQuota(entry.clone())
            }
            DaemonRequest::ClearGroupBlobCache { group_id } => {
                let mut state = self.state.write();
                if let Some(entry) = state.storage_quotas.get_mut(&group_id) {
                    entry.used_cache_bytes = entry.pinned_bytes;
                }
                DaemonResponse::Ack
            }
            DaemonRequest::GenerateLinkPreview { .. } => DaemonResponse::LinkPreview(None),
            DaemonRequest::CreateDevicePairingChallenge => {
                let mut raw = [0u8; 4];
                rand::rng().fill_bytes(&mut raw);
                let num = u32::from_le_bytes(raw) % 1_000_000;
                let code = format!("{num:06}");
                let now = unix_now_ms();
                let expires_at_ms = now.saturating_add(5 * 60 * 1000);
                {
                    let mut state = self.state.write();
                    state.pending_pairings.retain(|_, exp| *exp > now);
                    state.pending_pairings.insert(code.clone(), expires_at_ms);
                }
                DaemonResponse::DevicePairing(DevicePairingChallenge {
                    code,
                    device_name: std::env::consts::OS.to_string(),
                    expires_at_ms,
                })
            }
            DaemonRequest::CompleteDevicePairing { code, device_name } => {
                let trimmed_name = device_name.trim();
                if trimmed_name.is_empty() {
                    return Self::err("invalid_device_name", "Device name cannot be empty");
                }
                let now = unix_now_ms();
                let mut state = self.state.write();
                let Some(expires_at_ms) = state.pending_pairings.remove(code.trim()) else {
                    return Self::err("invalid_pairing_code", "Invalid or unknown pairing code");
                };
                if now > expires_at_ms {
                    return Self::err("pairing_expired", "Pairing code has expired");
                }
                let mut peer_bytes = [0u8; 32];
                let mut x_bytes = [0u8; 32];
                rand::rng().fill_bytes(&mut peer_bytes);
                rand::rng().fill_bytes(&mut x_bytes);
                state.identity.devices.push(DeviceRecord {
                    device_id: DeviceId::generate(),
                    device_name: trimmed_name.to_string(),
                    platform: std::env::consts::OS.to_string(),
                    ed25519_pubkey: PeerId::from_bytes(peer_bytes),
                    x25519_pubkey: X25519PublicKey::from_bytes(x_bytes),
                    added_at_ms: now,
                    last_seen_ms: now,
                    revoked: false,
                    owner_signature: SignatureHex::from_bytes([0u8; 64]),
                });
                DaemonResponse::Ack
            }
            DaemonRequest::GetLockStatus => DaemonResponse::LockStatus(self.current_lock_status()),
            DaemonRequest::TouchActivity => {
                if !self.locked.load(Ordering::Relaxed) {
                    self.last_activity_ms
                        .store(unix_now_ms(), Ordering::Relaxed);
                }
                DaemonResponse::Ack
            }
            DaemonRequest::EnablePasscode {
                passcode,
                auto_lock_minutes,
            } => {
                let mut vault = self.vault.lock();
                let res = vault.enable_passcode(&passcode, auto_lock_minutes, &self.secret_store);
                let mut bytes = passcode.into_bytes();
                truongchat_state_crdt::zeroize_bytes(&mut bytes);
                if let Err(err) = res {
                    return Self::map_vault_err(err);
                }
                self.last_activity_ms
                    .store(unix_now_ms(), Ordering::Relaxed);
                DaemonResponse::LockStatus(vault.status(false))
            }
            DaemonRequest::ChangePasscode {
                current_passcode,
                new_passcode,
            } => {
                let mut vault = self.vault.lock();
                let res = vault.change_passcode(&current_passcode, &new_passcode);
                let mut cur_bytes = current_passcode.into_bytes();
                let mut new_bytes = new_passcode.into_bytes();
                truongchat_state_crdt::zeroize_bytes(&mut cur_bytes);
                truongchat_state_crdt::zeroize_bytes(&mut new_bytes);
                if let Err(err) = res {
                    return Self::map_vault_err(err);
                }
                DaemonResponse::LockStatus(vault.status(false))
            }
            DaemonRequest::DisablePasscode { current_passcode } => {
                let mut vault = self.vault.lock();
                let res = vault.disable_passcode(&current_passcode, &self.secret_store);
                let mut bytes = current_passcode.into_bytes();
                truongchat_state_crdt::zeroize_bytes(&mut bytes);
                if let Err(err) = res {
                    return Self::map_vault_err(err);
                }
                DaemonResponse::LockStatus(vault.status(false))
            }
            DaemonRequest::SetAutoLockMinutes { minutes } => {
                let mut vault = self.vault.lock();
                if let Err(err) = vault.set_auto_lock_minutes(minutes) {
                    return Self::map_vault_err(err);
                }
                self.last_activity_ms
                    .store(unix_now_ms(), Ordering::Relaxed);
                DaemonResponse::LockStatus(vault.status(false))
            }
            DaemonRequest::LockApp => {
                let enabled = self.vault.lock().is_passcode_enabled();
                if !enabled {
                    return Self::err(
                        "passcode_not_enabled",
                        "Enable a passcode in Privacy & Security settings first.",
                    );
                }
                self.video.stop_share();
                self.video.clear_media_security();
                {
                    let mut state = self.state.write();
                    state.voice = None;
                    state.active_transfers = 0;
                }
                self.locked.store(true, Ordering::Relaxed);
                let _ = self.events.send(DaemonEvent::AppLocked);
                DaemonResponse::LockStatus(self.current_lock_status())
            }
            DaemonRequest::UnlockApp { passcode } => {
                if !self.locked.load(Ordering::Relaxed) {
                    let mut bytes = passcode.into_bytes();
                    truongchat_state_crdt::zeroize_bytes(&mut bytes);
                    return DaemonResponse::LockStatus(self.current_lock_status());
                }
                let mut vault = self.vault.lock();
                let res = vault.unlock(&passcode);
                let mut bytes = passcode.into_bytes();
                truongchat_state_crdt::zeroize_bytes(&mut bytes);
                if let Err(err) = res {
                    return Self::map_vault_err(err);
                }
                self.locked.store(false, Ordering::Relaxed);
                self.last_activity_ms
                    .store(unix_now_ms(), Ordering::Relaxed);
                let status = vault.status(false);
                let _ = self.events.send(DaemonEvent::AppUnlocked(status.clone()));
                DaemonResponse::LockStatus(status)
            }
            DaemonRequest::GetPeerSafetyNumber { peer_id } => {
                let state = self.state.read();
                let (fingerprint, formatted_groups) =
                    compute_safety_number(&state.identity.peer_id, &peer_id);
                let (verified, verified_at_ms) = match state.verified_peers.get(&peer_id) {
                    Some((fp, ts)) if fp == &fingerprint => (true, Some(*ts)),
                    _ => (false, None),
                };
                DaemonResponse::PeerSafetyNumber(PeerSafetyNumber {
                    peer_id,
                    fingerprint,
                    formatted_groups,
                    verified,
                    verified_at_ms,
                })
            }
            DaemonRequest::SetPeerVerified { peer_id, verified } => {
                let mut state = self.state.write();
                let (fingerprint, formatted_groups) =
                    compute_safety_number(&state.identity.peer_id, &peer_id);
                let verified_at_ms = if verified {
                    let ts = unix_now_ms();
                    state
                        .verified_peers
                        .insert(peer_id.clone(), (fingerprint.clone(), ts));
                    Some(ts)
                } else {
                    state.verified_peers.remove(&peer_id);
                    None
                };
                let _ = self.events.send(DaemonEvent::PeerVerificationChanged {
                    peer_id: peer_id.clone(),
                    verified,
                });
                DaemonResponse::PeerSafetyNumber(PeerSafetyNumber {
                    peer_id,
                    fingerprint,
                    formatted_groups,
                    verified,
                    verified_at_ms,
                })
            }
        }
    }

    fn upload_blob(&self, file_path: &str, mime_type: String) -> DaemonResponse {
        let path = Path::new(file_path);
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => return Self::err("io_error", format!("Failed to read {file_path}: {e}")),
        };
        let hash = blake3::hash(&bytes);
        let blob_hash = BlobHash::from_bytes(*hash.as_bytes());
        let dest = self.data_dir.join("blobs").join(blob_hash.as_str());
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(&dest, &bytes) {
            return Self::err("io_error", format!("Failed to persist blob: {e}"));
        }
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "attachment".into());
        let size_bytes = bytes.len() as u64;
        self.emit(DaemonEvent::BlobProgress(BlobTransferProgress {
            blob_hash: blob_hash.clone(),
            filename: filename.clone(),
            direction: BlobTransferDirection::Upload,
            state: BlobTransferState::Completed,
            bytes_transferred: size_bytes,
            total_bytes: size_bytes,
            seeder_count: 1,
            error: None,
        }));
        DaemonResponse::BlobUploaded(AttachmentMeta {
            blob_hash,
            filename,
            mime_type,
            size_bytes,
            width: None,
            height: None,
            blurhash: None,
            thumb_blob_hash: None,
            seeder_count: 1,
        })
    }

    fn download_blob(&self, blob_hash: BlobHash, destination_path: &str) -> DaemonResponse {
        let dest = match crate::validate_download_destination(destination_path) {
            Ok(p) => p,
            Err(msg) => return Self::err("invalid_destination", msg),
        };
        let src = self.data_dir.join("blobs").join(blob_hash.as_str());
        if !src.is_file() {
            self.emit(DaemonEvent::BlobProgress(BlobTransferProgress {
                blob_hash: blob_hash.clone(),
                filename: blob_hash.as_str().to_string(),
                direction: BlobTransferDirection::Download,
                state: BlobTransferState::Unavailable,
                bytes_transferred: 0,
                total_bytes: 0,
                seeder_count: 0,
                error: Some("Blob not available locally".into()),
            }));
            return Self::err("blob_not_found", "Blob not available in local store");
        }
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let bytes = match std::fs::copy(&src, dest) {
            Ok(n) => n,
            Err(e) => return Self::err("io_error", format!("Failed to write destination: {e}")),
        };
        let filename = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| blob_hash.as_str().to_string());
        self.emit(DaemonEvent::BlobProgress(BlobTransferProgress {
            blob_hash: blob_hash.clone(),
            filename,
            direction: BlobTransferDirection::Download,
            state: BlobTransferState::Completed,
            bytes_transferred: bytes,
            total_bytes: bytes,
            seeder_count: 1,
            error: None,
        }));
        DaemonResponse::BlobDownloadStarted { blob_hash }
    }
}

impl DaemonBackend for LocalDaemonBackend {
    fn handle_request(&self, request: DaemonRequest) -> BackendFuture<'_, DaemonResponse> {
        if let DaemonRequest::GenerateLinkPreview { url } = request {
            if self.locked.load(Ordering::Relaxed) {
                return Box::pin(async move {
                    Self::err(
                        "app_locked",
                        "TruongChat is locked. Enter your passcode to continue.",
                    )
                });
            }
            return Box::pin(async move {
                match generate_link_preview(&url).await {
                    Ok(preview) => DaemonResponse::LinkPreview(preview),
                    Err(LinkPreviewError::SsrfBlocked(msg)) => Self::err("ssrf_blocked", msg),
                    Err(LinkPreviewError::InvalidUrl(msg)) => Self::err("invalid_url", msg),
                    Err(LinkPreviewError::FetchFailed(_)) => DaemonResponse::LinkPreview(None),
                }
            });
        }
        let response = self.handle_sync(request);
        Box::pin(async move { response })
    }

    fn status(&self) -> DaemonStatus {
        if self.locked.load(Ordering::Relaxed) {
            return DaemonStatus {
                running: true,
                protocol_version: PROTOCOL_VERSION,
                peer_id: PeerId(String::new()),
                device_id: DeviceId::from(""),
                health: ConnectionHealth::Offline,
                connected_peers: 0,
                active_groups: 0,
                uptime_secs: self.started_at.elapsed().as_secs(),
                relay_url: None,
            };
        }
        let state = self.state.read();
        Self::build_status(&state, self.started_at)
    }

    fn check_auto_lock(&self) -> BackendFuture<'_, ()> {
        let (enabled, auto_lock_minutes) = {
            let v = self.vault.lock();
            (v.is_passcode_enabled(), v.auto_lock_minutes())
        };
        if enabled && auto_lock_minutes > 0 && !self.locked.load(Ordering::Relaxed) {
            let last = self.last_activity_ms.load(Ordering::Relaxed);
            let timeout_ms = u64::from(auto_lock_minutes).saturating_mul(60_000);
            if unix_now_ms().saturating_sub(last) >= timeout_ms {
                self.video.stop_share();
                self.video.clear_media_security();
                {
                    let mut state = self.state.write();
                    state.voice = None;
                    state.active_transfers = 0;
                }
                self.locked.store(true, Ordering::Relaxed);
                let _ = self.events.send(DaemonEvent::AppLocked);
            }
        }
        Box::pin(async {})
    }

    fn busy_reason(&self) -> Option<String> {
        if self.video.is_sharing() {
            return Some("Screen sharing is active".into());
        }
        let state = self.state.read();
        if let Some(ref v) = state.voice {
            if v.screen_sharing {
                return Some("Screen sharing is active".into());
            }
            return Some("You are in a voice call".into());
        }
        if state.active_transfers > 0 {
            return Some("File transfers are in progress".into());
        }
        None
    }

    fn set_loopback_ws(&self, url: String, token: String) {
        let mut state = self.state.write();
        state.loopback_ws_url = Some(url);
        state.loopback_ws_token = Some(token);
    }

    fn set_loopback_ws_handle(&self, handle: LoopbackWsHandle) {
        let mut state = self.state.write();
        state.loopback_ws_url = Some(handle.url().to_owned());
        state.loopback_ws_token = Some(handle.token().to_owned());
        state.loopback_ws_handle = Some(handle);
    }

    fn shutdown(&self) -> BackendFuture<'_, ()> {
        self.video.shutdown();
        Box::pin(async {})
    }
}

fn load_or_create_identity(data_dir: &Path) -> PersistedIdentity {
    let path = data_dir.join(IDENTITY_FILE);
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(id) = serde_json::from_slice::<PersistedIdentity>(&bytes)
    {
        return id;
    }
    let mut peer_bytes = [0u8; 32];
    let mut x_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut peer_bytes);
    rand::rng().fill_bytes(&mut x_bytes);
    let id = PersistedIdentity {
        peer_id: PeerId::from_bytes(peer_bytes),
        device_id: DeviceId::generate(),
        x25519_pubkey: X25519PublicKey::from_bytes(x_bytes),
    };
    let _ = std::fs::create_dir_all(data_dir);
    if let Ok(json) = serde_json::to_vec_pretty(&id) {
        let _ = std::fs::write(&path, json);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
    id
}

fn default_display_name() -> String {
    crate::friendly_default_display_name()
}

fn load_local_profile(data_dir: &Path) -> Option<UserProfile> {
    let path = data_dir.join(PROFILE_FILE);
    let raw = std::fs::read_to_string(path).ok()?;
    let mut profile: UserProfile = serde_json::from_str(&raw).ok()?;
    if profile.display_name.trim().is_empty() {
        profile.display_name = default_display_name();
    }
    Some(profile)
}

fn save_local_profile(data_dir: &Path, profile: &UserProfile) {
    let path = data_dir.join(PROFILE_FILE);
    let tmp_path = data_dir.join(format!("{PROFILE_FILE}.tmp"));
    let Ok(json) = serde_json::to_string_pretty(profile) else {
        return;
    };
    if std::fs::write(&tmp_path, json).is_ok() {
        let _ = std::fs::rename(&tmp_path, &path);
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use truongchat_protocol::MAX_GROUP_MEMBERS;

    fn test_backend(tag: &str) -> (LocalDaemonBackend, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tc-backend-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (events, _) = broadcast::channel(64);
        let (shutdown_tx, _) = watch::channel(false);
        (
            LocalDaemonBackend::new(dir.clone(), events, shutdown_tx),
            dir,
        )
    }

    #[tokio::test]
    async fn full_group_channel_message_search_voice_and_busy_lifecycle() {
        let (backend, dir) = test_backend("lifecycle");
        backend.set_loopback_ws("ws://127.0.0.1:49999".into(), "deadbeef".into());

        // Create group
        let DaemonResponse::GroupCreated(group) = backend
            .handle_request(DaemonRequest::CreateGroup {
                name: "Squad".into(),
                description: Some("Friends".into()),
            })
            .await
        else {
            panic!("expected GroupCreated");
        };
        let DaemonResponse::Channels(channels) = backend
            .handle_request(DaemonRequest::ListChannels {
                group_id: group.id.clone(),
            })
            .await
        else {
            panic!("expected Channels");
        };
        let text_ch = channels
            .iter()
            .find(|c| c.kind == ChannelKind::Text)
            .unwrap()
            .clone();
        let voice_ch = channels
            .iter()
            .find(|c| c.kind == ChannelKind::Voice)
            .unwrap()
            .clone();

        // Send, edit, react, pin, search
        let DaemonResponse::MessageSent(msg) = backend
            .handle_request(DaemonRequest::SendMessage {
                group_id: group.id.clone(),
                channel_id: text_ch.id.clone(),
                content: "hello mesh world".into(),
                reply_to: None,
                attachments: Vec::new(),
                link_preview: None,
            })
            .await
        else {
            panic!("expected MessageSent");
        };

        assert!(matches!(
            backend
                .handle_request(DaemonRequest::EditMessage {
                    group_id: group.id.clone(),
                    channel_id: text_ch.id.clone(),
                    message_id: msg.id.clone(),
                    new_content: "hello updated mesh".into(),
                })
                .await,
            DaemonResponse::MessageSent(m) if m.content == "hello updated mesh" && m.edited_at_ms.is_some()
        ));

        let DaemonResponse::SearchResults(hits) = backend
            .handle_request(DaemonRequest::SearchMessages {
                group_id: group.id.clone(),
                channel_id: Some(text_ch.id.clone()),
                query: "updated".into(),
                limit: 10,
            })
            .await
        else {
            panic!("expected SearchResults");
        };
        assert_eq!(hits.len(), 1);

        // Blob upload & download
        let sample = dir.join("note.txt");
        std::fs::write(&sample, b"hello blob").unwrap();
        let DaemonResponse::BlobUploaded(att) = backend
            .handle_request(DaemonRequest::UploadBlob {
                file_path: sample.to_string_lossy().into_owned(),
                mime_type: "text/plain".into(),
                group_id: None,
            })
            .await
        else {
            panic!("expected BlobUploaded");
        };
        let dl_dest = dir.join("downloaded.txt");
        assert!(matches!(
            backend
                .handle_request(DaemonRequest::DownloadBlob {
                    blob_hash: att.blob_hash,
                    destination_path: dl_dest.to_string_lossy().into_owned(),
                })
                .await,
            DaemonResponse::BlobDownloadStarted { .. }
        ));
        assert_eq!(std::fs::read(&dl_dest).unwrap(), b"hello blob");

        // Voice & screen share update busy_reason and expose loopback WS metadata
        assert!(backend.busy_reason().is_none());
        let DaemonResponse::VoiceJoined(snap) = backend
            .handle_request(DaemonRequest::JoinVoiceChannel {
                group_id: group.id.clone(),
                channel_id: voice_ch.id.clone(),
            })
            .await
        else {
            panic!("expected VoiceJoined");
        };
        assert_eq!(
            snap.loopback_ws_url.as_deref(),
            Some("ws://127.0.0.1:49999")
        );
        assert_eq!(snap.loopback_ws_token.as_deref(), Some("deadbeef"));
        assert!(backend.busy_reason().is_some());

        backend
            .handle_request(DaemonRequest::StartScreenShare {
                target_id: "display-0".into(),
                fps: 60,
                max_bitrate_kbps: 20_000,
                capture_audio: true,
            })
            .await;
        assert_eq!(
            backend.busy_reason().as_deref(),
            Some("Screen sharing is active")
        );

        backend
            .handle_request(DaemonRequest::LeaveVoiceChannel)
            .await;
        assert!(backend.busy_reason().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn join_group_enforces_max_group_members() {
        let (backend, dir) = test_backend("maxmembers");
        let DaemonResponse::GroupCreated(group) = backend
            .handle_request(DaemonRequest::CreateGroup {
                name: "Full".into(),
                description: None,
            })
            .await
        else {
            panic!("expected GroupCreated");
        };
        let DaemonResponse::InviteTicket { ticket, .. } = backend
            .handle_request(DaemonRequest::CreateInviteTicket {
                group_id: group.id.clone(),
                ttl_secs: 3600,
            })
            .await
        else {
            panic!("expected InviteTicket");
        };

        // Fill group to MAX_GROUP_MEMBERS with synthetic active peers and remove self so join tries to add a new member.
        {
            let mut state = backend.state.write();
            let g = state.groups.get_mut(&group.id).unwrap();
            g.members.clear();
            for i in 0..MAX_GROUP_MEMBERS {
                g.members.push(MemberRecord {
                    peer_id: PeerId::from_bytes([i as u8; 32]),
                    x25519_pubkey: X25519PublicKey::from_bytes([i as u8; 32]),
                    role: MemberRole::Member,
                    profile: UserProfile::default(),
                    joined_at_ms: 0,
                    revoked: false,
                    revoked_at_ms: None,
                    devices: Vec::new(),
                });
            }
        }

        let resp = backend
            .handle_request(DaemonRequest::JoinGroupByTicket { ticket })
            .await;
        assert!(matches!(
            resp,
            DaemonResponse::Error { code, .. } if code == "group_full"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
