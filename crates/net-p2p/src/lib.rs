//! Serverless P2P networking and cryptography layer for TruongChat (Phase 2 Lane A).
//!
//! Built on `iroh` (QUIC + hole-punching + relays), `iroh-gossip`, `iroh-blobs`,
//! Ed25519/X25519 identity keys, OS keychain storage (`keyring`), and ChaCha20-Poly1305
//! epoch encryption.

use thiserror::Error;
use truongchat_protocol::PROTOCOL_VERSION;

/// ALPN identifier negotiated on TruongChat direct QUIC sync and signaling streams.
pub const TRUONGCHAT_ALPN: &[u8] = b"/truongchat/v1";

/// Errors returned by the P2P networking and cryptographic subsystems.
#[derive(Debug, Error)]
pub enum NetP2pError {
    #[error("not yet implemented: {0}")]
    Unimplemented(&'static str),
    #[error("protocol error: {0}")]
    Protocol(#[from] truongchat_protocol::ProtocolError),
}

/// Returns the wire protocol version supported by this networking build.
pub const fn supported_protocol_version() -> u32 {
    PROTOCOL_VERSION
}
