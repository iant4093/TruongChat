/**
 * Strict TypeScript mirror of `crates/protocol` IPC, domain, and wire types.
 *
 * Serialization matches Rust `serde_json` defaults (standard externally-tagged enums,
 * transparent string/number IDs, and snake_case field names).
 */

export const PROTOCOL_VERSION = 1 as const;
export const MAX_GROUP_MEMBERS = 10 as const;
export const MAX_MESSAGE_BYTES = 16 * 1024;
export const MAX_ATTACHMENTS_PER_MESSAGE = 10;
export const MAX_EMOTE_NAME_LEN = 32;
export const MAX_LINK_PREVIEW_THUMB_BYTES = 64 * 1024;
export const INVITE_TICKET_PREFIX = 'truongchat://invite/' as const;

// ---------------------------------------------------------------------------
// Binary Loopback WebSocket Video Frame Wire Spec (`TCV1`)
// ---------------------------------------------------------------------------

/** Magic bytes `"TCV1"` (`[0x54, 0x43, 0x56, 0x31]`) at bytes 0..4 of a loopback WS frame. */
export const LOOPBACK_VIDEO_MAGIC = [0x54, 0x43, 0x56, 0x31] as const;
/** Little-endian u32 representation of `"TCV1"` for fast DataView checks. */
export const LOOPBACK_VIDEO_MAGIC_U32_LE = 0x31564354 as const;
export const LOOPBACK_VIDEO_VERSION = 1 as const;
/** Fixed little-endian header size in bytes (followed by raw Annex-B / OBU payload). */
export const LOOPBACK_VIDEO_HEADER_BYTES = 32 as const;

export const LOOPBACK_CODEC_H264 = 0 as const;
export const LOOPBACK_CODEC_HEVC = 1 as const;
export const LOOPBACK_CODEC_AV1 = 2 as const;

export const LOOPBACK_FLAG_KEYFRAME = 0x01 as const;
export const LOOPBACK_FLAG_FALLBACK_1080P = 0x02 as const;

export const VOICE_DATAGRAM_MAGIC = [0x54, 0x43, 0x56, 0x4f] as const;
export const VOICE_DATAGRAM_VERSION = 1 as const;
export const VOICE_DATAGRAM_HEADER_BYTES = 20 as const;
export const VOICE_FLAG_STEREO = 0x01 as const;
export const VOICE_FLAG_DTX = 0x02 as const;
export const VOICE_FLAG_APP_AUDIO = 0x04 as const;

// ---------------------------------------------------------------------------
// Strongly-typed IDs (transparent strings / numbers on the wire)
// ---------------------------------------------------------------------------

export type GroupId = string;
export type ChannelId = string;
export type MessageId = string;
export type DeviceId = string;
/** 64-char lowercase hex encoding of a 32-byte Ed25519 public key. */
export type PeerId = string;
/** 64-char lowercase hex encoding of a 32-byte X25519 public key. */
export type X25519PublicKey = string;
/** 128-char lowercase hex encoding of a 64-byte Ed25519 signature. */
export type SignatureHex = string;
/** 64-char lowercase hex encoding of a 32-byte BLAKE3 content hash. */
export type BlobHash = string;
/** Monotonically increasing group encryption epoch counter. */
export type EpochId = number;

export interface ShardKey {
  group_id: GroupId;
  channel_id: ChannelId;
  /** Monthly shard suffix formatted as `YYYY-MM` (UTC). */
  year_month: string;
}

// ---------------------------------------------------------------------------
// Identity & Multi-Device
// ---------------------------------------------------------------------------

export type UserStatus = 'Online' | 'Idle' | 'DoNotDisturb' | 'Offline';

export interface UserProfile {
  display_name: string;
  status: UserStatus;
  status_text: string | null;
  avatar_blob: BlobHash | null;
  banner_blob: BlobHash | null;
  group_nicknames: Record<GroupId, string>;
}

