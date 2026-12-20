//! HDR-to-SDR ACES filmic tone mapping shaders and CPU reference NV12 converter.
//!
//! Windows scRGB (`DXGI_FORMAT_R16G16B16A16_FLOAT`) encodes `1.0` as `80 nits` reference white.
//! Scaling by `sdr_white_nits / 80.0` normalizes user SDR white level before applying the ACES
//! filmic curve and limited-range BT.709 YUV420 (NV12) conversion (`Y ∈ [16, 235]`, `UV ∈ [16, 240]`).

use crate::VideoEngineError;

/// Default ITU-R BT.2408 SDR diffuse white level in nits.
pub const DEFAULT_SDR_WHITE_NITS: f32 = 203.0;

/// scRGB reference luminance corresponding to linear value `1.0` (Windows DWM standard).
pub const SCRGB_UNIT_NITS: f32 = 80.0;

/// HLSL compute/fragment shader implementing scRGB white-level scaling, ACES filmic tone mapping,
/// and BT.709 OETF output for D3D11/D3D12 pipelines.
pub const HLSL_ACES_TONEMAP_SHADER: &str = r#"
cbuffer TonemapConstants : register(b0)
{
    float sdr_white_nits;
    float exposure;
    float2 _pad;
};

Texture2D<float4> SrcHdr : register(t0);
RWTexture2D<float4> DstSdr : register(u0);

float3 AcesFilmic(float3 x)
{
    const float a = 2.51;
    const float b = 0.03;
    const float c = 2.43;
    const float d = 0.59;
    const float e = 0.14;
    return saturate((x * (a * x + b)) / (x * (c * x + d) + e));
}

float3 LinearToBt709(float3 c)
{
    c = saturate(c);
    float3 lo = 4.5 * c;
    float3 hi = 1.099 * pow(c, 0.45) - 0.099;
    return select(c < 0.018, lo, hi);
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    float4 hdr = SrcHdr.Load(int3(id.xy, 0));
    float white_scale = max(sdr_white_nits / 80.0, 0.001);
    float3 scaled = max(hdr.rgb, 0.0) * (exposure / white_scale);
    float3 mapped = LinearToBt709(AcesFilmic(scaled));
    DstSdr[id.xy] = float4(mapped, 1.0);
}
"#;

/// WGSL compute shader implementing scRGB white-level scaling, ACES filmic tone mapping,
/// and BT.709 OETF output.
pub const WGSL_ACES_TONEMAP_SHADER: &str = r#"
struct TonemapParams {
    sdr_white_nits: f32,
    exposure: f32,
};

@group(0) @binding(0) var<uniform> params: TonemapParams;
@group(0) @binding(1) var src_hdr: texture_2d<f32>;
@group(0) @binding(2) var dst_sdr: texture_storage_2d<rgba8unorm, write>;

