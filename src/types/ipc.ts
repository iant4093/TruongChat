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
  | { UploadBlob: { file_path: string; mime_type: string } }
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
  | 'Shutdown';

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
  | { Error: { code: string; message: string } };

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
  | { EpochRotated: { group_id: GroupId; epoch_id: EpochId } };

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
