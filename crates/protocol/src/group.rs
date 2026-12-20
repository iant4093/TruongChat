//! Group, channel, role, and membership records.

use serde::{Deserialize, Serialize};

use crate::identity::{DeviceRecord, UserProfile};
use crate::ids::{BlobHash, ChannelId, EpochId, GroupId, PeerId, X25519PublicKey};

/// High-level group metadata displayed in the far-left group rail and group header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSummary {
    pub id: GroupId,
    pub name: String,
    pub description: Option<String>,
    pub icon_blob: Option<BlobHash>,
    pub current_epoch: EpochId,
    pub member_count: u8,
    pub unread_count: u32,
    pub mention_count: u32,
    pub created_at_ms: u64,
}

/// Whether a channel carries persistent CRDT text messages or real-time voice/screen-share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelKind {
    Text,
    Voice,
}

/// Metadata for a single channel inside a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelMeta {
    pub id: ChannelId,
    pub group_id: GroupId,
    pub name: String,
    pub topic: Option<String>,
    pub kind: ChannelKind,
    pub position: u32,
    pub created_at_ms: u64,
    pub archived: bool,
}

/// Role hierarchy enforced via signed capability mutations in the group CRDT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MemberRole {
    Member,
    Moderator,
    Admin,
    Owner,
}

impl MemberRole {
    pub fn rank(self) -> u8 {
        match self {
            Self::Member => 0,
            Self::Moderator => 1,
            Self::Admin => 2,
            Self::Owner => 3,
        }
    }

    pub fn can_manage_channels(self) -> bool {
        matches!(self, Self::Admin | Self::Owner)
    }

    pub fn can_manage_roles(self) -> bool {
        matches!(self, Self::Owner)
    }

    pub fn can_kick(self, target: Self) -> bool {
        matches!(self, Self::Moderator | Self::Admin | Self::Owner) && self.rank() > target.rank()
    }

    pub fn can_rotate_epoch(self) -> bool {
        matches!(self, Self::Moderator | Self::Admin | Self::Owner)
    }

    pub fn can_create_invite(self) -> bool {
        matches!(self, Self::Admin | Self::Owner)
    }
}

/// Persistent member record stored inside a group's membership CRDT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRecord {
    pub peer_id: PeerId,
    pub x25519_pubkey: X25519PublicKey,
    pub role: MemberRole,
    pub profile: UserProfile,
    pub joined_at_ms: u64,
    pub revoked: bool,
    pub revoked_at_ms: Option<u64>,
    pub devices: Vec<DeviceRecord>,
}
