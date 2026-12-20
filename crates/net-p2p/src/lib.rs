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

pub use blobs::{BlobManager, BlobStoreConfig, BlobTransferCallback};
pub use gossip::{EphemeralCache, GroupGossipHandle, group_topic_id};
pub use node::{P2pConfig, P2pNode, peer_id_to_endpoint_id};
pub use service::TruongP2pService;
pub use sync::{
    SYNC_ALPN, SyncProtocolHandler, SyncRpcRequest, SyncRpcResponse, join_via_bootstrap_peer,
    perform_version_handshake, sync_shard_with_peer,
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
