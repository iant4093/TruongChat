//! 4K60 screen capture & hardware-accelerated dual-rung video encoding pipeline.
//!
//! Platform bindings:
//! - macOS: unified `cidre` (`ScreenCaptureKit` + `VideoToolbox` + `Metal` + `CoreAudio`, zero Swift bridge).
//! - Windows: `windows-capture` (WGC + DXGI fallback + FP16 HDR) + Media Foundation (`windows 0.62`) / `rusty_nvenc`.
//!
//! Scaffolded for Phase 3 parallel implementation (Lane D).

use thiserror::Error;
use truongchat_protocol::{
    CaptureSourceInfo, EncodedVideoFrame, ScreenShareConfig, StreamQualityRung, VideoCodec,
    ViewerCodecCapabilities,
};

/// Default GoP duration in frames at 60 fps (2 seconds = 120 frames).
pub const DEFAULT_GOP_FRAMES_60FPS: u32 = 120;

/// Errors produced by capture or hardware encoder backends.
#[derive(Debug, Error)]
pub enum VideoEngineError {
    #[error("capture source not found: {0}")]
    SourceNotFound(String),
    #[error("capture permission denied: {0}")]
    PermissionDenied(String),
    #[error("hardware encoder unavailable: {0}")]
    EncoderUnavailable(String),
    #[error("platform video backend error: {0}")]
    Backend(String),
}

/// Dual-rung simulcast ladder parameters (4K60 Primary + 1080p60 Fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualRungConfig {
    pub primary_width: u16,
    pub primary_height: u16,
    pub primary_bitrate_kbps: u32,
    pub fallback_width: u16,
    pub fallback_height: u16,
    pub fallback_bitrate_kbps: u32,
    pub target_fps: u8,
    pub codec: VideoCodec,
}

impl DualRungConfig {
    /// Derives a dual-rung encoder ladder from a [`ScreenShareConfig`].
    #[must_use]
    pub fn from_share_config(config: &ScreenShareConfig) -> Self {
        let primary_bitrate_kbps = config.max_bitrate_kbps.clamp(4_000, 35_000);
        let fallback_bitrate_kbps = (primary_bitrate_kbps / 3).clamp(2_500, 8_000);
        Self {
            primary_width: 3840,
            primary_height: 2160,
            primary_bitrate_kbps,
            fallback_width: 1920,
            fallback_height: 1080,
            fallback_bitrate_kbps,
            target_fps: config.target_fps.clamp(15, 60),
            codec: config.preferred_codec,
        }
    }
}

/// Negotiates the highest-efficiency hardware codec supported by all active viewers.
#[must_use]
pub fn negotiate_codec(preferred: VideoCodec, viewers: &[ViewerCodecCapabilities]) -> VideoCodec {
    if viewers.is_empty() {
        return preferred;
    }
    let all_av1 = viewers.iter().all(|v| v.supports_av1_hw);
    let all_hevc = viewers.iter().all(|v| v.supports_hevc_hw);
    match preferred {
        VideoCodec::Av1 if all_av1 => VideoCodec::Av1,
        VideoCodec::Av1 | VideoCodec::Hevc if all_hevc => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    }
}

/// Abstraction for enumerating capture targets on the host OS.
pub trait CaptureEnumerator: Send + Sync {
    /// Lists displays, windows, and applications available to share.
    fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, VideoEngineError>;
}

/// Abstraction for hardware-accelerated video encoding into [`EncodedVideoFrame`] access units.
pub trait VideoEncoder: Send {
    /// Forces the next encoded frame on `rung` to be a random-access keyframe (IDR / key OBU).
    fn request_keyframe(&mut self, rung: StreamQualityRung);

    /// Updates the target bitrate (in kbps) for a specific quality rung without recreating the session.
    fn set_bitrate_kbps(
        &mut self,
        rung: StreamQualityRung,
        bitrate_kbps: u32,
    ) -> Result<(), VideoEngineError>;

    /// Drains any encoded frames ready for packetization and MoQ GoP transmission.
    fn drain_frames(&mut self) -> Vec<EncodedVideoFrame>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_negotiation_falls_back_to_common_hardware_denominator() {
        let av1_viewer = ViewerCodecCapabilities {
            supports_av1_hw: true,
            supports_hevc_hw: true,
            supports_h264_hw: true,
            max_width: 3840,
            max_height: 2160,
        };
        let hevc_viewer = ViewerCodecCapabilities {
            supports_av1_hw: false,
            supports_hevc_hw: true,
            supports_h264_hw: true,
            max_width: 3840,
            max_height: 2160,
        };
        let h264_viewer = ViewerCodecCapabilities {
            supports_av1_hw: false,
            supports_hevc_hw: false,
            supports_h264_hw: true,
            max_width: 1920,
            max_height: 1080,
        };

        assert_eq!(
            negotiate_codec(VideoCodec::Av1, std::slice::from_ref(&av1_viewer)),
            VideoCodec::Av1
        );
        assert_eq!(
            negotiate_codec(VideoCodec::Av1, &[av1_viewer.clone(), hevc_viewer.clone()]),
            VideoCodec::Hevc
        );
        assert_eq!(
            negotiate_codec(VideoCodec::Hevc, &[hevc_viewer, h264_viewer]),
            VideoCodec::H264
        );
    }
}
