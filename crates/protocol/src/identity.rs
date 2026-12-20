//! Identity, profile, multi-device authorization, and recovery bundle types.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::ids::{BlobHash, DeviceId, GroupId, PeerId, SignatureHex, X25519PublicKey};

/// Online presence status reported by a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UserStatus {
    Online,
    Idle,
    DoNotDisturb,
    #[default]
    Offline,
}

/// Public profile metadata synced across groups.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UserProfile {
    pub display_name: String,
    pub status: UserStatus,
    pub status_text: Option<String>,
    pub avatar_blob: Option<BlobHash>,
    pub banner_blob: Option<BlobHash>,
    /// Optional per-group nickname overrides keyed by `GroupId`.
    pub group_nicknames: BTreeMap<GroupId, String>,
}

impl UserProfile {
    /// Returns the per-group nickname when set, falling back to `display_name`.
    pub fn effective_name(&self, group_id: &GroupId) -> &str {
        self.group_nicknames
            .get(group_id)
            .map(String::as_str)
            .filter(|nick| !nick.trim().is_empty())
            .unwrap_or(&self.display_name)
    }
}

/// An authorized secondary or primary device signed by the user's root Ed25519 identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub device_id: DeviceId,
    pub device_name: String,
    /// Platform label (`"macos"`, `"windows"`, etc.).
    pub platform: String,
    pub ed25519_pubkey: PeerId,
    pub x25519_pubkey: X25519PublicKey,
    pub added_at_ms: u64,
    pub last_seen_ms: u64,
    pub revoked: bool,
    /// Root identity signature binding this device key to the owner's `PeerId`.
    pub owner_signature: SignatureHex,
}

/// Passphrase-encrypted export of a user's root Ed25519/X25519 identity material.
/// Uses Argon2id KDF + ChaCha20-Poly1305 AEAD.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityRecoveryBundle {
    pub version: u32,
    pub peer_id: PeerId,
    pub kdf_salt: Vec<u8>,
    pub kdf_m_cost_kib: u32,
    pub kdf_t_cost: u32,
    pub kdf_p_cost: u32,
    pub nonce: [u8; 12],
    pub ciphertext: Vec<u8>,
    pub created_at_ms: u64,
}

/// Non-secret summary of the local node's active identity exposed to the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalIdentitySummary {
    pub peer_id: PeerId,
    pub device_id: DeviceId,
    pub x25519_pubkey: X25519PublicKey,
    pub profile: UserProfile,
    pub devices: Vec<DeviceRecord>,
}
