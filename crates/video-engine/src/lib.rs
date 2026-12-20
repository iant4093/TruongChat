//! 4K60 screen capture & hardware-accelerated dual-rung video encoding pipeline.
//!
//! Platform bindings:
//! - macOS: unified `cidre` (`ScreenCaptureKit` + `VideoToolbox` + `Metal` + `CoreAudio`, zero Swift bridge).
//! - Windows: `windows-capture` (WGC + DXGI fallback + FP16 HDR) + Media Foundation (`windows 0.62`) / `rusty_nvenc`.

pub mod capture;
#[cfg(target_os = "macos")]
pub mod capture_macos;
#[cfg(target_os = "windows")]
pub mod capture_windows;
pub mod clock;
pub mod encoder;
pub mod pacer;
pub mod tonemap;

use thiserror::Error;
use truongchat_protocol::{
    CaptureSourceInfo, EncodedVideoFrame, ScreenShareConfig, StreamQualityRung, VideoCodec,
};

pub use capture::{
    CapturePixelFormat, CaptureSessionConfig, CapturedVideoFrame, PlatformCaptureEnumerator,
    SyntheticCaptureSource, enumerate_capture_sources,
};
pub use clock::{
    AV_SYNC_THRESHOLD_US, AvSyncController, AvSyncDecision, MonotonicClock, monotonic_now_us,
};
pub use encoder::{
    DualRungEncoder, MIN_GOP_FRAMES_60FPS, SyntheticEncoder, negotiate_codec, to_loopback_ws_bytes,
};
pub use pacer::{FramePacer, PacedFrame, PacerMetrics};
pub use tonemap::{
    DEFAULT_SDR_WHITE_NITS, HLSL_ACES_TONEMAP_SHADER, METAL_ACES_TONEMAP_SHADER, SCRGB_UNIT_NITS,
    TonemapParams, WGSL_ACES_TONEMAP_SHADER, aces_filmic_channel, linear_to_bt709_oetf,
    tonemap_hdr_pixel_to_rgb, tonemap_hdr_rgba_to_nv12,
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
