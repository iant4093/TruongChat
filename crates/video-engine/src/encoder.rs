//! Hardware codec negotiation, platform encoder wrappers, synthetic Annex-B/OBU encoder,
//! and dual-rung (`Primary4k60` + `Fallback1080p60`) simulcast pipeline.

use truongchat_protocol::{
    EncodedVideoFrame, LoopbackVideoPacket, StreamQualityRung, VideoCodec, ViewerCodecCapabilities,
};

use crate::{DEFAULT_GOP_FRAMES_60FPS, DualRungConfig, VideoEncoder, VideoEngineError};

/// Minimum GoP interval at 60 fps (1 second = 60 frames).
pub const MIN_GOP_FRAMES_60FPS: u32 = 60;

/// Negotiates the highest-efficiency hardware-accelerated codec supported by the sender
/// **and** every active viewer.
///
/// Priority order:
/// 1. **AV1 (hardware only)** — selected only when `preferred == Av1`, sender supports HW AV1,
///    and every viewer advertises `supports_av1_hw == true`.
/// 2. **HEVC (hardware only)** — selected when preferred is AV1/HEVC, sender supports HW HEVC,
///    and every viewer advertises `supports_hevc_hw == true`.
/// 3. **H.264 High Level 5.2** — universal hardware fallback.
#[must_use]
pub fn negotiate_codec(
    preferred: VideoCodec,
    sender_caps: &ViewerCodecCapabilities,
    viewer_caps: &[ViewerCodecCapabilities],
) -> VideoCodec {
    let av1_ok = sender_caps.supports_av1_hw && viewer_caps.iter().all(|v| v.supports_av1_hw);
    let hevc_ok = sender_caps.supports_hevc_hw && viewer_caps.iter().all(|v| v.supports_hevc_hw);

    match preferred {
        VideoCodec::Av1 if av1_ok => VideoCodec::Av1,
        VideoCodec::Av1 | VideoCodec::Hevc if hevc_ok => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    }
}

/// Converts an [`EncodedVideoFrame`] into the exact 32-byte `TCV1` binary loopback WebSocket
/// frame format consumed by the UI WebCodecs worker.
#[must_use]
pub fn to_loopback_ws_bytes(frame: &EncodedVideoFrame, audio_clock_offset_us: i64) -> Vec<u8> {
    LoopbackVideoPacket::from_encoded_frame(frame, audio_clock_offset_us).encode_ws_binary()
}

/// Deterministic single-rung encoder emitting structurally valid Annex-B H.264/HEVC NAL units
/// or AV1 OBUs for headless unit tests, CI, and `chaos-sim`.
#[derive(Debug)]
pub struct SyntheticEncoder {
    rung: StreamQualityRung,
    codec: VideoCodec,
    width: u16,
    height: u16,
    bitrate_kbps: u32,
    gop_frames: u32,
    gop_id: u32,
    frame_in_gop: u32,
    force_next_keyframe: bool,
    pending_frames: Vec<EncodedVideoFrame>,
}

impl SyntheticEncoder {
    /// Creates a new synthetic encoder for a single quality rung.
    #[must_use]
    pub fn new(
        rung: StreamQualityRung,
        codec: VideoCodec,
        width: u16,
        height: u16,
        bitrate_kbps: u32,
        gop_frames: u32,
    ) -> Self {
        Self {
            rung,
            codec,
            width,
            height,
            bitrate_kbps: bitrate_kbps.max(500),
            gop_frames: gop_frames.clamp(15, 240),
            gop_id: 0,
            frame_in_gop: 0,
            force_next_keyframe: true,
            pending_frames: Vec::new(),
        }
    }

    /// Forces the next encoded frame to be a random-access keyframe and advance `gop_id`.
    pub fn force_keyframe(&mut self) {
        self.force_next_keyframe = true;
    }

