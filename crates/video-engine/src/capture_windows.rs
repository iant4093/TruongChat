//! Windows Graphics Capture (`windows-capture 2.0.1`) FP16 scRGB HDR capture configuration,
//! `DxgiDuplicationApi` fallback descriptor, and zero-copy `ID3D11Texture2D` metadata.

use truongchat_protocol::{CaptureSourceInfo, CaptureSourceKind};
use windows_capture::monitor::Monitor;
use windows_capture::settings::ColorFormat;
use windows_capture::window::Window;

use crate::capture::CaptureSessionConfig;

/// Preferred capture API backend selected for a Windows host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsCaptureBackend {
    /// Windows Graphics Capture (WGC) with FP16 scRGB HDR (`ColorFormat::Rgba16F`).
    WindowsGraphicsCaptureHdr,
    /// Legacy DXGI Desktop Duplication API fallback when WGC is unavailable.
    DxgiDuplicationApi,
}

/// Zero-copy GPU texture metadata describing a captured `ID3D11Texture2D` surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct D3D11TextureDesc {
    pub width: u32,
    pub height: u32,
    pub dxgi_format_rgba16f: bool,
    pub bind_shader_resource: bool,
    pub misc_shared_keyed_mutex: bool,
}

/// Returns the `windows-capture` color format matching the requested capture config.
#[must_use]
pub const fn preferred_color_format(cfg: &CaptureSessionConfig) -> ColorFormat {
    if cfg.hdr_capture {
        ColorFormat::Rgba16F
    } else {
        ColorFormat::Bgra8
    }
}

/// Builds a zero-copy `ID3D11Texture2D` descriptor suitable for ACES tone mapping and
/// NVENC / Media Foundation GPU handoff.
#[must_use]
pub const fn build_d3d11_texture_desc(cfg: &CaptureSessionConfig) -> D3D11TextureDesc {
    D3D11TextureDesc {
        width: cfg.width,
        height: cfg.height,
        dxgi_format_rgba16f: cfg.hdr_capture,
        bind_shader_resource: true,
        misc_shared_keyed_mutex: true,
    }
}

/// Selects WGC HDR when supported or falls back to `DxgiDuplicationApi`.
#[must_use]
pub fn select_windows_capture_backend(wgc_supported: bool) -> WindowsCaptureBackend {
    if wgc_supported {
        WindowsCaptureBackend::WindowsGraphicsCaptureHdr
    } else {
        WindowsCaptureBackend::DxgiDuplicationApi
    }
}

/// Enumerates monitors and capturable windows using `windows-capture`.
#[must_use]
pub fn enumerate_sources() -> Vec<CaptureSourceInfo> {
    let mut sources = Vec::new();

    if let Ok(monitors) = Monitor::enumerate() {
        for (fallback_idx, monitor) in monitors.into_iter().enumerate() {
            let idx = monitor.index().unwrap_or(fallback_idx + 1);
            let id = format!("display:{idx}");
            let name = monitor
                .name()
                .ok()
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("Display {idx}"));
            let width = monitor.width().unwrap_or(0);
            let height = monitor.height().unwrap_or(0);
            if width == 0 || height == 0 {
                continue;
            }
            sources.push(CaptureSourceInfo {
                id,
                name,
                kind: CaptureSourceKind::Display,
                width,
                height,
                is_hdr: true,
                pid: None,
            });
        }
    }

    if let Ok(windows) = Window::enumerate() {
        for window in windows {
            if !window.is_valid() {
                continue;
            }
            let title = window
                .title()
                .ok()
                .map(|t| t.trim().to_owned())
                .unwrap_or_default();
            if title.is_empty() {
                continue;
            }
            let pid = window.process_id().ok();
            let rect = window.rect().ok();
            let (width, height) = rect
                .map(|r| {
                    let w = r.right.saturating_sub(r.left).max(0) as u32;
                    let h = r.bottom.saturating_sub(r.top).max(0) as u32;
                    (w, h)
                })
                .unwrap_or((0, 0));
            if width < 64 || height < 64 {
                continue;
            }
            sources.push(CaptureSourceInfo {
                id: format!("window:{}", window.as_raw_hwnd() as usize),
                name: title,
                kind: CaptureSourceKind::Window,
                width,
                height,
                is_hdr: false,
                pid,
            });
        }
    }

    sources
}
