//! Header-only media security guards protecting against decompression bombs and SVG XSS.
//!
//! Strictly rejects SVG MIME types (`image/svg+xml`) and `<svg`/`<?xml` byte prefixes on
//! peer-supplied media, avatars, and emotes, and validates pixel dimensions for PNG, JPEG,
//! GIF, and WebP WITHOUT decoding image pixels.

use crate::StateCrdtError;

/// Maximum allowed single image dimension (width or height) in pixels.
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;

/// Maximum allowed total image pixel count (`width * height`).
pub const MAX_IMAGE_PIXELS: u64 = 100_000_000;

/// Detected safe raster image format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
}

/// Header-parsed raster image dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width: u32,
    pub height: u32,
    pub format: ImageFormat,
}

/// Validates peer-supplied media bytes and MIME type before any decoder or renderer touches them.
///
/// Returns `Ok(Some(dims))` for safe PNG/JPEG/GIF/WebP images, or `Ok(None)` for non-image MIME
/// types (after still checking against SVG/XML spoofing when the MIME claims an image).
pub fn validate_media_mime_and_bytes(
    mime_type: &str,
    bytes: &[u8],
) -> Result<Option<ImageDimensions>, StateCrdtError> {
    let mime_lower = mime_type.trim().to_ascii_lowercase();

    if mime_lower == "image/svg+xml" || mime_lower.contains("svg") {
        return Err(StateCrdtError::MediaGuard(
            "SVG media is strictly forbidden for peer-supplied assets".into(),
        ));
    }

    if looks_like_svg_or_xml(bytes) {
        return Err(StateCrdtError::MediaGuard(
            "SVG/XML content prefix is strictly forbidden".into(),
        ));
    }

    let mime_base = mime_lower.split(';').next().unwrap_or(&mime_lower).trim();
    let format = detect_raster_format(bytes).or(match mime_base {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" | "image/jpg" => Some(ImageFormat::Jpeg),
        "image/gif" => Some(ImageFormat::Gif),
        "image/webp" => Some(ImageFormat::WebP),
        _ => None,
    });

    let Some(format) = format else {
        return Ok(None);
    };

    let (width, height) = match format {
        ImageFormat::Png => parse_png_dimensions(bytes)?,
        ImageFormat::Gif => parse_gif_dimensions(bytes)?,
        ImageFormat::WebP => parse_webp_dimensions(bytes)?,
        ImageFormat::Jpeg => parse_jpeg_dimensions(bytes)?,
    };

    validate_dimensions(width, height)?;
    Ok(Some(ImageDimensions {
        width,
        height,
        format,
    }))
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), StateCrdtError> {
    if width == 0 || height == 0 {
        return Err(StateCrdtError::MediaGuard(format!(
            "invalid image dimensions {width}x{height}"
        )));
    }
    let pixels = (width as u64) * (height as u64);
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION || pixels > MAX_IMAGE_PIXELS {
        return Err(StateCrdtError::MediaGuard(format!(
            "image dimensions {width}x{height} ({pixels} px) exceed bomb limits (max {MAX_IMAGE_DIMENSION}px side / {MAX_IMAGE_PIXELS} px)"
        )));
    }
    Ok(())
}

fn looks_like_svg_or_xml(bytes: &[u8]) -> bool {
    let mut slice = bytes;
    // Strip UTF-8 BOM if present.
    if let Some(rest) = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        slice = rest;
    }
    // Trim leading ASCII whitespace.
    let start = slice
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(slice.len());
    let head_len = slice.len().saturating_sub(start).min(64);
    let head = &slice[start..start + head_len];
    let lower: Vec<u8> = head.iter().map(u8::to_ascii_lowercase).collect();
    lower.starts_with(b"<svg") || lower.starts_with(b"<?xml") || lower.starts_with(b"<!doctype svg")
}

fn detect_raster_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::WebP)
    } else {
        None
    }
}

fn parse_png_dimensions(bytes: &[u8]) -> Result<(u32, u32), StateCrdtError> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        return Err(StateCrdtError::MediaGuard(
            "truncated or invalid PNG IHDR header".into(),
        ));
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((width, height))
}

fn parse_gif_dimensions(bytes: &[u8]) -> Result<(u32, u32), StateCrdtError> {
    if bytes.len() < 10 || (!bytes.starts_with(b"GIF87a") && !bytes.starts_with(b"GIF89a")) {
        return Err(StateCrdtError::MediaGuard(
            "truncated or invalid GIF header".into(),
        ));
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    Ok((width, height))
}

fn parse_webp_dimensions(bytes: &[u8]) -> Result<(u32, u32), StateCrdtError> {
    if bytes.len() < 20 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err(StateCrdtError::MediaGuard(
            "truncated or invalid WebP header".into(),
        ));
    }
    match &bytes[12..16] {
        b"VP8X" => {
            if bytes.len() < 30 {
                return Err(StateCrdtError::MediaGuard(
                    "truncated WebP VP8X chunk".into(),
                ));
            }
            let width =
                (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16)) + 1;
            let height =
                (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16)) + 1;
            Ok((width, height))
        }
        b"VP8L" => {
            if bytes.len() < 25 || bytes[20] != 0x2F {
                return Err(StateCrdtError::MediaGuard(
                    "truncated or invalid WebP VP8L chunk".into(),
                ));
            }
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Ok((width, height))
        }
        b"VP8 " => {
            if bytes.len() < 30 {
                return Err(StateCrdtError::MediaGuard(
                    "truncated WebP VP8 chunk".into(),
                ));
            }
            if bytes[23] != 0x9D || bytes[24] != 0x01 || bytes[25] != 0x2A {
                return Err(StateCrdtError::MediaGuard(
                    "invalid WebP VP8 frame start code".into(),
                ));
            }
            let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
            let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
            Ok((width, height))
        }
        _ => Err(StateCrdtError::MediaGuard(
            "unsupported WebP chunk header".into(),
        )),
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Result<(u32, u32), StateCrdtError> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(StateCrdtError::MediaGuard("invalid JPEG SOI marker".into()));
    }
    let mut i = 2;
    while i + 1 < bytes.len() {
        if bytes[i] != 0xFF {
            return Err(StateCrdtError::MediaGuard(
                "malformed JPEG marker stream".into(),
            ));
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;

        // Standalone markers without length.
        if marker == 0xD8 || marker == 0xD9 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            if marker == 0xD9 {
                break;
            }
            continue;
        }

        if i + 2 > bytes.len() {
            return Err(StateCrdtError::MediaGuard(
                "truncated JPEG segment length".into(),
            ));
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return Err(StateCrdtError::MediaGuard(
                "invalid JPEG segment length".into(),
            ));
        }

        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof {
            if seg_len < 7 {
                return Err(StateCrdtError::MediaGuard(
                    "truncated JPEG SOF segment".into(),
                ));
            }
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Ok((width, height));
        }

        i += seg_len;
    }

    Err(StateCrdtError::MediaGuard(
        "JPEG missing Start-Of-Frame dimension header".into(),
    ))
}