    /// Encodes a single frame at `pts_us`, emitting valid codec framing bytes.
    pub fn encode_frame(&mut self, pts_us: u64, source_hint: &[u8]) -> EncodedVideoFrame {
        let is_keyframe = self.force_next_keyframe
            || self.frame_in_gop == 0
            || self.frame_in_gop >= self.gop_frames;

        if is_keyframe {
            if self.gop_id > 0 || self.frame_in_gop > 0 || !self.force_next_keyframe {
                self.gop_id = self.gop_id.wrapping_add(1);
            } else {
                self.gop_id = 1;
            }
            self.frame_in_gop = 0;
            self.force_next_keyframe = false;
        }

        let frame_index = self.frame_in_gop;
        self.frame_in_gop += 1;

        let data = synthesize_bitstream_packet(
            self.codec,
            is_keyframe,
            self.gop_id,
            frame_index,
            self.width,
            self.height,
            self.bitrate_kbps,
            source_hint,
        );

        EncodedVideoFrame {
            track_rung: self.rung,
            gop_id: self.gop_id,
            frame_index,
            is_keyframe,
            codec: self.codec,
            width: self.width,
            height: self.height,
            pts_us,
            data,
        }
    }

    /// Returns the current GoP identifier.
    #[must_use]
    pub const fn current_gop_id(&self) -> u32 {
        self.gop_id
    }

    /// Returns the currently configured bitrate in kbps.
    #[must_use]
    pub const fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }
}

impl VideoEncoder for SyntheticEncoder {
    fn request_keyframe(&mut self, rung: StreamQualityRung) {
        if rung == self.rung {
            self.force_next_keyframe = true;
        }
    }

    fn set_bitrate_kbps(
        &mut self,
        rung: StreamQualityRung,
        bitrate_kbps: u32,
    ) -> Result<(), VideoEngineError> {
        if rung == self.rung {
            self.bitrate_kbps = bitrate_kbps.max(500);
        }
        Ok(())
    }

    fn drain_frames(&mut self) -> Vec<EncodedVideoFrame> {
        std::mem::take(&mut self.pending_frames)
    }
}

/// Dual-rung simulcast encoder generating synchronized `Primary4k60` and `Fallback1080p60`
/// [`EncodedVideoFrame`] streams with shared GoP cadence and PLI keyframe recovery.
#[derive(Debug)]
pub struct DualRungEncoder {
    config: DualRungConfig,
    primary: SyntheticEncoder,
    fallback: SyntheticEncoder,
    pending_frames: Vec<EncodedVideoFrame>,
}

impl DualRungEncoder {
    /// Creates a new dual-rung encoder from `config` using the default 2-second GoP interval.
    #[must_use]
    pub fn new(config: DualRungConfig) -> Self {
        Self::with_gop_frames(config, DEFAULT_GOP_FRAMES_60FPS)
    }

    /// Creates a new dual-rung encoder with an explicit GoP interval in frames (typically 60–120).
    #[must_use]
    pub fn with_gop_frames(config: DualRungConfig, gop_frames: u32) -> Self {
        let gop = gop_frames.clamp(MIN_GOP_FRAMES_60FPS, DEFAULT_GOP_FRAMES_60FPS * 2);
        let primary = SyntheticEncoder::new(
            StreamQualityRung::Primary4k60,
            config.codec,
            config.primary_width,
            config.primary_height,
            config.primary_bitrate_kbps,
            gop,
        );
        let fallback = SyntheticEncoder::new(
            StreamQualityRung::Fallback1080p60,
            config.codec,
            config.fallback_width,
            config.fallback_height,
            config.fallback_bitrate_kbps,
            gop,
        );
        Self {
            config,
            primary,
            fallback,
            pending_frames: Vec::new(),
        }
    }

    /// Returns the active [`DualRungConfig`].
    #[must_use]
    pub const fn config(&self) -> &DualRungConfig {
        &self.config
    }

    /// Forces both rungs to emit a keyframe on the next encode call (e.g. PLI recovery).
    pub fn force_keyframe(&mut self) {
        self.primary.force_keyframe();
        self.fallback.force_keyframe();
    }

    /// Encodes a single source tick into `(primary_4k60, fallback_1080p60)` frames.
    pub fn encode_pair(
        &mut self,
        pts_us: u64,
        source_hint: &[u8],
    ) -> (EncodedVideoFrame, EncodedVideoFrame) {
        let primary_frame = self.primary.encode_frame(pts_us, source_hint);
        let fallback_frame = self.fallback.encode_frame(pts_us, source_hint);
        (primary_frame, fallback_frame)
    }

    /// Encodes a source tick and buffers both frames for retrieval via [`VideoEncoder::drain_frames`].
    pub fn submit_frame(&mut self, pts_us: u64, source_hint: &[u8]) {
        let (p, f) = self.encode_pair(pts_us, source_hint);
        self.pending_frames.push(p);
        self.pending_frames.push(f);
    }