export interface DeviceRecord {
  device_id: DeviceId;
  device_name: string;
  platform: string;
  ed25519_pubkey: PeerId;
  x25519_pubkey: X25519PublicKey;
  added_at_ms: number;
  last_seen_ms: number;
  revoked: boolean;
  owner_signature: SignatureHex;
}

export interface IdentityRecoveryBundle {
  version: number;
  peer_id: PeerId;
  kdf_salt: number[];
  kdf_m_cost_kib: number;
  kdf_t_cost: number;
  kdf_p_cost: number;
  nonce: number[];
  ciphertext: number[];
  created_at_ms: number;
}

export interface LocalIdentitySummary {
  peer_id: PeerId;
  device_id: DeviceId;
  x25519_pubkey: X25519PublicKey;
  profile: UserProfile;
  devices: DeviceRecord[];
}

// ---------------------------------------------------------------------------
// Groups, Channels & Members
// ---------------------------------------------------------------------------

export interface GroupSummary {
  id: GroupId;
  name: string;
  description: string | null;
  icon_blob: BlobHash | null;
  current_epoch: EpochId;
  member_count: number;
  unread_count: number;
  mention_count: number;
  created_at_ms: number;
}

export type ChannelKind = 'Text' | 'Voice';

export interface ChannelMeta {
  id: ChannelId;
  group_id: GroupId;
  name: string;
  topic: string | null;
  kind: ChannelKind;
  position: number;
  created_at_ms: number;
  archived: boolean;
}

export type MemberRole = 'Member' | 'Moderator' | 'Admin' | 'Owner';

export interface MemberRecord {
  peer_id: PeerId;
  x25519_pubkey: X25519PublicKey;
  role: MemberRole;
  profile: UserProfile;
  joined_at_ms: number;
  revoked: boolean;
  revoked_at_ms: number | null;
  devices: DeviceRecord[];
}

// ---------------------------------------------------------------------------
// Messages, Attachments, Link Previews, Reactions & Custom Emotes
// ---------------------------------------------------------------------------

export interface AttachmentMeta {
  blob_hash: BlobHash;
  filename: string;
  mime_type: string;
  size_bytes: number;
  width: number | null;
  height: number | null;
  blurhash: string | null;
  thumb_blob_hash: BlobHash | null;
  seeder_count: number;
}

/** Sender-generated link preview only; receivers never fetch preview URLs. */
export interface LinkPreview {
  url: string;
  title: string | null;
  description: string | null;
  site_name: string | null;
  thumb_data_url: string | null;
}

export interface ReactionSummary {
  emoji: string;
  emote_id: string | null;
  reactors: PeerId[];
}

export interface ReactionUpdate {
  group_id: GroupId;
  channel_id: ChannelId;
  message_id: MessageId;
  emoji: string;
  emote_id: string | null;
  reactor_id: PeerId;
  added: boolean;
  timestamp_ms: number;
}

export interface CustomEmote {
  id: string;
  group_id: GroupId;
  name: string;
  blob_hash: BlobHash;
  animated: boolean;
  mime_type: string;
  uploader_id: PeerId;
  created_at_ms: number;
}

export interface ChatMessage {
  id: MessageId;
  group_id: GroupId;
  channel_id: ChannelId;
  author_id: PeerId;
  timestamp_ms: number;
  content: string;
  edited_at_ms: number | null;
  deleted: boolean;
  reply_to: MessageId | null;
  attachments: AttachmentMeta[];
  link_preview: LinkPreview | null;
  reactions: ReactionSummary[];
  pinned: boolean;
}

// ---------------------------------------------------------------------------
// Security, Capabilities, Invites & Voice Roster
// ---------------------------------------------------------------------------

