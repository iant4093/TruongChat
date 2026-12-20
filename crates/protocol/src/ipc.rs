//! Daemon <-> Tauri UI IPC request, response, and push-event contracts.
//!
//! All types in this module serialize cleanly with BOTH `postcard` (over `interprocess` local sockets /
//! Windows named pipes) and `serde_json` (across Tauri invoke commands & event emissions).

use serde::{Deserialize, Serialize};

use crate::group::{ChannelKind, ChannelMeta, GroupSummary, MemberRecord, MemberRole};
use crate::identity::{IdentityRecoveryBundle, LocalIdentitySummary, UserProfile, UserStatus};
use crate::ids::{BlobHash, ChannelId, DeviceId, EpochId, GroupId, MessageId, PeerId};
use crate::media::{
    AudioDeviceInfo, CaptureSourceInfo, DevicePairingChallenge, PeerAudioLevel, RelayTreeSnapshot,
    ScreenShareConfig, SoundboardClip, StorageQuotaConfig, StreamStatsSnapshot,
    ViewerCodecCapabilities, VoiceConfig,
};
use crate::message::{AttachmentMeta, ChatMessage, CustomEmote, LinkPreview, ReactionUpdate};
use crate::security::{AppLockStatus, PeerSafetyNumber, VoiceRosterEntry};

/// Aggregate P2P connectivity state of the background daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConnectionHealth {
    #[default]
    Offline,
    Connecting,
    Relayed,
    DirectMesh,
}

/// Live health and peer summary reported by `truongchat-daemon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub running: bool,
    pub protocol_version: u32,
    pub peer_id: PeerId,
    pub device_id: DeviceId,
    pub health: ConnectionHealth,
    pub connected_peers: u32,
    pub active_groups: u32,
    pub uptime_secs: u64,
    pub relay_url: Option<String>,
}

/// Direction of a content-addressed blob transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobTransferDirection {
    Upload,
    Download,
}

/// Lifecycle state of an `iroh-blobs` transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobTransferState {
    Queued,
    Transferring,
    Completed,
    Failed,
    Unavailable,
}

/// Progress update for an attachment, avatar, or emote blob transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobTransferProgress {
    pub blob_hash: BlobHash,
    pub filename: String,
    pub direction: BlobTransferDirection,
    pub state: BlobTransferState,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub seeder_count: u8,
    pub error: Option<String>,
}

/// Full-text search hit returned by the local SQLite FTS5 index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResult {
    pub message: ChatMessage,
    pub snippet: String,
    pub rank: f64,
}

/// Current participants and local WebCodecs loopback endpoint for a voice channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoicePresenceSnapshot {
    pub group_id: GroupId,
    pub channel_id: ChannelId,
    pub participants: Vec<VoiceRosterEntry>,
    pub active_screen_sharer: Option<PeerId>,
    /// Authenticated `ws://127.0.0.1:<ephemeral>` endpoint for 4K60 WebCodecs video frames.
    pub loopback_ws_url: Option<String>,
    /// Per-session bearer token required on the loopback WebSocket handshake.
    pub loopback_ws_token: Option<String>,
}

/// Per-peer QUIC/voice/video diagnostics for the network inspector drawer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerNetworkMetrics {
    pub peer_id: PeerId,
    pub direct: bool,
    pub rtt_ms: Option<u32>,
    pub packet_loss_pct: f32,
    pub audio_bitrate_kbps: u32,
    pub video_bitrate_kbps: u32,
}