    /// Packs an [`EncodedVideoFrame`] into `TCV1` binary WebSocket bytes.
    #[must_use]
    pub fn to_loopback_ws_bytes(frame: &EncodedVideoFrame, audio_clock_offset_us: i64) -> Vec<u8> {
        to_loopback_ws_bytes(frame, audio_clock_offset_us)
    }
}

impl VideoEncoder for DualRungEncoder {
    fn request_keyframe(&mut self, rung: StreamQualityRung) {
        match rung {
            StreamQualityRung::Primary4k60 => self.primary.force_keyframe(),
            StreamQualityRung::Fallback1080p60 => self.fallback.force_keyframe(),
        }
    }

    fn set_bitrate_kbps(
        &mut self,
        rung: StreamQualityRung,
        bitrate_kbps: u32,
    ) -> Result<(), VideoEngineError> {
        match rung {
            StreamQualityRung::Primary4k60 => {
                self.config.primary_bitrate_kbps = bitrate_kbps.max(500);
                self.primary.set_bitrate_kbps(rung, bitrate_kbps)
            }
            StreamQualityRung::Fallback1080p60 => {
                self.config.fallback_bitrate_kbps = bitrate_kbps.max(500);
                self.fallback.set_bitrate_kbps(rung, bitrate_kbps)
            }
        }
    }

    fn drain_frames(&mut self) -> Vec<EncodedVideoFrame> {
        std::mem::take(&mut self.pending_frames)
    }
}

/// Emits codec-valid Annex-B H.264/HEVC NAL units or AV1 OBU byte streams.
#[allow(clippy::too_many_arguments)]
fn synthesize_bitstream_packet(
    codec: VideoCodec,
    is_keyframe: bool,
    gop_id: u32,
    frame_index: u32,
    width: u16,
    height: u16,
    bitrate_kbps: u32,
    source_hint: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    let hint_len = source_hint.len().min(16);

    match codec {
        VideoCodec::H264 => {
            if is_keyframe {
                // Annex-B SPS (NAL type 7) - High profile Level 5.2 (0x64, 0x00, 0x34)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x34]);
                out.extend_from_slice(&width.to_be_bytes());
                out.extend_from_slice(&height.to_be_bytes());
                // Annex-B PPS (NAL type 8)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x68, 0xee, 0x3c, 0x80]);
                // Annex-B IDR slice (NAL type 5)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65]);
            } else {
                // Annex-B non-IDR coded slice (NAL type 1)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41]);
            }
        }
        VideoCodec::Hevc => {
            if is_keyframe {
                // Annex-B VPS (NAL type 32 -> (32 << 1) = 0x40, 0x01)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01]);
                // Annex-B SPS (NAL type 33 -> 0x42, 0x01)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01]);
                out.extend_from_slice(&width.to_be_bytes());
                out.extend_from_slice(&height.to_be_bytes());
                // Annex-B PPS (NAL type 34 -> 0x44, 0x01)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc0, 0xf2]);
                // Annex-B IDR_W_RADL (NAL type 19 -> 0x26, 0x01)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x26, 0x01]);
            } else {
                // Annex-B TRAIL_R (NAL type 1 -> 0x02, 0x01)
                out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x02, 0x01]);
            }
        }
        VideoCodec::Av1 => {
            // Temporal Delimiter OBU (type 2, has_size=1, size=0)
            out.extend_from_slice(&[0x12, 0x00]);
            if is_keyframe {
                // Sequence Header OBU (type 1, has_size=1, size=4)
                out.extend_from_slice(&[0x0a, 0x04]);
                out.extend_from_slice(&width.to_be_bytes());
                out.extend_from_slice(&height.to_be_bytes());
            }
            // Frame OBU header (type 6, has_size=1)
            let payload_len = (12 + hint_len) as u8;
            out.extend_from_slice(&[0x32, payload_len]);
        }
    }

    out.extend_from_slice(&gop_id.to_le_bytes());
    out.extend_from_slice(&frame_index.to_le_bytes());
    out.extend_from_slice(&bitrate_kbps.to_le_bytes());
    out.extend_from_slice(&source_hint[..hint_len]);
    out
}

/// macOS VideoToolbox hardware compression session configuration using `cidre::vt`.
#[cfg(target_os = "macos")]
pub mod videotoolbox {
    use cidre::{cf, cm, vt};
    use truongchat_protocol::VideoCodec;