export type CapabilityMutation =
  | { CreateChannel: { channel: ChannelMeta } }
  | { DeleteChannel: { channel_id: ChannelId } }
  | {
      UpdateChannel: {
        channel_id: ChannelId;
        name: string | null;
        topic: string | null;
        position: number | null;
      };
    }
  | { SetRole: { target_peer: PeerId; role: MemberRole } }
  | {
      KickAndRevoke: {
        target_peer: PeerId;
        next_epoch: EpochId;
        reason: string | null;
      };
    }
  | {
      RebindIdentity: {
        old_peer: PeerId;
        new_peer: PeerId;
        new_x25519_pubkey: X25519PublicKey;
      };
    }
  | {
      UpdateGroupMeta: {
        name: string | null;
        description: string | null;
        icon_blob: BlobHash | null;
      };
    }
  | { AddMember: { member: MemberRecord } };

export interface SignedCapability {
  id: string;
  group_id: GroupId;
  epoch_id: EpochId;
  issuer_peer_id: PeerId;
  issued_at_ms: number;
  mutation: CapabilityMutation;
  signature: SignatureHex;
}

export interface WrappedEpochKey {
  recipient_peer_id: PeerId;
  recipient_x25519_pubkey: X25519PublicKey;
  ephemeral_x25519_pubkey: X25519PublicKey;
  nonce: number[];
  wrapped_key_ciphertext: number[];
}

export interface EpochKeyBundle {
  group_id: GroupId;
  epoch_id: EpochId;
  issuer_peer_id: PeerId;
  issued_at_ms: number;
  wrapped_keys: WrappedEpochKey[];
  signature: SignatureHex;
}

export interface BootstrapPeer {
  peer_id: PeerId;
  relay_url: string | null;
  direct_addrs: string[];
}

export interface InviteTicket {
  version: number;
  group_id: GroupId;
  group_name: string;
  invite_secret: number[];
  expires_at_ms: number;
  inviter_peer_id: PeerId;
  admin_sig: SignatureHex;
  bootstrap_peers: BootstrapPeer[];
}

export interface VoiceRosterEntry {
  peer_id: PeerId;
  channel_id: ChannelId;
  muted: boolean;
  deafened: boolean;
  speaking: boolean;
  screen_sharing: boolean;
  screen_fps: number | null;
  screen_resolution: string | null;
  joined_at_ms: number;
}

export interface AppLockStatus {
  enabled: boolean;
  locked: boolean;
  auto_lock_minutes: number;
  failed_attempts: number;
  retry_after_ms: number;
  storage_encrypted_at_rest: boolean;
}

export interface PeerSafetyNumber {
  peer_id: PeerId;
  fingerprint: string;
  formatted_groups: string[];
  verified: boolean;
  verified_at_ms: number | null;
}

// ---------------------------------------------------------------------------
// Daemon <-> UI IPC Contracts
// ---------------------------------------------------------------------------

export type ConnectionHealth = 'Offline' | 'Connecting' | 'Relayed' | 'DirectMesh';

export interface DaemonStatus {
  running: boolean;
  protocol_version: number;
  peer_id: PeerId;
  device_id: DeviceId;
  health: ConnectionHealth;
  connected_peers: number;
  active_groups: number;
  uptime_secs: number;
  relay_url: string | null;
}

export type BlobTransferDirection = 'Upload' | 'Download';

export type BlobTransferState = 'Queued' | 'Transferring' | 'Completed' | 'Failed' | 'Unavailable';

export interface BlobTransferProgress {
  blob_hash: BlobHash;
  filename: string;
  direction: BlobTransferDirection;
  state: BlobTransferState;
  bytes_transferred: number;
  total_bytes: number;
  seeder_count: number;
  error: string | null;
}

export interface SearchResult {
  message: ChatMessage;
  snippet: string;
  rank: number;
}

export interface VoicePresenceSnapshot {
  group_id: GroupId;
  channel_id: ChannelId;
  participants: VoiceRosterEntry[];
  active_screen_sharer: PeerId | null;
  loopback_ws_url: string | null;
  loopback_ws_token: string | null;
}

export interface PeerNetworkMetrics {
  peer_id: PeerId;
  direct: boolean;
  rtt_ms: number | null;
  packet_loss_pct: number;
  audio_bitrate_kbps: number;
  video_bitrate_kbps: number;
}

