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
//!
//! Scaffolded for Phase 2/3 parallel implementation (Lane D).

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use iroh::endpoint::{Connection, SendStream, VarInt};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use truongchat_protocol::{
    EncodedVideoFrame, PeerId, RelayTelemetry, RelayTreeSnapshot, StreamQualityRung, VideoCodec,
    VoiceDatagramPacket,
};

/// ALPN identifier negotiated for TruongChat media sessions (voice datagrams + video GoP streams).
pub const MEDIA_ALPN: &[u8] = b"/truongchat/media/1";

/// QUIC `RESET_STREAM` application error code sent when a video GoP exceeds its live TTL.
pub const RESET_CODE_GOP_TTL_EXPIRED: u32 = 0x5443_0001;

/// QUIC `RESET_STREAM` application error code sent when a viewer switches rung or unsubscribes.
pub const RESET_CODE_TRACK_SUPERSEDED: u32 = 0x5443_0002;

/// Default maximum time a video GoP stream may remain in-flight before `RESET_STREAM` cancellation.
pub const DEFAULT_GOP_TTL: Duration = Duration::from_millis(650);

/// `noq` stream urgency tiers (higher integer = higher QUIC send priority).
///
/// Voice uses unreliable QUIC datagrams (Priority 0 above all streams).
pub mod priority {
    /// Control plane: relay-tree updates, keyframe requests, codec negotiation.
    pub const CONTROL: i32 = 100;
    /// Active primary 4K60 GoP stream.
    pub const VIDEO_PRIMARY_GOP: i32 = 40;
    /// Fallback 1080p60 GoP stream.
    pub const VIDEO_FALLBACK_GOP: i32 = 20;
    /// Demoted / trailing GoP awaiting TTL expiry.
    pub const VIDEO_STALE_GOP: i32 = -10;
}

/// Header written once at the beginning of each unidirectional MoQ-style GoP QUIC stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GopStreamHeader {
    pub gop_id: u32,
    pub rung: StreamQualityRung,
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub ttl_ms: u32,
}

/// Errors returned by the media transport layer.
#[derive(Debug, Error)]
pub enum MediaTransportError {
    #[error("peer not connected: {0}")]
    PeerNotConnected(PeerId),
    #[error("QUIC datagram send failed: {0}")]
    Datagram(String),
    #[error("QUIC stream error: {0}")]
    Stream(String),
    #[error("wire codec error: {0}")]
    Codec(String),
}

/// Boxed future helper for object-safe async transport traits.
pub type TransportFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, MediaTransportError>> + Send + 'a>>;

/// Transport abstraction isolating audio, video, and chaos-sim from concrete QUIC sockets.
pub trait MediaTransport: Send + Sync {
    /// Sends a Priority 0 Opus voice packet as an unreliable QUIC datagram.
    fn send_voice_datagram(
        &self,
        peer_id: &PeerId,
        packet: &VoiceDatagramPacket,
    ) -> TransportFuture<'_, ()>;

    /// Publishes an encoded video access unit on the peer's prioritized GoP unidirectional stream.
    fn send_video_frame(
        &self,
        peer_id: &PeerId,
        frame: &EncodedVideoFrame,
    ) -> TransportFuture<'_, ()>;

    /// Cancels an active GoP stream immediately via QUIC `RESET_STREAM` to prevent HoL blocking.
    fn reset_gop_stream(
        &self,
        peer_id: &PeerId,
        rung: StreamQualityRung,
        gop_id: u32,
    ) -> TransportFuture<'_, ()>;

    /// Broadcasts relay telemetry or topology updates across the active media mesh.
    fn publish_relay_telemetry(&self, telemetry: RelayTelemetry) -> TransportFuture<'_, ()>;

    /// Returns the latest known relay tree topology if a screen share is active.
    fn current_relay_tree(&self) -> Option<RelayTreeSnapshot>;
}

/// Opens a prioritized unidirectional GoP stream on an `iroh 1.7` (`noq 1.7`) connection.
pub async fn open_prioritized_gop_stream(
    connection: &Connection,
    header: &GopStreamHeader,
) -> Result<SendStream, MediaTransportError> {
    let mut stream = connection
        .open_uni()
        .await
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
    let prio = match header.rung {
        StreamQualityRung::Primary4k60 => priority::VIDEO_PRIMARY_GOP,
        StreamQualityRung::Fallback1080p60 => priority::VIDEO_FALLBACK_GOP,
    };
    stream
        .set_priority(prio)
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;

    let encoded =
        postcard::to_allocvec(header).map_err(|e| MediaTransportError::Codec(e.to_string()))?;
    let len = u32::try_from(encoded.len())
        .map_err(|_| MediaTransportError::Codec("GoP header exceeds u32::MAX".into()))?;
    stream
        .write_all(&len.to_le_bytes())
        .await
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
    stream
        .write_all(&encoded)
        .await
        .map_err(|e| MediaTransportError::Stream(e.to_string()))?;
    Ok(stream)
}

/// Cancels an in-flight unidirectional GoP stream immediately with a QUIC `RESET_STREAM` frame.
pub fn cancel_gop_stream(stream: &mut SendStream, error_code: u32) {
    let _ = stream.reset(VarInt::from_u32(error_code));
}

/// Sends a [`VoiceDatagramPacket`] over an `iroh 1.7` connection as an unreliable QUIC datagram.
pub fn send_iroh_voice_datagram(
    connection: &Connection,
    packet: &VoiceDatagramPacket,
) -> Result<(), MediaTransportError> {
    let bytes = Bytes::from(packet.encode_datagram());
    connection
        .send_datagram(bytes)
        .map_err(|e| MediaTransportError::Datagram(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gop_header_and_reset_codes_validate() {
        let header = GopStreamHeader {
            gop_id: 17,
            rung: StreamQualityRung::Primary4k60,
            codec: VideoCodec::Hevc,
            width: 3840,
            height: 2160,
            ttl_ms: DEFAULT_GOP_TTL.as_millis() as u32,
        };
        let bytes = postcard::to_allocvec(&header).expect("serialize header");
        let decoded: GopStreamHeader = postcard::from_bytes(&bytes).expect("deserialize header");
        assert_eq!(decoded, header);
        assert_eq!(
            VarInt::from_u32(RESET_CODE_GOP_TTL_EXPIRED).into_inner(),
            u64::from(RESET_CODE_GOP_TTL_EXPIRED)
        );
        const { assert!(priority::CONTROL > priority::VIDEO_PRIMARY_GOP) };
        const { assert!(priority::VIDEO_PRIMARY_GOP > priority::VIDEO_FALLBACK_GOP) };
        const { assert!(priority::VIDEO_FALLBACK_GOP > priority::VIDEO_STALE_GOP) };
    }
}
