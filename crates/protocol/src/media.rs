//! Phase 2/3/4 media, audio/voice, 4K60 screen-share, relay-tree, binary loopback WS,
//! soundboard, storage quota, and multi-device pairing contracts.

use serde::{Deserialize, Serialize};

use crate::ProtocolError;
use crate::ids::{BlobHash, ChannelId, GroupId, PeerId};

// ---------------------------------------------------------------------------
// Voice & Audio Engine Contracts
// ---------------------------------------------------------------------------

/// Magic bytes identifying a Priority 0 QUIC voice datagram (`"TCVO"`).
pub const VOICE_DATAGRAM_MAGIC: [u8; 4] = [0x54, 0x43, 0x56, 0x4f];

/// Wire version for [`VoiceDatagramPacket`].
pub const VOICE_DATAGRAM_VERSION: u8 = 1;

/// Fixed little-endian header length for [`VoiceDatagramPacket`] (20 bytes).
pub const VOICE_DATAGRAM_HEADER_BYTES: usize = 20;

/// Voice datagram flag: Opus payload is stereo (48 kHz, 2ch).
pub const VOICE_FLAG_STEREO: u8 = 1 << 0;

/// Voice datagram flag: DTX / silence comfort-noise frame.
pub const VOICE_FLAG_DTX: u8 = 1 << 1;

/// Voice datagram flag: Screen-share application loopback audio track.
pub const VOICE_FLAG_APP_AUDIO: u8 = 1 << 2;

/// Enumerated OS audio capture or playback endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_input: bool,
    pub is_default: bool,
    pub is_bluetooth_hfp: bool,
    pub sample_rate_hz: u32,
    pub channels: u16,
}

/// Noise suppression DSP mode applied to microphone capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NoiseSuppressionMode {
    Off,
    #[default]
    RnNoise,
    Studio,
}

/// User-configurable voice engine settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceConfig {
    pub input_device_id: Option<String>,
    pub output_device_id: Option<String>,
    pub input_gain: f32,
    pub output_gain: f32,
    pub bitrate_kbps: u32,
    pub stereo_music_mode: bool,
    pub noise_suppression: NoiseSuppressionMode,
    pub echo_cancellation: bool,
    pub ptt_enabled: bool,
    pub ptt_keybind: Option<String>,
    pub duck_screen_share_pct: u8,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            input_device_id: None,
            output_device_id: None,
            input_gain: 1.0,
            output_gain: 1.0,
            bitrate_kbps: 96,
            stereo_music_mode: false,
            noise_suppression: NoiseSuppressionMode::RnNoise,
            echo_cancellation: true,
            ptt_enabled: false,
            ptt_keybind: None,
            duck_screen_share_pct: 35,
        }
    }
}

/// Compact binary packet carrying an Opus frame over Priority 0 QUIC datagrams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceDatagramPacket {
    pub version: u8,
    pub flags: u8,
    pub sequence: u16,
    pub timestamp_samples: u32,
    pub epoch_id: u32,
    pub sender_ssrc: u32,
    pub opus_payload: Vec<u8>,
}

impl VoiceDatagramPacket {
    /// Encodes the packet into a compact little-endian binary datagram (`20 + payload` bytes).
    #[must_use]
    pub fn encode_datagram(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(VOICE_DATAGRAM_HEADER_BYTES + self.opus_payload.len());
        out.extend_from_slice(&VOICE_DATAGRAM_MAGIC);
        out.push(self.version);
        out.push(self.flags);
        out.extend_from_slice(&self.sequence.to_le_bytes());
        out.extend_from_slice(&self.timestamp_samples.to_le_bytes());
        out.extend_from_slice(&self.epoch_id.to_le_bytes());
        out.extend_from_slice(&self.sender_ssrc.to_le_bytes());
        out.extend_from_slice(&self.opus_payload);
        out
    }