// ---------------------------------------------------------------------------
// Phase 2/3/4 Audio, Video 4K60, MoQ Relay Tree, Soundboard & Pairing Types
// ---------------------------------------------------------------------------

export interface AudioDeviceInfo {
  id: string;
  name: string;
  is_input: boolean;
  is_default: boolean;
  is_bluetooth_hfp: boolean;
  sample_rate_hz: number;
  channels: number;
}

export type NoiseSuppressionMode = 'Off' | 'RnNoise' | 'Studio';

export interface VoiceConfig {
  input_device_id: string | null;
  output_device_id: string | null;
  input_gain: number;
  output_gain: number;
  bitrate_kbps: number;
  stereo_music_mode: boolean;
  noise_suppression: NoiseSuppressionMode;
  echo_cancellation: boolean;
  ptt_enabled: boolean;
  ptt_keybind: string | null;
  duck_screen_share_pct: number;
}

export interface VoiceDatagramPacket {
  version: number;
  flags: number;
  sequence: number;
  timestamp_samples: number;
  epoch_id: number;
  sender_ssrc: number;
  opus_payload: number[];
}

export interface PeerAudioLevel {
  peer_id: PeerId;
  rms_db: number;
  is_speaking: boolean;
}

export type VideoCodec = 'Av1' | 'Hevc' | 'H264';

export type CaptureSourceKind = 'Display' | 'Window' | 'Application';

export interface CaptureSourceInfo {
  id: string;
  name: string;
  kind: CaptureSourceKind;
  width: number;
  height: number;
  is_hdr: boolean;
  pid: number | null;
}

export type StreamQualityRung = 'Primary4k60' | 'Fallback1080p60';

export interface ScreenShareConfig {
  source_id: string;
  include_app_audio: boolean;
  target_fps: number;
  max_bitrate_kbps: number;
  preferred_codec: VideoCodec;
  hdr_to_sdr: boolean;
}

export interface ViewerCodecCapabilities {
  supports_av1_hw: boolean;
  supports_hevc_hw: boolean;
  supports_h264_hw: boolean;
  max_width: number;
  max_height: number;
}

export interface RelayTelemetry {
  peer_id: PeerId;
  upload_mbps: number;
  rtt_to_streamer_ms: number;
  loss_pct: number;
  is_relayed: boolean;
  timestamp_ms: number;
}

export interface RelayTreeNode {
  peer_id: PeerId;
  parent_peer_id: PeerId | null;
  backup_parent_id: PeerId | null;
  hop_depth: number;
  is_leaf_pinned: boolean;
  active_rung: StreamQualityRung;
}

export interface RelayTreeSnapshot {
  streamer_peer_id: PeerId;
  group_id: GroupId;
  channel_id: ChannelId;
  nodes: RelayTreeNode[];
  generation: number;
}

export interface EncodedVideoFrame {
  track_rung: StreamQualityRung;
  gop_id: number;
  frame_index: number;
  is_keyframe: boolean;
  codec: VideoCodec;
  width: number;
  height: number;
  pts_us: number;
  data: number[];
}

export interface StreamStatsSnapshot {
  codec: VideoCodec;
  width: number;
  height: number;
  fps: number;
  bitrate_kbps: number;
  hop_depth: number;
  rtt_ms: number;
  packet_loss_pct: number;
  jitter_ms: number;
  dropped_gops: number;
  active_rung: StreamQualityRung;
  decoder_backend: string;
}

export interface LoopbackVideoPacket {
  version: number;
  codec: VideoCodec;
  is_keyframe: boolean;
  is_fallback_1080p: boolean;
  width: number;
  height: number;
  gop_id: number;
  pts_us: bigint;
  audio_clock_offset_us: bigint;
  /** Zero-copy view into the raw Annex-B / OBU payload bytes starting at byte offset 32. */
  payload: Uint8Array;
}