    use crate::{DualRungConfig, VideoEngineError};

    /// Maps a protocol [`VideoCodec`] to its CoreMedia FourCC codec type.
    #[must_use]
    pub const fn cm_video_codec(codec: VideoCodec) -> cm::VideoCodec {
        match codec {
            VideoCodec::H264 => cm::VideoCodec::H264,
            VideoCodec::Hevc => cm::VideoCodec::HEVC,
            VideoCodec::Av1 => cm::VideoCodec::AV1,
        }
    }

    /// Configures a live VideoToolbox [`vt::CompressionSession`] for ultra-low-latency
    /// zero-B-frame real-time encoding matching `config`.
    pub fn configure_session(
        session: &mut vt::CompressionSession,
        config: &DualRungConfig,
        gop_frames: u32,
        bitrate_kbps: u32,
    ) -> Result<(), VideoEngineError> {
        use vt::compression::properties as props;

        session
            .set_prop(props::keys::real_time(), Some(cf::Boolean::value_true()))
            .map_err(|e| VideoEngineError::Backend(format!("VT real_time: {e:?}")))?;
        session
            .set_prop(
                props::keys::allow_frame_reordering(),
                Some(cf::Boolean::value_false()),
            )
            .map_err(|e| VideoEngineError::Backend(format!("VT allow_frame_reordering: {e:?}")))?;

        let fps_num = cf::Number::from_i32(i32::from(config.target_fps));
        session
            .set_prop(props::keys::expected_frame_rate(), Some(&fps_num))
            .map_err(|e| VideoEngineError::Backend(format!("VT expected_frame_rate: {e:?}")))?;

        let bps = bitrate_kbps.saturating_mul(1_000) as i64;
        let bitrate_num = cf::Number::from_i64(bps);
        session
            .set_prop(props::keys::avarage_bit_rate(), Some(&bitrate_num))
            .map_err(|e| VideoEngineError::Backend(format!("VT average_bit_rate: {e:?}")))?;

        let keyframe_interval = cf::Number::from_i32(gop_frames as i32);
        session
            .set_prop(
                props::keys::max_key_frame_interval(),
                Some(&keyframe_interval),
            )
            .map_err(|e| VideoEngineError::Backend(format!("VT max_key_frame_interval: {e:?}")))?;

        if config.codec == VideoCodec::Hevc {
            session
                .set_prop(
                    props::keys::profile_lvl(),
                    Some(props::profile_level::hevc::main10_auto_lvl()),
                )
                .map_err(|e| VideoEngineError::Backend(format!("VT HEVC profile: {e:?}")))?;
        }

        Ok(())
    }
}

/// Windows hardware encoder configuration targeting Media Foundation `IMFTransform`
/// with optional `rusty_nvenc` NVENC fast path.
#[cfg(target_os = "windows")]
pub mod windows_hw {
    use truongchat_protocol::VideoCodec;

    use crate::DualRungConfig;

    /// Hardware encoder backend selected on Windows.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WindowsEncoderBackend {
        /// Direct NVIDIA NVENC low-latency encoding via `rusty_nvenc`.
        Nvenc,
        /// Media Foundation hardware `IMFTransform` (Intel QuickSync, AMD AMF, fallback NVENC).
        MediaFoundationImfTransform,
    }

    /// Low-latency hardware encoder descriptor for Windows hosts.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct WindowsEncoderDescriptor {
        pub backend: WindowsEncoderBackend,
        pub codec: VideoCodec,
        pub width: u16,
        pub height: u16,
        pub target_fps: u8,
        pub bitrate_kbps: u32,
        pub gop_frames: u32,
        pub zero_latency: bool,
    }

    /// Builds a Windows hardware encoder descriptor from `config`.
    #[must_use]
    pub fn build_descriptor(
        config: &DualRungConfig,
        prefer_nvenc: bool,
        gop_frames: u32,
    ) -> WindowsEncoderDescriptor {
        WindowsEncoderDescriptor {
            backend: if prefer_nvenc {
                WindowsEncoderBackend::Nvenc
            } else {
                WindowsEncoderBackend::MediaFoundationImfTransform
            },
            codec: config.codec,
            width: config.primary_width,
            height: config.primary_height,
            target_fps: config.target_fps,
            bitrate_kbps: config.primary_bitrate_kbps,
            gop_frames,
            zero_latency: true,
        }
    }
}
