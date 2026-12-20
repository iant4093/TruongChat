//! MoQ-wire unidirectional prioritized GoP media transport and Priority 0 QUIC datagrams
//! implemented directly over `iroh 1.7.0` (`noq 1.7.0`).
//!
//! ## Dependency Audit Note (Rust 1.94.0)
//! - `moq-net 0.22.3` was tested against Rust 1.94.0 and **failed compilation** with 6 `E0658`
//!   errors (`if let` match guards stabilized in Rust 1.95+, despite declaring `rust-version = "1.91"`).
//! - `web-transport-iroh 0.9.0` pulls `sfv 0.16.1` (MSRV 1.95) and mismatched `kio 0.6.4`.
//! - `iroh 1.7.0` natively exposes `noq 1.7.0`'s `SendStream::set_priority(i32)`,
//!   `SendStream::reset(VarInt)` (`RESET_STREAM`), and `Connection::send_datagram(Bytes)`.
//!
//! Building our [`MediaTransport`] trait directly over `iroh 1.7.0` provides 100% crates.io
//! reproducibility on Rust 1.94.0, zero git-rev fragility, and identical MoQ per-GoP stream
//! priority and TTL `RESET_STREAM` drop semantics.

pub mod iroh_adapter;
pub mod relay_tree;
pub mod security;
pub mod transport;

pub use iroh_adapter::{
    IrohMediaConfig, IrohMediaProtocol, IrohMediaTransport, MAX_CONTROL_MESSAGE_BYTES,
    MAX_GOP_HEADER_BYTES, MAX_SSAUDIO_FRAME_BYTES, MAX_VIDEO_FRAME_BYTES, MAX_VOICE_DATAGRAM_BYTES,
    ReceivedMediaEvent, cancel_gop_stream, endpoint_id_to_peer_id, open_prioritized_gop_stream,
    peer_id_to_endpoint_id, send_iroh_voice_datagram,
};
pub use relay_tree::{
    ABR_DROPPED_GOP_DOWNGRADE_THRESHOLD, ABR_HEALTHY_TICKS_FOR_UPGRADE,
    ABR_LOSS_DOWNGRADE_THRESHOLD, ABR_LOSS_UPGRADE_THRESHOLD, AbrDecision,
    FAILOVER_STALL_THRESHOLD_MS, FailoverAction, MAX_BRANCH_FACTOR, MIN_RELAY_UPLOAD_MBPS,
    RelayTreeController, is_leaf_pinned, relay_score,
};
pub use security::{
    MEDIA_ENVELOPE_HEADER_LEN, MEDIA_SSAUDIO_MAGIC, MEDIA_VIDEO_MAGIC, MEDIA_VOICE_MAGIC,
    MediaEpochCipher, PeerAccessControl,
};
pub use transport::{
    DEFAULT_GOP_TTL, GopStreamHeader, MAX_GOP_TTL, MEDIA_ALPN, MIN_GOP_TTL, MediaControlMessage,
    MediaStreamKind, MediaTransport, MediaTransportError, RESET_CODE_GOP_TTL_EXPIRED,
    RESET_CODE_TRACK_SUPERSEDED, RESET_CODE_UNAUTHORIZED, ScreenShareAudioFrame, TransportFuture,
    priority,
};