/**
 * Parses a 32-byte `TCV1` little-endian binary loopback WebSocket frame without copying the payload.
 * Returns `null` if the buffer is truncated, has invalid magic/version, or an unknown codec byte.
 */
export function parseLoopbackVideoPacket(buffer: ArrayBuffer): LoopbackVideoPacket | null {
  if (buffer.byteLength < LOOPBACK_VIDEO_HEADER_BYTES) return null;
  const view = new DataView(buffer);
  if (view.getUint32(0, true) !== LOOPBACK_VIDEO_MAGIC_U32_LE) return null;
  const version = view.getUint8(4);
  if (version !== LOOPBACK_VIDEO_VERSION) return null;
  const codecByte = view.getUint8(5);
  let codec: VideoCodec;
  if (codecByte === LOOPBACK_CODEC_H264) {
    codec = 'H264';
  } else if (codecByte === LOOPBACK_CODEC_HEVC) {
    codec = 'Hevc';
  } else if (codecByte === LOOPBACK_CODEC_AV1) {
    codec = 'Av1';
  } else {
    return null;
  }
  const flags = view.getUint8(6);
  return {
    version,
    codec,
    is_keyframe: (flags & LOOPBACK_FLAG_KEYFRAME) !== 0,
    is_fallback_1080p: (flags & LOOPBACK_FLAG_FALLBACK_1080P) !== 0,
    width: view.getUint16(8, true),
    height: view.getUint16(10, true),
    gop_id: view.getUint32(12, true),
    pts_us: view.getBigUint64(16, true),
    audio_clock_offset_us: view.getBigInt64(24, true),
    payload: new Uint8Array(buffer, LOOPBACK_VIDEO_HEADER_BYTES),
  };
}

export interface SoundboardClip {
  id: string;
  group_id: GroupId;
  name: string;
  blob_hash: BlobHash;
  duration_ms: number;
  volume: number;
  is_join_sound: boolean;
}

export interface StorageQuotaConfig {
  max_cache_bytes: number;
  max_blob_age_days: number;
  used_cache_bytes: number;
  pinned_bytes: number;
}

export interface DevicePairingChallenge {
  code: string;
  device_name: string;
  expires_at_ms: number;
}