/// Request sent from the Tauri UI shell to `truongchat-daemon`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DaemonRequest {
    Ping,
    GetStatus,
    GetIdentity,
    UpdateProfile {
        profile: UserProfile,
    },
    ExportRecoveryBundle {
        passphrase: String,
    },
    ImportRecoveryBundle {
        bundle: IdentityRecoveryBundle,
        passphrase: String,
    },
    ListGroups,
    CreateGroup {
        name: String,
        description: Option<String>,
    },
    JoinGroupByTicket {
        ticket: String,
    },
    CreateInviteTicket {
        group_id: GroupId,
        ttl_secs: u64,
    },
    LeaveGroup {
        group_id: GroupId,
    },
    ListChannels {
        group_id: GroupId,
    },
    CreateChannel {
        group_id: GroupId,
        name: String,
        kind: ChannelKind,
        topic: Option<String>,
    },
    DeleteChannel {
        group_id: GroupId,
        channel_id: ChannelId,
    },
    ListMembers {
        group_id: GroupId,
    },
    SetMemberRole {
        group_id: GroupId,
        target_peer: PeerId,
        role: MemberRole,
    },
    KickMember {
        group_id: GroupId,
        target_peer: PeerId,
        reason: Option<String>,
    },
    GetMessages {
        group_id: GroupId,
        channel_id: ChannelId,
        before_timestamp_ms: Option<u64>,
        limit: u32,
    },
    SendMessage {
        group_id: GroupId,
        channel_id: ChannelId,
        content: String,
        reply_to: Option<MessageId>,
        attachments: Vec<AttachmentMeta>,
        link_preview: Option<LinkPreview>,
    },
    EditMessage {
        group_id: GroupId,
        channel_id: ChannelId,
        message_id: MessageId,
        new_content: String,
    },
    DeleteMessage {
        group_id: GroupId,
        channel_id: ChannelId,
        message_id: MessageId,
    },
    ToggleReaction {
        group_id: GroupId,
        channel_id: ChannelId,
        message_id: MessageId,
        emoji: String,
        emote_id: Option<String>,
    },
    SetPinnedMessage {
        group_id: GroupId,
        channel_id: ChannelId,
        message_id: MessageId,
        pinned: bool,
    },
    SendTyping {
        group_id: GroupId,
        channel_id: ChannelId,
        is_typing: bool,
    },
    SearchMessages {
        group_id: GroupId,
        channel_id: Option<ChannelId>,
        query: String,
        limit: u32,
    },
    UploadBlob {
        file_path: String,
        mime_type: String,
        #[serde(default)]
        group_id: Option<GroupId>,
    },
    DownloadBlob {
        blob_hash: BlobHash,
        destination_path: String,
    },
    ListCustomEmotes {
        group_id: GroupId,
    },
    AddCustomEmote {
        group_id: GroupId,
        name: String,
        blob_hash: BlobHash,
        animated: bool,
        mime_type: String,
    },
    JoinVoiceChannel {
        group_id: GroupId,
        channel_id: ChannelId,
    },
    LeaveVoiceChannel,
    SetVoiceState {
        muted: bool,
        deafened: bool,
    },
    GetVoicePresence {
        group_id: GroupId,
    },
    StartScreenShare {
        target_id: String,
        fps: u8,
        max_bitrate_kbps: u32,
        capture_audio: bool,
    },
    StopScreenShare,
    Shutdown,
    // --- Phase 2/3/4 additive media, soundboard, storage & pairing requests ---
    ListAudioDevices,
    GetVoiceConfig,
    UpdateVoiceConfig(VoiceConfig),
    SetPeerVolume {
        peer_id: PeerId,
        volume: f32,
    },
    SetPttActive(bool),
    ListCaptureSources,
    StartScreenShareWithConfig {
        group_id: GroupId,
        channel_id: ChannelId,
        config: ScreenShareConfig,
    },
    WatchStream {
        group_id: GroupId,
        channel_id: ChannelId,
        streamer_peer_id: PeerId,
        capabilities: ViewerCodecCapabilities,
    },
    StopWatchingStream,
    GetStreamStats,
    ListSoundboardClips {
        group_id: GroupId,
    },
    PlaySoundboardClip {
        group_id: GroupId,
        clip_id: String,
    },
    AddSoundboardClip {
        group_id: GroupId,
        name: String,
        file_path: String,
        is_join_sound: bool,
    },
    GetStorageQuota {
        group_id: GroupId,
    },
    UpdateStorageQuota {
        group_id: GroupId,
        max_cache_bytes: u64,
        max_blob_age_days: u32,
    },
    ClearGroupBlobCache {
        group_id: GroupId,
    },
    GenerateLinkPreview {
        url: String,
    },
    CreateDevicePairingChallenge,
    CompleteDevicePairing {
        code: String,
        device_name: String,
    },
    // --- Encryption-at-rest, app passcode lock & MITM safety number verification ---
    GetLockStatus,
    EnablePasscode {
        passcode: String,
        auto_lock_minutes: u32,
    },
    ChangePasscode {
        current_passcode: String,
        new_passcode: String,
    },
    DisablePasscode {
        current_passcode: String,
    },
    SetAutoLockMinutes {
        minutes: u32,
    },
    LockApp,
    UnlockApp {
        passcode: String,
    },
    TouchActivity,
    GetPeerSafetyNumber {
        peer_id: PeerId,
    },
    SetPeerVerified {
        peer_id: PeerId,
        verified: bool,
    },
}

