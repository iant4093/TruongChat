//! macOS ScreenCaptureKit (`cidre 0.30.1`) source enumeration and stream configuration.
//!
//! Uses `cidre::cg::window::screen_capture_access::preflight()` so missing Screen Recording
//! permission degrades gracefully without panicking or triggering unexpected crashes.

use cidre::{arc, cf, cg, cm, cv, sc};
use truongchat_protocol::{CaptureSourceInfo, CaptureSourceKind};

use crate::capture::CaptureSessionConfig;

/// Returns `true` if the current process already holds macOS Screen Recording permission.
#[must_use]
pub fn has_screen_recording_permission() -> bool {
    cg::screen_capture_access::preflight()
}

/// Enumerates displays and onscreen windows via CoreGraphics / `cidre` without panicking
/// when Screen Recording permission has not yet been granted.
#[must_use]
pub fn enumerate_sources() -> Vec<CaptureSourceInfo> {
    let mut sources = Vec::new();

    // Main display metadata is always safe to inspect even before TCC grant.
    let has_permission = has_screen_recording_permission();
    let main_id = cg::DirectDisplayId::main();
    let main_width = main_id.pixels_wide() as u32;
    let main_height = main_id.pixels_high() as u32;
    if main_width > 0 && main_height > 0 {
        let name = if has_permission {
            format!("Main Display ({main_width}x{main_height})")
        } else {
            format!(
                "Main Display ({main_width}x{main_height}) — allow Screen Recording for windows"
            )
        };
        sources.push(CaptureSourceInfo {
            id: format!("display:{}", main_id.0),
            name,
            kind: CaptureSourceKind::Display,
            width: main_width,
            height: main_height,
            is_hdr: false,
            pid: None,
        });
    }

    // Enumerating window titles / contents requires Screen Recording permission.
    if !has_permission {
        tracing::debug!(
            "macOS Screen Recording permission not granted; returning display list only"
        );
        return sources;
    }

    let opts = cg::WindowListOpt::ON_SCREEN_ONLY | cg::WindowListOpt::EXCLUDE_DESKTOP_ELEMENTS;
    let Some(window_array) = cg::WindowList::info(opts, cg::WINDOW_ID_NULL) else {
        return sources;
    };

    for dict in window_array.iter() {
        let window_id = get_dict_i64(dict, cg::window_keys::number()).unwrap_or(0);
        if window_id <= 0 {
            continue;
        }
        let owner_pid = get_dict_i32(dict, cg::window_keys::owner_pid());
        let owner_name = get_dict_string(dict, cg::window_keys::owner_name())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Application".to_owned());
        let title = get_dict_string(dict, cg::window_keys::name())
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();

        let name = if title.is_empty() {
            owner_name.clone()
        } else {
            format!("{owner_name} — {title}")
        };

        // Read window bounds dictionary (`Width`, `Height`) if present.
        let (width, height) = get_bounds_dims(dict).unwrap_or((0, 0));
        if width < 64 || height < 64 {
            continue;
        }

        sources.push(CaptureSourceInfo {
            id: format!("window:{window_id}"),
            name,
            kind: CaptureSourceKind::Window,
            width,
            height,
            is_hdr: false,
            pid: owner_pid.and_then(|p| u32::try_from(p).ok()),
        });
    }

    sources
}

/// Builds a `cidre::sc::stream::Cfg` configured for 4K60 capture, optional per-app audio
/// loopback (`captures_audio`), and HDR (`SCCaptureDynamicRangeHDRLocalDisplay`) capture.
#[must_use]
pub fn build_sc_stream_config(cfg: &CaptureSessionConfig) -> arc::R<sc::stream::Cfg> {
    let mut stream_cfg = sc::stream::Cfg::new();
    stream_cfg.set_width(cfg.width.max(2) as usize);
    stream_cfg.set_height(cfg.height.max(2) as usize);
    let fps = f64::from(cfg.target_fps.clamp(15, 120));
    stream_cfg.set_minimum_frame_interval(cm::Time::with_secs(1.0 / fps, 600));
    stream_cfg.set_shows_cursor(cfg.show_cursor);
    stream_cfg.set_queue_depth(5);
    stream_cfg.set_pixel_format(cv::PixelFormat::_32_BGRA);
    stream_cfg.set_captures_audio(cfg.include_app_audio);
    stream_cfg.set_capture_dynamic_range(if cfg.hdr_capture {
        sc::CaptureDynamicRange::HdrLocalDisplay
    } else {
        sc::CaptureDynamicRange::Sdr
    });
    stream_cfg
}

/// Converts a `ScreenCaptureKit` [`cm::SampleBuf`] presentation timestamp into microseconds.
#[must_use]
pub fn sample_buf_pts_us(sample_buf: &cm::SampleBuf) -> Option<u64> {
    cm_time_to_us(sample_buf.pts())
}

/// Converts a CoreMedia [`cm::Time`] value to unsigned microseconds.
#[must_use]
pub fn cm_time_to_us(time: cm::Time) -> Option<u64> {
    if time.scale <= 0 || time.value < 0 {
        return None;
    }
    let micros = (i128::from(time.value) * 1_000_000) / i128::from(time.scale);
    u64::try_from(micros).ok()
}

fn get_dict_string(
    dict: &cf::DictionaryOf<cf::String, cf::Type>,
    key: &cf::String,
) -> Option<String> {
    let val = dict.get(key)?;
    if val.get_type_id() != cf::String::type_id() {
        return None;
    }
    // SAFETY: We verified the CoreFoundation runtime type ID matches `CFString`.
    let cf_str = unsafe { &*(val as *const cf::Type).cast::<cf::String>() };
    Some(cf_str.to_string())
}

fn get_dict_i64(dict: &cf::DictionaryOf<cf::String, cf::Type>, key: &cf::String) -> Option<i64> {
    let val = dict.get(key)?;
    if val.get_type_id() != cf::Number::type_id() {
        return None;
    }
    // SAFETY: We verified the CoreFoundation runtime type ID matches `CFNumber`.
    let cf_num = unsafe { &*(val as *const cf::Type).cast::<cf::Number>() };
    cf_num.to_i64()
}

fn get_dict_i32(dict: &cf::DictionaryOf<cf::String, cf::Type>, key: &cf::String) -> Option<i32> {
    let val = dict.get(key)?;
    if val.get_type_id() != cf::Number::type_id() {
        return None;
    }
    // SAFETY: We verified the CoreFoundation runtime type ID matches `CFNumber`.
    let cf_num = unsafe { &*(val as *const cf::Type).cast::<cf::Number>() };
    cf_num.to_i32()
}

fn get_bounds_dims(dict: &cf::DictionaryOf<cf::String, cf::Type>) -> Option<(u32, u32)> {
    let bounds_val = dict.get(cg::window_keys::bounds())?;
    if bounds_val.get_type_id() != cf::Dictionary::type_id() {
        return None;
    }
    // SAFETY: We verified the CoreFoundation runtime type ID matches `CFDictionary`.
    let bounds_dict = unsafe {
        &*(bounds_val as *const cf::Type).cast::<cf::DictionaryOf<cf::String, cf::Type>>()
    };
    let w_key = cf::String::from_str("Width");
    let h_key = cf::String::from_str("Height");
    let w = get_dict_i64(bounds_dict, &w_key)?;
    let h = get_dict_i64(bounds_dict, &h_key)?;
    Some((u32::try_from(w.max(0)).ok()?, u32::try_from(h.max(0)).ok()?))
}