export type DaemonRequest =
  | 'Ping'
  | 'GetStatus'
  | 'GetIdentity'
  | { UpdateProfile: { profile: UserProfile } }
  | { ExportRecoveryBundle: { passphrase: string } }
  | { ImportRecoveryBundle: { bundle: IdentityRecoveryBundle; passphrase: string } }
  | 'ListGroups'
  | { CreateGroup: { name: string; description: string | null } }
  | { JoinGroupByTicket: { ticket: string } }
  | { CreateInviteTicket: { group_id: GroupId; ttl_secs: number } }
  | { LeaveGroup: { group_id: GroupId } }
  | { ListChannels: { group_id: GroupId } }
  | {
      CreateChannel: {
        group_id: GroupId;
        name: string;
        kind: ChannelKind;
        topic: string | null;
      };
    }
  | { DeleteChannel: { group_id: GroupId; channel_id: ChannelId } }
  | { ListMembers: { group_id: GroupId } }
  | { SetMemberRole: { group_id: GroupId; target_peer: PeerId; role: MemberRole } }
  | { KickMember: { group_id: GroupId; target_peer: PeerId; reason: string | null } }
  | {
      GetMessages: {
        group_id: GroupId;
        channel_id: ChannelId;
        before_timestamp_ms: number | null;
        limit: number;
      };
    }
  | {
      SendMessage: {
        group_id: GroupId;
        channel_id: ChannelId;
        content: string;
        reply_to: MessageId | null;
        attachments: AttachmentMeta[];
        link_preview: LinkPreview | null;
      };
    }
  | {
      EditMessage: {
        group_id: GroupId;
        channel_id: ChannelId;
        message_id: MessageId;
        new_content: string;
      };
    }
  | { DeleteMessage: { group_id: GroupId; channel_id: ChannelId; message_id: MessageId } }
  | {
      ToggleReaction: {
        group_id: GroupId;
        channel_id: ChannelId;
        message_id: MessageId;
        emoji: string;
        emote_id: string | null;
      };
    }
  | {
      SetPinnedMessage: {
        group_id: GroupId;
        channel_id: ChannelId;
        message_id: MessageId;
        pinned: boolean;
      };
    }
  | { SendTyping: { group_id: GroupId; channel_id: ChannelId; is_typing: boolean } }
  | {
      SearchMessages: {
        group_id: GroupId;
        channel_id: ChannelId | null;
        query: string;
        limit: number;
      };
    }
  | { UploadBlob: { file_path: string; mime_type: string; group_id?: GroupId | null } }
  | { DownloadBlob: { blob_hash: BlobHash; destination_path: string } }
  | { ListCustomEmotes: { group_id: GroupId } }
  | {
      AddCustomEmote: {
        group_id: GroupId;
        name: string;
        blob_hash: BlobHash;
        animated: boolean;
        mime_type: string;
      };
    }
  | { JoinVoiceChannel: { group_id: GroupId; channel_id: ChannelId } }
  | 'LeaveVoiceChannel'
  | { SetVoiceState: { muted: boolean; deafened: boolean } }
  | { GetVoicePresence: { group_id: GroupId } }
  | {
      StartScreenShare: {
        target_id: string;
        fps: number;
        max_bitrate_kbps: number;
        capture_audio: boolean;
      };
    }
  | 'StopScreenShare'
  | 'Shutdown'
  // Phase 2/3/4 additive media, soundboard, storage & pairing requests
  | 'ListAudioDevices'
  | 'GetVoiceConfig'
  | { UpdateVoiceConfig: VoiceConfig }
  | { SetPeerVolume: { peer_id: PeerId; volume: number } }
  | { SetPttActive: boolean }
  | 'ListCaptureSources'
  | {
      StartScreenShareWithConfig: {
        group_id: GroupId;
        channel_id: ChannelId;
        config: ScreenShareConfig;
      };
    }
  | {
      WatchStream: {
        group_id: GroupId;
        channel_id: ChannelId;
        streamer_peer_id: PeerId;
        capabilities: ViewerCodecCapabilities;
      };
    }
  | 'StopWatchingStream'
  | 'GetStreamStats'
  | { ListSoundboardClips: { group_id: GroupId } }
  | { PlaySoundboardClip: { group_id: GroupId; clip_id: string } }
  | {
      AddSoundboardClip: {
        group_id: GroupId;
        name: string;
        file_path: string;
        is_join_sound: boolean;
      };
    }
  | { GetStorageQuota: { group_id: GroupId } }
  | {
      UpdateStorageQuota: {
        group_id: GroupId;
        max_cache_bytes: number;
        max_blob_age_days: number;
      };
    }
  | { ClearGroupBlobCache: { group_id: GroupId } }
  | { GenerateLinkPreview: { url: string } }
  | 'CreateDevicePairingChallenge'
  | { CompleteDevicePairing: { code: string; device_name: string } }
  // Encryption-at-rest, app passcode lock & MITM safety number verification
  | 'GetLockStatus'
  | { EnablePasscode: { passcode: string; auto_lock_minutes: number } }
  | { ChangePasscode: { current_passcode: string; new_passcode: string } }
  | { DisablePasscode: { current_passcode: string } }
  | { SetAutoLockMinutes: { minutes: number } }
  | 'LockApp'
  | { UnlockApp: { passcode: string } }
  | 'TouchActivity'
  | { GetPeerSafetyNumber: { peer_id: PeerId } }
  | { SetPeerVerified: { peer_id: PeerId; verified: boolean } };