    /// Decodes a binary QUIC voice datagram back into a [`VoiceDatagramPacket`].
    pub fn decode_datagram(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < VOICE_DATAGRAM_HEADER_BYTES {
            return Err(ProtocolError::Codec(format!(
                "voice datagram too short: {} bytes (need at least {VOICE_DATAGRAM_HEADER_BYTES})",
                bytes.len()
            )));
        }
        if bytes[0..4] != VOICE_DATAGRAM_MAGIC {
            return Err(ProtocolError::Codec("invalid voice datagram magic".into()));
        }
        let version = bytes[4];
        if version != VOICE_DATAGRAM_VERSION {
            return Err(ProtocolError::UnsupportedProtocolVersion {
                found: u32::from(version),
                expected: u32::from(VOICE_DATAGRAM_VERSION),
            });
        }
        let flags = bytes[5];
        let sequence = u16::from_le_bytes([bytes[6], bytes[7]]);
        let timestamp_samples = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let epoch_id = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let sender_ssrc = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let opus_payload = bytes[VOICE_DATAGRAM_HEADER_BYTES..].to_vec();
        Ok(Self {
            version,
            flags,
            sequence,
            timestamp_samples,
            epoch_id,
            sender_ssrc,
            opus_payload,
        })
    }
}

/// Real-time speaking meter level emitted for each active voice participant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerAudioLevel {
    pub peer_id: PeerId,
    pub rms_db: f32,
    pub is_speaking: bool,
}

// ---------------------------------------------------------------------------
// Video / 4K60 Screen-Share / MoQ Relay Tree Contracts
// ---------------------------------------------------------------------------

/// Hardware-accelerated video codec identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum VideoCodec {
    Av1,
    #[default]
    Hevc,
    H264,
}

impl VideoCodec {
    /// Wire byte used in the `TCV1` loopback WebSocket header (`0=H264, 1=HEVC, 2=AV1`).
    #[must_use]
    pub const fn to_wire_u8(self) -> u8 {
        match self {
            Self::H264 => LOOPBACK_CODEC_H264,
            Self::Hevc => LOOPBACK_CODEC_HEVC,
            Self::Av1 => LOOPBACK_CODEC_AV1,
        }
    }

    /// Parses a wire codec byte from a `TCV1` header.
    pub fn from_wire_u8(value: u8) -> Result<Self, ProtocolError> {
        match value {
            LOOPBACK_CODEC_H264 => Ok(Self::H264),
            LOOPBACK_CODEC_HEVC => Ok(Self::Hevc),
            LOOPBACK_CODEC_AV1 => Ok(Self::Av1),
            other => Err(ProtocolError::Codec(format!(
                "unknown TCV1 video codec id {other}"
            ))),
        }
    }
}

/// Category of an OS screen-capture target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureSourceKind {
    Display,
    Window,
    Application,
}

/// Enumerated OS display, window, or application available for screen sharing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureSourceInfo {
    pub id: String,
    pub name: String,
    pub kind: CaptureSourceKind,
    pub width: u32,
    pub height: u32,
    pub is_hdr: bool,
    pub pid: Option<u32>,
}

/// Simulcast / ABR video quality rung.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StreamQualityRung {
    #[default]
    Primary4k60,
    Fallback1080p60,
}

/// Full configuration for starting a hardware-accelerated screen share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareConfig {
    pub source_id: String,
    pub include_app_audio: bool,
    pub target_fps: u8,
    pub max_bitrate_kbps: u32,
    pub preferred_codec: VideoCodec,
    pub hdr_to_sdr: bool,
}

/// Hardware decode capabilities advertised by a watching peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewerCodecCapabilities {
    pub supports_av1_hw: bool,
    pub supports_hevc_hw: bool,
    pub supports_h264_hw: bool,
    pub max_width: u32,
    pub max_height: u32,
}

impl Default for ViewerCodecCapabilities {
    fn default() -> Self {
        Self {
            supports_av1_hw: false,
            supports_hevc_hw: true,
            supports_h264_hw: true,
            max_width: 3840,
            max_height: 2160,
        }
    }
}

/// Periodic network probe telemetry exchanged for relay-tree placement and failover.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelayTelemetry {
    pub peer_id: PeerId,
    pub upload_mbps: f32,
    pub rtt_to_streamer_ms: u32,
    pub loss_pct: f32,
    pub is_relayed: bool,
    pub timestamp_ms: u64,
}

/// Single peer node inside a P2P screen-share relay tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayTreeNode {
    pub peer_id: PeerId,
    pub parent_peer_id: Option<PeerId>,
    pub backup_parent_id: Option<PeerId>,
    pub hop_depth: u8,
    pub is_leaf_pinned: bool,
    pub active_rung: StreamQualityRung,
}

