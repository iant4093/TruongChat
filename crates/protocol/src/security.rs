//! Signed capability mutations, group epoch key rotation bundles, invite tickets, and gossip wire envelopes.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use crate::group::{ChannelMeta, MemberRecord, MemberRole};
use crate::identity::UserStatus;
use crate::ids::{
    BlobHash, ChannelId, DeviceId, EpochId, GroupId, PeerId, ShardKey, SignatureHex,
    X25519PublicKey,
};
use crate::{MAX_GROUP_MEMBERS, PROTOCOL_VERSION, ProtocolError};

/// Prefix used when serializing an [`InviteTicket`] for copy-paste sharing.
pub const INVITE_TICKET_PREFIX: &str = "truongchat://invite/";

/// Privileged group state mutations that MUST be cryptographically signed by an authorized role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CapabilityMutation {
    CreateChannel {
        channel: ChannelMeta,
    },
    DeleteChannel {
        channel_id: ChannelId,
    },
    UpdateChannel {
        channel_id: ChannelId,
        name: Option<String>,
        topic: Option<String>,
        position: Option<u32>,
    },
    SetRole {
        target_peer: PeerId,
        role: MemberRole,
    },
    KickAndRevoke {
        target_peer: PeerId,
        next_epoch: EpochId,
        reason: Option<String>,
    },
    RebindIdentity {
        old_peer: PeerId,
        new_peer: PeerId,
        new_x25519_pubkey: X25519PublicKey,
    },
    UpdateGroupMeta {
        name: Option<String>,
        description: Option<String>,
        icon_blob: Option<BlobHash>,
    },
    AddMember {
        member: MemberRecord,
    },
}

/// Ed25519-signed capability mutation envelope replicated across the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCapability {
    pub id: String,
    pub group_id: GroupId,
    pub epoch_id: EpochId,
    pub issuer_peer_id: PeerId,
    pub issued_at_ms: u64,
    pub mutation: CapabilityMutation,
    pub signature: SignatureHex,
}

/// One recipient's X25519 + ChaCha20-Poly1305 wrapped copy of a 32-byte group epoch key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrappedEpochKey {
    pub recipient_peer_id: PeerId,
    pub recipient_x25519_pubkey: X25519PublicKey,
    pub ephemeral_x25519_pubkey: X25519PublicKey,
    pub nonce: [u8; 12],
    pub wrapped_key_ciphertext: Vec<u8>,
}

/// Epoch key distribution bundle for up to [`MAX_GROUP_MEMBERS`] active group members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochKeyBundle {
    pub group_id: GroupId,
    pub epoch_id: EpochId,
    pub issuer_peer_id: PeerId,
    pub issued_at_ms: u64,
    pub wrapped_keys: Vec<WrappedEpochKey>,
    pub signature: SignatureHex,
}

impl EpochKeyBundle {
    /// Verifies structural invariants: non-empty, `<= MAX_GROUP_MEMBERS`, and unique recipients.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.wrapped_keys.is_empty() {
            return Err(ProtocolError::EmptyEpochBundle);
        }
        if self.wrapped_keys.len() > MAX_GROUP_MEMBERS {
            return Err(ProtocolError::GroupMemberLimitExceeded {
                count: self.wrapped_keys.len(),
                max: MAX_GROUP_MEMBERS,
            });
        }
        let mut seen = BTreeSet::new();
        for entry in &self.wrapped_keys {
            if !seen.insert(entry.recipient_peer_id.as_str()) {
                return Err(ProtocolError::DuplicateRecipient(
                    entry.recipient_peer_id.clone(),
                ));
            }
        }
        Ok(())
    }
}

/// Reachability hint embedded in an [`InviteTicket`] so a joiner can dial existing peers immediately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapPeer {
    pub peer_id: PeerId,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
}

/// Signed, time-limited, single-group invite ticket shared out-of-band.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteTicket {
    pub version: u32,
    pub group_id: GroupId,
    pub group_name: String,
    pub invite_secret: [u8; 32],
    pub expires_at_ms: u64,
    pub inviter_peer_id: PeerId,
    pub admin_sig: SignatureHex,
    pub bootstrap_peers: Vec<BootstrapPeer>,
}