export type DaemonResponse =
  | { Pong: { protocol_version: number; timestamp_ms: number } }
  | { Status: DaemonStatus }
  | { Identity: LocalIdentitySummary }
  | { RecoveryBundle: IdentityRecoveryBundle }
  | { Groups: GroupSummary[] }
  | { GroupCreated: GroupSummary }
  | { InviteTicket: { ticket: string; expires_at_ms: number } }
  | { Channels: ChannelMeta[] }
  | { ChannelCreated: ChannelMeta }
  | { Members: MemberRecord[] }
  | { Messages: { messages: ChatMessage[]; has_more: boolean } }
  | { MessageSent: ChatMessage }
  | { SearchResults: SearchResult[] }
  | { BlobUploaded: AttachmentMeta }
  | { BlobDownloadStarted: { blob_hash: BlobHash } }
  | { CustomEmotes: CustomEmote[] }
  | { VoiceJoined: VoicePresenceSnapshot }
  | { VoicePresence: VoicePresenceSnapshot[] }
  | 'Ack'
  | { Error: { code: string; message: string } }
  // Phase 2/3/4 additive media, soundboard, storage & pairing responses
  | { AudioDevices: AudioDeviceInfo[] }
  | { VoiceConfig: VoiceConfig }
  | { CaptureSources: CaptureSourceInfo[] }
  | { StreamStats: StreamStatsSnapshot | null }
  | { RelayTree: RelayTreeSnapshot | null }
  | { SoundboardClips: SoundboardClip[] }
  | { StorageQuota: StorageQuotaConfig }
  | { LinkPreview: LinkPreview | null }
  | { DevicePairing: DevicePairingChallenge }
  // Encryption-at-rest, app passcode lock & MITM safety number verification
  | { LockStatus: AppLockStatus }
  | { PeerSafetyNumber: PeerSafetyNumber };

export type DaemonEvent =
  | { StatusChanged: DaemonStatus }
  | { GroupUpdated: GroupSummary }
  | { GroupRemoved: { group_id: GroupId } }
  | { ChannelUpdated: ChannelMeta }
  | { ChannelRemoved: { group_id: GroupId; channel_id: ChannelId } }
  | { MemberUpdated: { group_id: GroupId; member: MemberRecord } }
  | { MessageReceived: ChatMessage }
  | { MessageEdited: ChatMessage }
  | { MessageDeleted: { group_id: GroupId; channel_id: ChannelId; message_id: MessageId } }
  | { ReactionChanged: ReactionUpdate }
  | {
      TypingChanged: {
        group_id: GroupId;
        channel_id: ChannelId;
        peer_id: PeerId;
        is_typing: boolean;
      };
    }
  | {
      PresenceChanged: {
        group_id: GroupId;
        peer_id: PeerId;
        status: UserStatus;
        status_text: string | null;
      };
    }
  | { VoicePresenceChanged: VoicePresenceSnapshot }
  | { PeerMetricsUpdated: { group_id: GroupId; metrics: PeerNetworkMetrics[] } }
  | { BlobProgress: BlobTransferProgress }
  | { EpochRotated: { group_id: GroupId; epoch_id: EpochId } }
  // Phase 2/3/4 additive media & soundboard events
  | { AudioLevels: PeerAudioLevel[] }
  | { AudioDeviceChanged: AudioDeviceInfo[] }
  | { RelayTreeUpdated: RelayTreeSnapshot }
  | { StreamStatsUpdated: StreamStatsSnapshot }
  | { SoundboardPlayed: { group_id: GroupId; clip_id: string; played_by: PeerId } }
  // Encryption-at-rest, app passcode lock & MITM safety number verification
  | 'AppLocked'
  | { AppUnlocked: AppLockStatus }
  | { PeerVerificationChanged: { peer_id: PeerId; verified: boolean } };

export interface IpcRequestFrame {
  request_id: number;
  request: DaemonRequest;
}

export interface IpcResponseFrame {
  request_id: number;
  response: DaemonResponse;
}

export type IpcWireMessage =
  { Request: IpcRequestFrame } | { Response: IpcResponseFrame } | { Event: DaemonEvent };