fn aces_filmic(x: vec3<f32>) -> vec3<f32> {
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    return clamp((x * (a * x + b)) / (x * (c * x + d) + e), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn linear_to_bt709(c_in: vec3<f32>) -> vec3<f32> {
    let c = clamp(c_in, vec3<f32>(0.0), vec3<f32>(1.0));
    let lo = 4.5 * c;
    let hi = 1.099 * pow(c, vec3<f32>(0.45)) - 0.099;
    return select(hi, lo, c < vec3<f32>(0.018));
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let hdr = textureLoad(src_hdr, vec2<i32>(id.xy), 0);
    let white_scale = max(params.sdr_white_nits / 80.0, 0.001);
    let scaled = max(hdr.rgb, vec3<f32>(0.0)) * (params.exposure / white_scale);
    let mapped = linear_to_bt709(aces_filmic(scaled));
    textureStore(dst_sdr, vec2<i32>(id.xy), vec4<f32>(mapped, 1.0));
}
"#;

/// Metal Shading Language compute kernel implementing ACES filmic HDR-to-SDR tone mapping
/// and BT.709 transfer encoding for macOS VideoToolbox input staging.
pub const METAL_ACES_TONEMAP_SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct TonemapParams {
    float sdr_white_nits;
    float exposure;
};

static inline float3 aces_filmic(float3 x) {
    const float a = 2.51f;
    const float b = 0.03f;
    const float c = 2.43f;
    const float d = 0.59f;
    const float e = 0.14f;
    return clamp((x * (a * x + b)) / (x * (c * x + d) + e), 0.0f, 1.0f);
}

static inline float3 linear_to_bt709(float3 c_in) {
    float3 c = clamp(c_in, 0.0f, 1.0f);
    float3 lo = 4.5f * c;
    float3 hi = 1.099f * pow(c, 0.45f) - 0.099f;
    return select(hi, lo, c < 0.018f);
}

kernel void tonemap_hdr_to_sdr(
    texture2d<float, access::read> src_hdr [[texture(0)]],
    texture2d<float, access::write> dst_sdr [[texture(1)]],
    constant TonemapParams& params [[buffer(0)]],
    uint2 gid [[thread_position_in_grid]]
) {
    if (gid.x >= dst_sdr.get_width() || gid.y >= dst_sdr.get_height()) {
        return;
    }
    float4 hdr = src_hdr.read(gid);
    float white_scale = max(params.sdr_white_nits / 80.0f, 0.001f);
    float3 scaled = max(hdr.rgb, 0.0f) * (params.exposure / white_scale);
    float3 mapped = linear_to_bt709(aces_filmic(scaled));
    dst_sdr.write(float4(mapped, 1.0f), gid);
}
"#;

/// Parameters controlling HDR-to-SDR tone mapping and white-level normalization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TonemapParams {
    /// Target SDR diffuse white luminance in nits (default `203.0`, Windows slider often `80..=480`).
    pub sdr_white_nits: f32,
    /// Linear exposure multiplier applied prior to ACES compression (default `1.0`).
    pub exposure: f32,
    /// Apply BT.709 OETF transfer curve after tone mapping (default `true`).
    pub apply_bt709_oetf: bool,
}

impl Default for TonemapParams {
    fn default() -> Self {
        Self {
            sdr_white_nits: DEFAULT_SDR_WHITE_NITS,
            exposure: 1.0,
            apply_bt709_oetf: true,
        }
    }
}

impl TonemapParams {
    /// Returns the Windows scRGB white-level scaling factor (`sdr_white_nits / 80.0`).
    #[must_use]
    pub fn sdr_white_scale(&self) -> f32 {
        let nits = if self.sdr_white_nits.is_finite() && self.sdr_white_nits > 0.0 {
            self.sdr_white_nits
        } else {
            DEFAULT_SDR_WHITE_NITS
        };
        (nits / SCRGB_UNIT_NITS).max(0.001)
    }
}

/// Narkowicz ACES filmic tone-mapping operator clamped to `[0.0, 1.0]`.
#[must_use]
pub fn aces_filmic_channel(x: f32) -> f32 {
    if x.is_nan() || x <= 0.0 {
        return 0.0;
    }
    if x.is_infinite() {
        return 1.0;
    }
    const A: f32 = 2.51;
    const B: f32 = 0.03;
    const C: f32 = 2.43;
    const D: f32 = 0.59;
    const E: f32 = 0.14;
    let num = x * (A * x + B);
    let den = x * (C * x + D) + E;
    let mapped = num / den;
    if !mapped.is_finite() {
        return 1.0;
    }
    mapped.clamp(0.0, 1.0)
}

/// ITU-R BT.709 opto-electronic transfer function (linear -> non-linear `[0.0, 1.0]`).
#[must_use]
pub fn linear_to_bt709_oetf(linear: f32) -> f32 {
    if !linear.is_finite() {
        return if linear.is_infinite() && linear.is_sign_positive() {
            1.0
        } else {
            0.0
        };
    }
    let c = linear.clamp(0.0, 1.0);
    if c < 0.018 {
        4.5 * c
    } else {
        1.099 * c.powf(0.45) - 0.099
    }
}

/// Tone-maps a single linear scRGB HDR pixel into `[0.0, 1.0]` SDR RGB.
#[must_use]
pub fn tonemap_hdr_pixel_to_rgb(r: f32, g: f32, b: f32, params: &TonemapParams) -> [f32; 3] {
    let exposure = if params.exposure.is_finite() {
        params.exposure.max(0.0)
    } else {
        1.0
    };
    let inv_white = exposure / params.sdr_white_scale();
    let scale_channel = |ch: f32| -> f32 {
        if ch.is_nan() || ch <= 0.0 {
            0.0
        } else if ch.is_infinite() {
            f32::INFINITY
        } else {
            ch * inv_white
        }
    };
    let mut rgb = [
        aces_filmic_channel(scale_channel(r)),
        aces_filmic_channel(scale_channel(g)),
        aces_filmic_channel(scale_channel(b)),
    ];
    if params.apply_bt709_oetf {
        rgb = [
            linear_to_bt709_oetf(rgb[0]),
            linear_to_bt709_oetf(rgb[1]),
            linear_to_bt709_oetf(rgb[2]),
        ];
    }
    rgb
}

/// Converts linear FP32/scRGB HDR RGBA pixels into limited-range BT.709 NV12 bytes.
///
/// Output layout:
/// - Y plane: `width * height` bytes strictly within `[16, 235]`
/// - Interleaved UV plane: `width * height / 2` bytes strictly within `[16, 240]`
pub fn tonemap_hdr_rgba_to_nv12(
    rgba_hdr_f32: &[f32],
    width: usize,
    height: usize,
    params: &TonemapParams,
) -> Result<Vec<u8>, VideoEngineError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(VideoEngineError::Backend(format!(
            "NV12 dimensions must be positive and even, got {width}x{height}"
        )));
    }
    let expected_floats = width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| VideoEngineError::Backend("image dimensions overflow".into()))?;
    if rgba_hdr_f32.len() != expected_floats {
        return Err(VideoEngineError::Backend(format!(
            "HDR RGBA buffer length mismatch: got {} floats, expected {expected_floats}",
            rgba_hdr_f32.len()
        )));
    }

    let luma_len = width * height;
    let chroma_len = luma_len / 2;
    let mut nv12 = vec![0u8; luma_len + chroma_len];
    let (y_plane, uv_plane) = nv12.split_at_mut(luma_len);

    // Scratch row of tone-mapped non-linear RGB for accurate 2x2 chroma box averaging.
    let mut rgb_buf = vec![[0.0f32; 3]; luma_len];

    for idx in 0..luma_len {
        let base = idx * 4;
        let rgb = tonemap_hdr_pixel_to_rgb(
            rgba_hdr_f32[base],
            rgba_hdr_f32[base + 1],
            rgba_hdr_f32[base + 2],
            params,
        );
        rgb_buf[idx] = rgb;
        let y_norm = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
        let y = (16.0 + 219.0 * y_norm).round().clamp(16.0, 235.0) as u8;
        y_plane[idx] = y;
    }

    for row in (0..height).step_by(2) {
        for col in (0..width).step_by(2) {
            let p00 = rgb_buf[row * width + col];
            let p01 = rgb_buf[row * width + col + 1];
            let p10 = rgb_buf[(row + 1) * width + col];
            let p11 = rgb_buf[(row + 1) * width + col + 1];

            let r = 0.25 * (p00[0] + p01[0] + p10[0] + p11[0]);
            let g = 0.25 * (p00[1] + p01[1] + p10[1] + p11[1]);
            let b = 0.25 * (p00[2] + p01[2] + p10[2] + p11[2]);

            let cb = (128.0 + 224.0 * (-0.114_572 * r - 0.385_428 * g + 0.500_000 * b))
                .round()
                .clamp(16.0, 240.0) as u8;
            let cr = (128.0 + 224.0 * (0.500_000 * r - 0.454_153 * g - 0.045_847 * b))
                .round()
                .clamp(16.0, 240.0) as u8;

            let uv_idx = (row / 2) * width + col;
            uv_plane[uv_idx] = cb;
            uv_plane[uv_idx + 1] = cr;
        }
    }

    Ok(nv12)
}