impl InviteTicket {
    /// Encodes this invite ticket into a compact `truongchat://invite/<base64url>` string.
    pub fn encode_ticket(&self) -> Result<String, ProtocolError> {
        let bytes = postcard::to_allocvec(self).map_err(|e| ProtocolError::Codec(e.to_string()))?;
        Ok(format!(
            "{INVITE_TICKET_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(bytes)
        ))
    }

    /// Decodes an invite ticket string (accepting with or without the `truongchat://invite/` prefix).
    pub fn decode_ticket(raw: &str) -> Result<Self, ProtocolError> {
        let trimmed = raw.trim();
        let encoded = trimmed
            .strip_prefix(INVITE_TICKET_PREFIX)
            .unwrap_or(trimmed);
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|e| ProtocolError::InvalidInviteTicket(e.to_string()))?;
        let ticket: Self = postcard::from_bytes(&bytes)
            .map_err(|e| ProtocolError::InvalidInviteTicket(e.to_string()))?;
        if ticket.version != PROTOCOL_VERSION {
            return Err(ProtocolError::UnsupportedProtocolVersion {
                found: ticket.version,
                expected: PROTOCOL_VERSION,
            });
        }
        Ok(ticket)
    }

    /// Returns `true` if `now_ms` is past `expires_at_ms`.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }
}

/// Ephemeral voice-channel participant state broadcast over gossip and exposed to the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceRosterEntry {
    pub peer_id: PeerId,
    pub channel_id: ChannelId,
    pub muted: bool,
    pub deafened: bool,
    pub speaking: bool,
    pub screen_sharing: bool,
    pub screen_fps: Option<u8>,
    pub screen_resolution: Option<String>,
    pub joined_at_ms: u64,
}

/// Current state of the local app passcode lock and encryption-at-rest protection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AppLockStatus {
    pub enabled: bool,
    pub locked: bool,
    pub auto_lock_minutes: u32,
    pub failed_attempts: u32,
    pub retry_after_ms: u64,
    pub storage_encrypted_at_rest: bool,
}

/// Out-of-band MITM verification fingerprint / safety number for a remote peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSafetyNumber {
    pub peer_id: PeerId,
    pub fingerprint: String,
    pub formatted_groups: Vec<String>,
    pub verified: bool,
    pub verified_at_ms: Option<u64>,
}

/// Top-level wire frame carried over `iroh-gossip` topics and direct sync streams.
///
/// Uses standard externally-tagged enum serialization for full compatibility with both
/// `postcard` (wire) and `serde_json` (diagnostics/tests).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GossipFrame {
    VersionHandshake {
        protocol_version: u32,
        peer_id: PeerId,
        device_id: DeviceId,
        app_version: String,
    },
    EncryptedCrdtDelta {
        group_id: GroupId,
        shard: ShardKey,
        epoch_id: EpochId,
        sender_id: PeerId,
        nonce: [u8; 12],
        ciphertext: Vec<u8>,
    },
    CapabilityBroadcast {
        capability: SignedCapability,
    },
    EpochRotation {
        bundle: EpochKeyBundle,
    },
    TypingIndicator {
        group_id: GroupId,
        channel_id: ChannelId,
        peer_id: PeerId,
        is_typing: bool,
        timestamp_ms: u64,
    },
    PresenceHeartbeat {
        group_id: GroupId,
        peer_id: PeerId,
        status: UserStatus,
        status_text: Option<String>,
        timestamp_ms: u64,
    },
    VoiceRosterUpdate {
        group_id: GroupId,
        entries: Vec<VoiceRosterEntry>,
        timestamp_ms: u64,
    },
    SyncRequest {
        group_id: GroupId,
        shard: ShardKey,
        requester_id: PeerId,
        version_vector: Vec<u8>,
    },
    SyncResponse {
        group_id: GroupId,
        shard: ShardKey,
        epoch_id: EpochId,
        sender_id: PeerId,
        nonce: [u8; 12],
        encrypted_delta: Vec<u8>,
    },
}