/// Versioned snapshot of the active screen-share relay topology.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayTreeSnapshot {
    pub streamer_peer_id: PeerId,
    pub group_id: GroupId,
    pub channel_id: ChannelId,
    pub nodes: Vec<RelayTreeNode>,
    pub generation: u64,
}

/// Encoded video access unit produced by `truongchat-video-engine` and carried over MoQ GoP streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedVideoFrame {
    pub track_rung: StreamQualityRung,
    pub gop_id: u32,
    pub frame_index: u32,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub pts_us: u64,
    pub data: Vec<u8>,
}

/// Live stream health and decode telemetry for the Stats-for-Nerds overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamStatsSnapshot {
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub fps: f32,
    pub bitrate_kbps: u32,
    pub hop_depth: u8,
    pub rtt_ms: u32,
    pub packet_loss_pct: f32,
    pub jitter_ms: f32,
    pub dropped_gops: u64,
    pub active_rung: StreamQualityRung,
    pub decoder_backend: String,
}

// ---------------------------------------------------------------------------
// Binary Loopback WebSocket Frame Wire Spec (`TCV1`)
// ---------------------------------------------------------------------------

/// Magic bytes for the binary loopback WebSocket video frame header (`"TCV1"`).
pub const LOOPBACK_VIDEO_MAGIC: [u8; 4] = [0x54, 0x43, 0x56, 0x31];

/// Current wire version for `TCV1` loopback video frames.
pub const LOOPBACK_VIDEO_VERSION: u8 = 1;

/// Fixed little-endian header length for `TCV1` loopback video frames (32 bytes).
pub const LOOPBACK_VIDEO_HEADER_BYTES: usize = 32;

/// `TCV1` codec wire value for H.264 / AVC Annex-B.
pub const LOOPBACK_CODEC_H264: u8 = 0;

/// `TCV1` codec wire value for H.265 / HEVC Annex-B.
pub const LOOPBACK_CODEC_HEVC: u8 = 1;

/// `TCV1` codec wire value for AV1 OBU.
pub const LOOPBACK_CODEC_AV1: u8 = 2;

/// `TCV1` flags bit 0: frame is a random-access keyframe (IDR / key OBU).
pub const LOOPBACK_FLAG_KEYFRAME: u8 = 0x01;

/// `TCV1` flags bit 1: frame belongs to the `Fallback1080p60` rung.
pub const LOOPBACK_FLAG_FALLBACK_1080P: u8 = 0x02;

/// Binary WebSocket frame sent from `truongchat-daemon` over `127.0.0.1` to the UI WebCodecs worker.
///
/// Exact 32-byte little-endian header layout followed by raw Annex-B / OBU payload bytes:
/// - `0..4`   magic `[0x54, 0x43, 0x56, 0x31]` (`"TCV1"`)
/// - `4`      `version: u8` (`1`)
/// - `5`      `codec: u8` (`0=H264, 1=HEVC, 2=AV1`)
/// - `6`      `flags: u8` (`bit0=keyframe, bit1=fallback_1080p`)
/// - `7`      `reserved: u8` (`0`)
/// - `8..10`  `width: u16` (LE)
/// - `10..12` `height: u16` (LE)
/// - `12..16` `gop_id: u32` (LE)
/// - `16..24` `pts_us: u64` (LE)
/// - `24..32` `audio_clock_offset_us: i64` (LE)
/// - `32..`   raw Annex-B / OBU payload bytes
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopbackVideoPacket {
    pub version: u8,
    pub codec: VideoCodec,
    pub is_keyframe: bool,
    pub is_fallback_1080p: bool,
    pub width: u16,
    pub height: u16,
    pub gop_id: u32,
    pub pts_us: u64,
    pub audio_clock_offset_us: i64,
    pub payload: Vec<u8>,
}

impl LoopbackVideoPacket {
    /// Builds a [`LoopbackVideoPacket`] from an [`EncodedVideoFrame`] and A/V sync offset.
    #[must_use]
    pub fn from_encoded_frame(frame: &EncodedVideoFrame, audio_clock_offset_us: i64) -> Self {
        Self {
            version: LOOPBACK_VIDEO_VERSION,
            codec: frame.codec,
            is_keyframe: frame.is_keyframe,
            is_fallback_1080p: frame.track_rung == StreamQualityRung::Fallback1080p60,
            width: frame.width,
            height: frame.height,
            gop_id: frame.gop_id,
            pts_us: frame.pts_us,
            audio_clock_offset_us,
            payload: frame.data.clone(),
        }
    }

