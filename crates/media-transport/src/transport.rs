//! Abstract [`MediaTransport`] trait and control-plane wire types shielding the rest of
//! TruongChat from concrete QUIC / `iroh` socket churn.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use truongchat_protocol::{
    EncodedVideoFrame, PeerId, RelayTelemetry, RelayTreeSnapshot, StreamQualityRung,
    StreamStatsSnapshot, VideoCodec, ViewerCodecCapabilities, VoiceDatagramPacket,
};

/// ALPN identifier negotiated for TruongChat media sessions (voice datagrams + GoP streams).
pub const MEDIA_ALPN: &[u8] = b"/truongchat/media/1";

/// QUIC `RESET_STREAM` application error code sent when a video GoP exceeds its live TTL.
pub const RESET_CODE_GOP_TTL_EXPIRED: u32 = 0x10;

/// QUIC `RESET_STREAM` application error code sent when a viewer switches rung or unsubscribes.
pub const RESET_CODE_TRACK_SUPERSEDED: u32 = 0x11;

/// QUIC connection close / reset error code sent when an unauthorized or revoked peer connects.
pub const RESET_CODE_UNAUTHORIZED: u32 = 0x12;

/// Default maximum time a video GoP stream may remain in-flight before `RESET_STREAM` cancellation.
pub const DEFAULT_GOP_TTL: Duration = Duration::from_millis(350);

/// Lower bound for configurable GoP TTL (250 ms).
pub const MIN_GOP_TTL: Duration = Duration::from_millis(250);

/// Upper bound for configurable GoP TTL (400 ms).
pub const MAX_GOP_TTL: Duration = Duration::from_millis(400);

/// `noq` stream urgency tiers (higher integer = higher QUIC send priority).
///
/// Priority 0 (Voice) uses unreliable QUIC datagrams above all stream tiers.
pub mod priority {
    /// Priority 1 — Control plane: telemetry heartbeats, PLI requests, topology updates.
    pub const CONTROL: i32 = 100;
    /// Priority 2 — Screen-share application loopback audio (48 kHz Opus stereo).
    pub const SCREEN_SHARE_AUDIO: i32 = 50;
    /// Priority 3 — Active primary 4K60 video GoP stream.
    pub const VIDEO_PRIMARY_GOP: i32 = 10;
    /// Priority 4 — Fallback 1080p60 video GoP stream.
    pub const VIDEO_FALLBACK_GOP: i32 = 0;
    /// Demoted / trailing GoP awaiting TTL expiry.
    pub const VIDEO_STALE_GOP: i32 = -10;
}

/// Wire stream tag written as the first byte of every unidirectional stream on `/truongchat/media/1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaStreamKind {
    Control = 1,
    ScreenShareAudio = 2,
    VideoGop = 3,
}

impl MediaStreamKind {
    /// Parses a wire tag byte into a [`MediaStreamKind`].
    #[must_use]
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Control),
            2 => Some(Self::ScreenShareAudio),
            3 => Some(Self::VideoGop),
            _ => None,
        }
    }
}

/// Priority 1 control-plane messages exchanged over reliable QUIC streams (`set_priority(100)`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum MediaControlMessage {
    TelemetryHeartbeat(RelayTelemetry),
    PliKeyframeRequest {
        gop_id: u32,
        rung: StreamQualityRung,
        requester: PeerId,
    },
    TreeAssignment(RelayTreeSnapshot),
    SubscribeTrack {
        rung: StreamQualityRung,
        viewer_caps: ViewerCodecCapabilities,
    },
    UnsubscribeTrack {
        rung: StreamQualityRung,
    },
    ActiveSpeaker {
        peer_id: PeerId,
        rms_db: f32,
    },
}

/// Priority 2 screen-share application loopback audio packet (48 kHz Opus stereo).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareAudioFrame {
    pub sequence: u32,
    pub timestamp_samples: u64,
    pub opus_stereo_payload: Vec<u8>,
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
    #[error("peer unauthorized or revoked: {0}")]
    UnauthorizedPeer(PeerId),
    #[error("media encryption error: {0}")]
    Encryption(String),
    #[error("QUIC datagram send failed: {0}")]
    Datagram(String),
    #[error("QUIC stream error: {0}")]
    Stream(String),
    #[error("QUIC stream reset by peer with application code {error_code:#x}")]
    StreamReset { error_code: u64 },
    #[error("GoP {gop_id} exceeded delivery TTL after {elapsed_ms} ms; sent RESET_STREAM")]
    GopTtlExpired { gop_id: u32, elapsed_ms: u64 },
    #[error("wire codec error: {0}")]
    Codec(String),
}

/// Boxed future helper for object-safe async transport traits.
pub type TransportFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, MediaTransportError>> + Send + 'a>>;

/// Transport abstraction isolating audio, video, daemon, and `chaos-sim` from concrete QUIC sockets.
pub trait MediaTransport: Send + Sync {
    /// Priority 0 — Sends an Opus voice packet as an unreliable QUIC datagram (zero HoL blocking).
    fn send_voice_datagram(
        &self,
        peer_id: &PeerId,
        packet: &VoiceDatagramPacket,
    ) -> TransportFuture<'_, ()>;

    /// Priority 1 — Sends a reliable control message (`set_priority(100)`).
    fn send_control_message(
        &self,
        peer_id: &PeerId,
        message: &MediaControlMessage,
    ) -> TransportFuture<'_, ()>;

    /// Priority 2 — Sends a 48 kHz stereo screen-share audio frame (`set_priority(50)`).
    fn send_screen_share_audio(
        &self,
        peer_id: &PeerId,
        frame: &ScreenShareAudioFrame,
    ) -> TransportFuture<'_, ()>;

    /// Priority 3–4 — Publishes an encoded video frame on the peer's prioritized GoP stream,
    /// cancelling the stream with `RESET_STREAM` (`0x10`) if its delivery TTL expires.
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

    /// Returns a live snapshot of transport health telemetry.
    fn stats_snapshot(&self) -> StreamStatsSnapshot;
}
