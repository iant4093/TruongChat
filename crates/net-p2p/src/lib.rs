//! Serverless P2P networking and unified service layer for TruongChat.
//!
//! Built on `iroh 1.7` (QUIC + hole-punching + relays), `iroh-gossip 0.103`,
//! `iroh-blobs 0.105`, and `truongchat-state-crdt` (Loro 1.21 CRDT + SQLite WAL/FTS5 +
//! Ed25519/X25519 identity & epoch crypto).

pub mod blobs;
pub mod gossip;
pub mod node;
pub mod service;
pub mod sync;

pub use blobs::{AuthorizedBlobsHandler, BlobManager, BlobStoreConfig, BlobTransferCallback};
pub use gossip::{
    EphemeralCache, GroupGossipHandle, VOICE_ROSTER_REFRESH, group_topic_id,
    process_incoming_gossip_frame,
};
pub use node::{
    P2pConfig, P2pNode, endpoint_addr_to_known_peer, endpoint_id_to_peer_id,
    known_peer_to_bootstrap_peer, known_peer_to_endpoint_addr, peer_id_to_endpoint_id,
};
pub use service::{
    DEFAULT_BLOB_MAX_AGE_MS, DEFAULT_BLOB_QUOTA_BYTES_PER_GROUP, DEFAULT_GC_INTERVAL,
    MaintenanceConfig, TruongP2pService,
};
pub use sync::{
    SYNC_ALPN, SYNC_COMPRESS_THRESHOLD_BYTES, SyncProtocolHandler, SyncRpcRequest, SyncRpcResponse,
    decode_sync_payload, encode_sync_payload, join_via_bootstrap_peer, perform_version_handshake,
    sync_group_snapshot_with_peer, sync_shard_with_peer, sync_shard_with_peer_messages,
};

use thiserror::Error;
use truongchat_protocol::{PROTOCOL_VERSION, PeerId};

/// Legacy top-level ALPN identifier kept for compatibility.
pub const TRUONGCHAT_ALPN: &[u8] = b"/truongchat/v1";

/// Errors returned by the P2P networking, gossip, blob transfer, and sync subsystems.
#[derive(Debug, Error)]
pub enum NetP2pError {
    #[error("protocol error: {0}")]
    Protocol(#[from] truongchat_protocol::ProtocolError),
    #[error("state error: {0}")]
    State(#[from] truongchat_state_crdt::StateCrdtError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("gossip error: {0}")]
    Gossip(String),
    #[error("blob error: {0}")]
    Blob(String),
    #[error("codec error: {0}")]
    Codec(String),
    #[error("protocol version skew: remote {remote}, local {local}")]
    VersionSkew { remote: u32, local: u32 },
    #[error("peer `{0}` is revoked")]
    RevokedPeer(PeerId),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("invite rejected: {0}")]
    InviteRejected(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("frame too large: {size} bytes (max {max})")]
    FrameTooLarge { size: usize, max: usize },
    #[error("node closed")]
    Closed,
}

/// Returns the wire protocol version supported by this networking build.
pub const fn supported_protocol_version() -> u32 {
    PROTOCOL_VERSION
}