    /// Encodes the packet into the exact 32-byte `TCV1` little-endian binary WS frame format.
    #[must_use]
    pub fn encode_ws_binary(&self) -> Vec<u8> {
        let mut flags = 0u8;
        if self.is_keyframe {
            flags |= LOOPBACK_FLAG_KEYFRAME;
        }
        if self.is_fallback_1080p {
            flags |= LOOPBACK_FLAG_FALLBACK_1080P;
        }

        let mut out = Vec::with_capacity(LOOPBACK_VIDEO_HEADER_BYTES + self.payload.len());
        out.extend_from_slice(&LOOPBACK_VIDEO_MAGIC);
        out.push(self.version);
        out.push(self.codec.to_wire_u8());
        out.push(flags);
        out.push(0u8); // reserved
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.gop_id.to_le_bytes());
        out.extend_from_slice(&self.pts_us.to_le_bytes());
        out.extend_from_slice(&self.audio_clock_offset_us.to_le_bytes());
        debug_assert_eq!(out.len(), LOOPBACK_VIDEO_HEADER_BYTES);
        out.extend_from_slice(&self.payload);
        out
    }

    /// Decodes a `TCV1` binary WebSocket frame back into a [`LoopbackVideoPacket`].
    pub fn decode_ws_binary(bytes: &[u8]) -> Result<Self, ProtocolError> {
        if bytes.len() < LOOPBACK_VIDEO_HEADER_BYTES {
            return Err(ProtocolError::Codec(format!(
                "TCV1 frame too short: {} bytes (need at least {LOOPBACK_VIDEO_HEADER_BYTES})",
                bytes.len()
            )));
        }
        if bytes[0..4] != LOOPBACK_VIDEO_MAGIC {
            return Err(ProtocolError::Codec("invalid TCV1 magic bytes".into()));
        }
        let version = bytes[4];
        if version != LOOPBACK_VIDEO_VERSION {
            return Err(ProtocolError::UnsupportedProtocolVersion {
                found: u32::from(version),
                expected: u32::from(LOOPBACK_VIDEO_VERSION),
            });
        }
        let codec = VideoCodec::from_wire_u8(bytes[5])?;
        let flags = bytes[6];
        let is_keyframe = (flags & LOOPBACK_FLAG_KEYFRAME) != 0;
        let is_fallback_1080p = (flags & LOOPBACK_FLAG_FALLBACK_1080P) != 0;
        let width = u16::from_le_bytes([bytes[8], bytes[9]]);
        let height = u16::from_le_bytes([bytes[10], bytes[11]]);
        let gop_id = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let pts_us = u64::from_le_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]);
        let audio_clock_offset_us = i64::from_le_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
        ]);
        let payload = bytes[LOOPBACK_VIDEO_HEADER_BYTES..].to_vec();

        Ok(Self {
            version,
            codec,
            is_keyframe,
            is_fallback_1080p,
            width,
            height,
            gop_id,
            pts_us,
            audio_clock_offset_us,
            payload,
        })
    }
}

// ---------------------------------------------------------------------------
// Soundboard, Storage Quota & Multi-Device Pairing Contracts
// ---------------------------------------------------------------------------

/// Group soundboard clip backed by a content-addressed `iroh-blobs` audio asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SoundboardClip {
    pub id: String,
    pub group_id: GroupId,
    pub name: String,
    pub blob_hash: BlobHash,
    pub duration_ms: u32,
    pub volume: f32,
    pub is_join_sound: bool,
}

/// Per-group local blob cache quota and eviction telemetry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageQuotaConfig {
    pub max_cache_bytes: u64,
    pub max_blob_age_days: u32,
    pub used_cache_bytes: u64,
    pub pinned_bytes: u64,
}

impl Default for StorageQuotaConfig {
    fn default() -> Self {
        Self {
            max_cache_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB default per group
            max_blob_age_days: 30,
            used_cache_bytes: 0,
            pinned_bytes: 0,
        }
    }
}

/// Short-lived pairing challenge code used to authorize a secondary device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevicePairingChallenge {
    pub code: String,
    pub device_name: String,
    pub expires_at_ms: u64,
}