/// Response returned from `truongchat-daemon` to the Tauri UI shell.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DaemonResponse {
    Pong {
        protocol_version: u32,
        timestamp_ms: u64,
    },
    Status(DaemonStatus),
    Identity(LocalIdentitySummary),
    RecoveryBundle(IdentityRecoveryBundle),
    Groups(Vec<GroupSummary>),
    GroupCreated(GroupSummary),
    InviteTicket {
        ticket: String,
        expires_at_ms: u64,
    },
    Channels(Vec<ChannelMeta>),
    ChannelCreated(ChannelMeta),
    Members(Vec<MemberRecord>),
    Messages {
        messages: Vec<ChatMessage>,
        has_more: bool,
    },
    MessageSent(ChatMessage),
    SearchResults(Vec<SearchResult>),
    BlobUploaded(AttachmentMeta),
    BlobDownloadStarted {
        blob_hash: BlobHash,
    },
    CustomEmotes(Vec<CustomEmote>),
    VoiceJoined(VoicePresenceSnapshot),
    VoicePresence(Vec<VoicePresenceSnapshot>),
    Ack,
    Error {
        code: String,
        message: String,
    },
    // --- Phase 2/3/4 additive media, soundboard, storage & pairing responses ---
    AudioDevices(Vec<AudioDeviceInfo>),
    VoiceConfig(VoiceConfig),
    CaptureSources(Vec<CaptureSourceInfo>),
    StreamStats(Option<StreamStatsSnapshot>),
    RelayTree(Option<RelayTreeSnapshot>),
    SoundboardClips(Vec<SoundboardClip>),
    StorageQuota(StorageQuotaConfig),
    LinkPreview(Option<LinkPreview>),
    DevicePairing(DevicePairingChallenge),
    // --- Encryption-at-rest, app passcode lock & MITM safety number verification ---
    LockStatus(AppLockStatus),
    PeerSafetyNumber(PeerSafetyNumber),
}

/// Asynchronous push event streamed from `truongchat-daemon` to connected UI clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DaemonEvent {
    StatusChanged(DaemonStatus),
    GroupUpdated(GroupSummary),
    GroupRemoved {
        group_id: GroupId,
    },
    ChannelUpdated(ChannelMeta),
    ChannelRemoved {
        group_id: GroupId,
        channel_id: ChannelId,
    },
    MemberUpdated {
        group_id: GroupId,
        member: MemberRecord,
    },
    MessageReceived(ChatMessage),
    MessageEdited(ChatMessage),
    MessageDeleted {
        group_id: GroupId,
        channel_id: ChannelId,
        message_id: MessageId,
    },
    ReactionChanged(ReactionUpdate),
    TypingChanged {
        group_id: GroupId,
        channel_id: ChannelId,
        peer_id: PeerId,
        is_typing: bool,
    },
    PresenceChanged {
        group_id: GroupId,
        peer_id: PeerId,
        status: UserStatus,
        status_text: Option<String>,
    },
    VoicePresenceChanged(VoicePresenceSnapshot),
    PeerMetricsUpdated {
        group_id: GroupId,
        metrics: Vec<PeerNetworkMetrics>,
    },
    BlobProgress(BlobTransferProgress),
    EpochRotated {
        group_id: GroupId,
        epoch_id: EpochId,
    },
    // --- Phase 2/3/4 additive media & soundboard events ---
    AudioLevels(Vec<PeerAudioLevel>),
    AudioDeviceChanged(Vec<AudioDeviceInfo>),
    RelayTreeUpdated(RelayTreeSnapshot),
    StreamStatsUpdated(StreamStatsSnapshot),
    SoundboardPlayed {
        group_id: GroupId,
        clip_id: String,
        played_by: PeerId,
    },
    // --- Encryption-at-rest, app passcode lock & MITM safety number verification ---
    AppLocked,
    AppUnlocked(AppLockStatus),
    PeerVerificationChanged {
        peer_id: PeerId,
        verified: bool,
    },
}

/// Correlated RPC request frame over local IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcRequestFrame {
    pub request_id: u64,
    pub request: DaemonRequest,
}

/// Correlated RPC response frame over local IPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IpcResponseFrame {
    pub request_id: u64,
    pub response: DaemonResponse,
}

/// Framed message multiplexed over a local `interprocess` IPC stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IpcWireMessage {
    Request(IpcRequestFrame),
    Response(IpcResponseFrame),
    Event(DaemonEvent),
}
