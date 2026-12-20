//! Cross-platform OS screen-capture enumeration, capture configuration, and synthetic test source.

use truongchat_protocol::{CaptureSourceInfo, CaptureSourceKind};

use crate::{CaptureEnumerator, VideoEngineError};

/// Pixel layout of a raw captured video frame before tone mapping or encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePixelFormat {
    /// 8-bit SDR BGRA (`kCVPixelFormatType_32BGRA` / DXGI `B8G8R8A8_UNORM`).
    Bgra8,
    /// Limited-range 8-bit BT.709 NV12 bi-planar 4:2:0.
    Nv12,
    /// Linear FP16 scRGB HDR (`DXGI_FORMAT_R16G16B16A16_FLOAT` / `1.0 = 80 nits`).
    Rgba16FScRgb,
}

/// Configuration for initializing an OS screen-capture session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSessionConfig {
    pub source_id: String,
    pub width: u32,
    pub height: u32,
    pub target_fps: u8,
    pub include_app_audio: bool,
    pub hdr_capture: bool,
    pub show_cursor: bool,
}

impl Default for CaptureSessionConfig {
    fn default() -> Self {
        Self {
            source_id: "display:0".to_owned(),
            width: 3840,
            height: 2160,
            target_fps: 60,
            include_app_audio: true,
            hdr_capture: true,
            show_cursor: true,
        }
    }
}

/// Raw video frame produced by a live OS capture stream or [`SyntheticCaptureSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedVideoFrame {
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    pub is_hdr: bool,
    pub pixel_format: CapturePixelFormat,
    pub data: Vec<u8>,
}

/// Platform [`CaptureEnumerator`] wrapping [`enumerate_capture_sources`].
#[derive(Debug, Default, Clone, Copy)]
pub struct PlatformCaptureEnumerator;

impl CaptureEnumerator for PlatformCaptureEnumerator {
    fn list_sources(&self) -> Result<Vec<CaptureSourceInfo>, VideoEngineError> {
        Ok(enumerate_capture_sources())
    }
}

/// Enumerates displays, windows, and shareable applications on the current OS.
///
/// Gracefully handles missing OS permissions (e.g. macOS Screen Recording TCC prompt not yet
/// granted) by returning an empty list instead of panicking.
#[must_use]
pub fn enumerate_capture_sources() -> Vec<CaptureSourceInfo> {
    #[cfg(target_os = "macos")]
    {
        crate::capture_macos::enumerate_sources()
    }
    #[cfg(target_os = "windows")]
    {
        crate::capture_windows::enumerate_sources()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Deterministic cross-platform capture generator for headless tests and `chaos-sim`.
#[derive(Debug, Clone)]
pub struct SyntheticCaptureSource {
    width: u32,
    height: u32,
    target_fps: u8,
    hdr: bool,
    frame_counter: u64,
}

impl SyntheticCaptureSource {
    /// Creates a new deterministic test source (e.g. `3840x2160 @ 60 fps` or `1920x1080 @ 60 fps`).
    #[must_use]
    pub fn new(width: u32, height: u32, target_fps: u8, hdr: bool) -> Self {
        Self {
            width: width.max(2),
            height: height.max(2),
            target_fps: target_fps.clamp(15, 120),
            hdr,
            frame_counter: 0,
        }
    }

    /// Convenience constructor for a 4K60 synthetic desktop source.
    #[must_use]
    pub fn uhd_4k60(hdr: bool) -> Self {
        Self::new(3840, 2160, 60, hdr)
    }

    /// Convenience constructor for a 1080p60 synthetic desktop source.
    #[must_use]
    pub fn fhd_1080p60(hdr: bool) -> Self {
        Self::new(1920, 1080, 60, hdr)
    }

    /// Advertised [`CaptureSourceInfo`] metadata for this synthetic display.
    #[must_use]
    pub fn source_info(&self) -> CaptureSourceInfo {
        CaptureSourceInfo {
            id: format!(
                "synthetic:{}x{}@{}",
                self.width, self.height, self.target_fps
            ),
            name: format!("Synthetic Test Pattern ({}x{})", self.width, self.height),
            kind: CaptureSourceKind::Display,
            width: self.width,
            height: self.height,
            is_hdr: self.hdr,
            pid: None,
        }
    }

    /// Returns the number of frames generated so far.
    #[must_use]
    pub const fn frame_count(&self) -> u64 {
        self.frame_counter
    }

    /// Generates the next compact deterministic frame descriptor/pattern payload.
    ///
    /// For CI/chaos speed at 4K60, emits a compact color-bar signature buffer rather than
    /// allocating 32 MiB per frame. Use [`Self::next_hdr_rgba_f32`] for full pixel buffers.
    pub fn next_frame(&mut self) -> CapturedVideoFrame {
        let index = self.frame_counter;
        self.frame_counter += 1;
        let pts_us = (index * 1_000_000) / u64::from(self.target_fps);

        // Deterministic 64-byte animated color-bar fingerprint.
        let mut pattern = Vec::with_capacity(64);
        pattern.extend_from_slice(&index.to_le_bytes());
        pattern.extend_from_slice(&self.width.to_le_bytes());
        pattern.extend_from_slice(&self.height.to_le_bytes());
        for i in 0..48u8 {
            pattern.push(i.wrapping_mul(5).wrapping_add(index as u8));
        }

        CapturedVideoFrame {
            width: self.width,
            height: self.height,
            pts_us,
            is_hdr: self.hdr,
            pixel_format: if self.hdr {
                CapturePixelFormat::Rgba16FScRgb
            } else {
                CapturePixelFormat::Bgra8
            },
            data: pattern,
        }
    }

    /// Renders a small linear scRGB HDR `f32` RGBA test pattern containing SDR blacks,
    /// mid-tones, diffuse white, and specular HDR highlights (`> 1.0`, up to `12.5` = `1000 nits`).
    #[must_use]
    pub fn generate_hdr_rgba_f32(width: usize, height: usize, tick: u64) -> Vec<f32> {
        let mut out = vec![0.0f32; width * height * 4];
        let bar_shift = (tick as usize) % width.max(1);
        for y in 0..height {
            for x in 0..width {
                let idx = (y * width + x) * 4;
                let region = ((x + bar_shift) * 4) / width.max(1);
                let (r, g, b) = match region % 4 {
                    0 => (0.02, 0.02, 0.02),       // deep shadow
                    1 => (0.5, 0.5, 0.5),          // mid-tone neutral
                    2 => (2.5375, 2.5375, 2.5375), // ~203 nits SDR diffuse white
                    _ => (12.5, 6.25, 3.0),        // HDR specular highlight (~1000 nits peak)
                };
                out[idx] = r;
                out[idx + 1] = g;
                out[idx + 2] = b;
                out[idx + 3] = 1.0;
            }
        }
        out
    }
}
