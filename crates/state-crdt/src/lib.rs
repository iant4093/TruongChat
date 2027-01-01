//! Loro CRDT monthly-sharded state engine, identity/epoch crypto, media guards,
//! and SQLite WAL/FTS5 search projection for TruongChat.
//!
//! Uses a sparse container schema (one `LoroDoc` per `(group_id, channel_id, YYYY-MM)` shard)
//! with two-tier persistence: fast active Loro snapshots and gzip-compressed monthly
//! `ShallowSnapshot` archives suitable for `iroh-blobs`.

pub mod app_lock;
pub mod crdt;
pub mod crypto;
pub mod db;
pub mod identity;
pub mod key_recovery;
pub mod media_guard;
pub mod store;

pub use app_lock::{
    AT_REST_HEADER_BYTES, AT_REST_MAGIC, AT_REST_TEXT_PREFIX, AppVault,
    DEFAULT_STORAGE_KEY_ACCOUNT, MAX_AUTO_LOCK_MINUTES, MIN_PASSCODE_LEN, STORAGE_KEY_SERVICE,
    StorageKey, VAULT_FILENAME, VaultKdfParams, brute_force_cooldown_ms,
};
pub use crdt::{
    ChannelShardDoc, GroupCrdtDoc, previous_year_month, year_month_from_timestamp_ms,
    year_months_between,
};
pub use crypto::{
    BLOB_ENCRYPTED_HEADER_BYTES, BLOB_ENCRYPTED_MAGIC, BLOB_V2_ENCRYPTED_MAGIC,
    BLOB_V2_HEADER_BYTES, DEFAULT_BLOB_CHUNK_SIZE, EpochKey, GOSSIP_ENVELOPE_HEADER_BYTES,
    GOSSIP_ENVELOPE_MAGIC, MAX_BLOB_CHUNK_SIZE, compute_safety_number, constant_time_eq,
    create_epoch_key_bundle, create_invite_ticket, decode_and_verify_invite_ticket,
    decrypt_blob_bytes, decrypt_blob_stream, decrypt_crdt_delta, decrypt_delta_frame,
    decrypt_gossip_envelope, derive_blob_chunk_nonce, encrypt_blob_bytes, encrypt_blob_stream,
    encrypt_crdt_delta, encrypt_delta_frame, encrypt_gossip_envelope, invite_secret_digest,
    is_chunked_blob_v2, is_encrypted_blob, is_encrypted_gossip_envelope, peek_blob_epoch,
    peek_gossip_envelope_epoch, sign_capability, unwrap_epoch_key, verify_capability_signature,
    verify_epoch_key_bundle, verify_invite_ticket, wrap_epoch_key_for_recipient, zeroize_bytes,
};
pub use db::{BlobCacheEntry, KnownPeerRecord, StateDb};
pub use identity::{
    DEFAULT_KEYRING_SERVICE, FileSecretStore, KeyringSecretStore, KeyringWithFallbackStore,
    LOCAL_SECRETS_FILENAME, LocalIdentity, MemorySecretStore, SecretStore,
    derive_x25519_secret_bytes, uses_local_secret_file, verify_device_record,
    verify_peer_signature,
};
pub use key_recovery::{keychain_recovery_needed, recover_from_keychain};
pub use media_guard::{
    ImageDimensions, ImageFormat, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS,
    validate_media_mime_and_bytes,
};
pub use store::{
    DEFAULT_COMPACT_DELTA_BYTES, DEFAULT_COMPACT_DELTA_COUNT, DEFAULT_MAX_CACHED_SHARDS,
    StateStore, StateStoreConfig, StoreWriteMetrics, sweep_orphan_temp_files,
};

use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use truongchat_protocol::{MAX_GROUP_MEMBERS, PeerId};

/// Errors returned by the identity, crypto, CRDT, media guard, and SQLite layers.
#[derive(Debug, Error)]
pub enum StateCrdtError {
    #[error("protocol error: {0}")]
    Protocol(#[from] truongchat_protocol::ProtocolError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("codec error: {0}")]
    Codec(String),
    #[error("cryptographic error: {0}")]
    Crypto(String),
    #[error("secret store error: {0}")]
    SecretStore(String),
    #[error("crdt error: {0}")]
    Crdt(String),
    #[error("media rejected: {0}")]
    MediaGuard(String),
    #[error("authorization denied: {0}")]
    Unauthorized(String),
    #[error("group member limit reached (max {max})")]
    MemberLimitExceeded { max: usize },
    #[error("peer `{0}` is revoked")]
    RevokedPeer(PeerId),
    #[error("invite ticket expired")]
    ExpiredTicket,
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
}

/// Returns the enforced maximum active member limit per group.
pub const fn max_group_members() -> usize {
    MAX_GROUP_MEMBERS
}

/// Current wall-clock timestamp in Unix epoch milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
