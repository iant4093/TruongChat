//! Comprehensive unit & integration tests for `truongchat-video-engine`.

use truongchat_protocol::{
    LOOPBACK_VIDEO_HEADER_BYTES, LOOPBACK_VIDEO_MAGIC, LoopbackVideoPacket, ScreenShareConfig,
    StreamQualityRung, VideoCodec, ViewerCodecCapabilities,
};
use truongchat_video_engine::{
    AV_SYNC_THRESHOLD_US, AvSyncController, AvSyncDecision, DualRungConfig, DualRungEncoder,
    FramePacer, HLSL_ACES_TONEMAP_SHADER, METAL_ACES_TONEMAP_SHADER, MonotonicClock,
    SyntheticCaptureSource, TonemapParams, VideoEncoder, WGSL_ACES_TONEMAP_SHADER,
    aces_filmic_channel, enumerate_capture_sources, negotiate_codec, to_loopback_ws_bytes,
    tonemap_hdr_rgba_to_nv12,
};

#[test]
fn hdr_to_sdr_tonemap_preserves_highlights_and_bt709_nv12_bounds() {
    let width = 32usize;
    let height = 16usize;
    let hdr_rgba = SyntheticCaptureSource::generate_hdr_rgba_f32(width, height, 0);
    let params = TonemapParams::default();

    let nv12 =
        tonemap_hdr_rgba_to_nv12(&hdr_rgba, width, height, &params).expect("valid HDR->NV12");
    assert_eq!(nv12.len(), width * height * 3 / 2);

    let (y_plane, uv_plane) = nv12.split_at(width * height);
    for &y in y_plane {
        assert!((16..=235).contains(&y), "Y sample out of BT.709 range: {y}");
    }
    for &uv in uv_plane {
        assert!(
            (16..=240).contains(&uv),
            "UV sample out of BT.709 range: {uv}"
        );
    }

    // Verify monotonic highlight roll-off without clipping or washing out shadows.
    let shadow_y = y_plane[1];
    let midtone_y = y_plane[width / 4 + 1];
    let white_y = y_plane[width / 2 + 1];
    let peak_hdr_y = y_plane[width * 3 / 4 + 1];

    assert!(shadow_y < midtone_y, "shadow={shadow_y} mid={midtone_y}");
    assert!(midtone_y < white_y, "mid={midtone_y} white={white_y}");
    assert!(white_y < peak_hdr_y, "white={white_y} peak={peak_hdr_y}");
    assert!(peak_hdr_y <= 235);

    // ACES filmic highlights (> 1.0) stay strictly bounded and smooth.
    assert!(aces_filmic_channel(0.0) == 0.0);
    assert!(aces_filmic_channel(1.0) < aces_filmic_channel(4.0));
    assert!(aces_filmic_channel(4.0) < aces_filmic_channel(12.5));
    assert!(aces_filmic_channel(100.0) <= 1.0);

    // Verify GPU shader sources ship with ACES & Windows scRGB white-level scaling.
    assert!(HLSL_ACES_TONEMAP_SHADER.contains("sdr_white_nits / 80.0"));
    assert!(WGSL_ACES_TONEMAP_SHADER.contains("sdr_white_nits / 80.0"));
    assert!(METAL_ACES_TONEMAP_SHADER.contains("sdr_white_nits / 80.0"));
}

#[test]
fn tonemap_rejects_odd_dimensions() {
    let buf = vec![0.0f32; 3 * 2 * 4];
    let err = tonemap_hdr_rgba_to_nv12(&buf, 3, 2, &TonemapParams::default());
    assert!(err.is_err());
}

#[test]
fn codec_negotiation_enforces_hw_common_denominator() {
    let hw_av1 = ViewerCodecCapabilities {
        supports_av1_hw: true,
        supports_hevc_hw: true,
        supports_h264_hw: true,
        max_width: 3840,
        max_height: 2160,
    };
    let hw_hevc = ViewerCodecCapabilities {
        supports_av1_hw: false,
        supports_hevc_hw: true,
        supports_h264_hw: true,
        max_width: 3840,
        max_height: 2160,
    };
    let hw_h264 = ViewerCodecCapabilities {
        supports_av1_hw: false,
        supports_hevc_hw: false,
        supports_h264_hw: true,
        max_width: 1920,
        max_height: 1080,
    };

    // All AV1 HW -> AV1.
    assert_eq!(
        negotiate_codec(VideoCodec::Av1, &hw_av1, &[hw_av1.clone(), hw_av1.clone()]),
        VideoCodec::Av1
    );
    // One viewer lacks AV1 HW -> HEVC.
    assert_eq!(
        negotiate_codec(VideoCodec::Av1, &hw_av1, &[hw_av1.clone(), hw_hevc.clone()]),
        VideoCodec::Hevc
    );
    // Sender lacks AV1 HW -> HEVC even if viewers support AV1.
    assert_eq!(
        negotiate_codec(VideoCodec::Av1, &hw_hevc, std::slice::from_ref(&hw_av1)),
        VideoCodec::Hevc
    );
    // Any viewer lacks HEVC HW -> H.264 High 5.2.
    assert_eq!(
        negotiate_codec(
            VideoCodec::Hevc,
            &hw_hevc,
            &[hw_hevc.clone(), hw_h264.clone()]
        ),
        VideoCodec::H264
    );
    assert_eq!(
        negotiate_codec(VideoCodec::Av1, &hw_av1, &[hw_av1.clone(), hw_h264]),
        VideoCodec::H264
    );
}

#[test]
fn frame_pacer_repeats_last_frame_during_idle_and_coalesces_bursts() {
    let mut pacer = FramePacer::new(60);
    let interval = pacer.frame_interval_us();
    assert_eq!(interval, 16_666);

    // No frame submitted yet -> nothing emitted.
    assert!(pacer.tick(0).is_none());

    // Submit a single frame and advance across 4 cadence slots (1 unique + 3 repeats).
    pacer.submit_source_frame(0, 3840, 2160, vec![0xAA; 8]);
    let f0 = pacer.tick(0).expect("initial frame");
    assert!(!f0.is_repeat);
    assert_eq!(f0.frame_index, 0);

    // Before next interval elapses -> no frame due.
    assert!(pacer.tick(interval / 2).is_none());

    let f1 = pacer.tick(interval).expect("idle repeat 1");
    assert!(f1.is_repeat);
    assert_eq!(f1.data, f0.data);

    let f2 = pacer.tick(interval * 2).expect("idle repeat 2");
    assert!(f2.is_repeat);
    let f3 = pacer.tick(interval * 3).expect("idle repeat 3");
    assert!(f3.is_repeat);

    // Submit two frames before next tick -> first is coalesced (dropped).
    pacer.submit_source_frame(interval * 4, 3840, 2160, vec![0xBB; 8]);
    pacer.submit_source_frame(interval * 4 + 1000, 3840, 2160, vec![0xCC; 8]);
    let f4 = pacer.tick(interval * 4).expect("coalesced unique frame");
    assert!(!f4.is_repeat);
    assert_eq!(f4.data, vec![0xCC; 8]);

    let metrics = pacer.metrics();
    assert_eq!(metrics.emitted_frames, 5);
    assert_eq!(metrics.unique_frames, 2);
    assert_eq!(metrics.repeated_frames, 3);
    assert_eq!(metrics.dropped_frames, 1);
}

#[test]
fn monotonic_clock_and_av_sync_enforce_25ms_threshold() {
    let clock = MonotonicClock::new();
    let t0 = clock.now_us();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let t1 = clock.now_us();
    assert!(t1 >= t0, "monotonic clock went backwards: {t0} -> {t1}");

    let sync = AvSyncController::new(AV_SYNC_THRESHOLD_US);
    assert_eq!(
        sync.evaluate_video_pts(100_000, 100_000),
        AvSyncDecision::Present { delta_us: 0 }
    );
    assert_eq!(
        sync.evaluate_video_pts(125_000, 100_000),
        AvSyncDecision::Present { delta_us: 25_000 }
    );
    assert_eq!(
        sync.evaluate_video_pts(75_000, 100_000),
        AvSyncDecision::Present { delta_us: -25_000 }
    );
    assert_eq!(
        sync.evaluate_video_pts(60_000, 100_000),
        AvSyncDecision::DropLate { delta_us: -40_000 }
    );
    assert_eq!(
        sync.evaluate_video_pts(140_000, 100_000),
        AvSyncDecision::RepeatEarly { delta_us: 40_000 }
    );
    assert_eq!(sync.counters(), (3, 1, 1));
    assert_eq!(sync.last_offset_us(), 40_000);
}

#[test]
fn dual_rung_encoder_roundtrips_tcv1_loopback_packets_and_pli() {
    let share_cfg = ScreenShareConfig {
        source_id: "synthetic:4k60".into(),
        include_app_audio: true,
        target_fps: 60,
        max_bitrate_kbps: 24_000,
        preferred_codec: VideoCodec::Hevc,
        hdr_to_sdr: true,
    };
    let dual_cfg = DualRungConfig::from_share_config(&share_cfg);
    let mut encoder = DualRungEncoder::with_gop_frames(dual_cfg, 60);
    let mut source = SyntheticCaptureSource::uhd_4k60(true);

    // Frame 0: both rungs emit keyframes with gop_id = 1.
    let s0 = source.next_frame();
    let (p0, f0) = encoder.encode_pair(s0.pts_us, &s0.data);
    assert!(p0.is_keyframe);
    assert!(f0.is_keyframe);
    assert_eq!(p0.track_rung, StreamQualityRung::Primary4k60);
    assert_eq!(f0.track_rung, StreamQualityRung::Fallback1080p60);
    assert_eq!(p0.gop_id, 1);
    assert_eq!(f0.gop_id, 1);
    assert_eq!(p0.width, 3840);
    assert_eq!(f0.width, 1920);
    // HEVC Annex-B start code + VPS NAL header.
    assert_eq!(&p0.data[0..5], &[0x00, 0x00, 0x00, 0x01, 0x40]);

    // Frame 1: inter-predicted delta frames in same GoP.
    let s1 = source.next_frame();
    let (p1, f1) = encoder.encode_pair(s1.pts_us, &s1.data);
    assert!(!p1.is_keyframe);
    assert!(!f1.is_keyframe);
    assert_eq!(p1.gop_id, 1);
    assert_eq!(p1.frame_index, 1);
    assert_eq!(f1.frame_index, 1);

    // Explicit PLI force_keyframe advances gop_id immediately.
    encoder.force_keyframe();
    let s2 = source.next_frame();
    let (p2, f2) = encoder.encode_pair(s2.pts_us, &s2.data);
    assert!(p2.is_keyframe);
    assert!(f2.is_keyframe);
    assert_eq!(p2.gop_id, 2);
    assert_eq!(f2.gop_id, 2);

    // Bitrate update & drain_frames trait methods work cleanly.
    encoder
        .set_bitrate_kbps(StreamQualityRung::Fallback1080p60, 4_500)
        .expect("set bitrate");
    let s3 = source.next_frame();
    encoder.submit_frame(s3.pts_us, &s3.data);
    assert_eq!(encoder.drain_frames().len(), 2);

    // Round-trip both Primary4k60 and Fallback1080p60 through TCV1 binary WS encoding.
    let ws_primary = to_loopback_ws_bytes(&p0, -1_250);
    assert_eq!(&ws_primary[0..4], &LOOPBACK_VIDEO_MAGIC);
    assert!(ws_primary.len() > LOOPBACK_VIDEO_HEADER_BYTES);
    let dec_p = LoopbackVideoPacket::decode_ws_binary(&ws_primary).expect("decode TCV1 primary");
    assert_eq!(dec_p.codec, VideoCodec::Hevc);
    assert!(dec_p.is_keyframe);
    assert!(!dec_p.is_fallback_1080p);
    assert_eq!(dec_p.width, 3840);
    assert_eq!(dec_p.height, 2160);
    assert_eq!(dec_p.gop_id, 1);
    assert_eq!(dec_p.pts_us, p0.pts_us);
    assert_eq!(dec_p.audio_clock_offset_us, -1_250);
    assert_eq!(dec_p.payload, p0.data);

    let ws_fallback = DualRungEncoder::to_loopback_ws_bytes(&f2, 500);
    let dec_f = LoopbackVideoPacket::decode_ws_binary(&ws_fallback).expect("decode TCV1 fallback");
    assert!(dec_f.is_fallback_1080p);
    assert_eq!(dec_f.width, 1920);
    assert_eq!(dec_f.height, 1080);
    assert_eq!(dec_f.gop_id, 2);
}

#[test]
fn enumerate_capture_sources_does_not_panic() {
    let _sources = enumerate_capture_sources();
}

#[test]
fn tonemap_sanitizes_nan_inf_negative_and_extreme_hdr_pixels() {
    let width = 4usize;
    let height = 2usize;
    // 8 HDR RGBA pixels exercising NaN, +Inf, -Inf, negative scRGB, zero, and huge finite values.
    let pixels: Vec<f32> = vec![
        f32::NAN,
        f32::NAN,
        f32::NAN,
        1.0,
        f32::INFINITY,
        f32::INFINITY,
        f32::INFINITY,
        1.0,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
        1.0,
        -5.0,
        -0.25,
        -100.0,
        1.0,
        1e30,
        1e30,
        1e30,
        1.0,
        f32::NAN,
        f32::INFINITY,
        -2.0,
        f32::NAN,
        0.0,
        0.0,
        0.0,
        1.0,
        10.0,
        f32::NEG_INFINITY,
        f32::NAN,
        1.0,
    ];

    for params in [
        TonemapParams::default(),
        TonemapParams {
            sdr_white_nits: f32::NAN,
            exposure: f32::NAN,
            apply_bt709_oetf: true,
        },
        TonemapParams {
            sdr_white_nits: 0.0,
            exposure: f32::INFINITY,
            apply_bt709_oetf: false,
        },
        TonemapParams {
            sdr_white_nits: -200.0,
            exposure: f32::NEG_INFINITY,
            apply_bt709_oetf: true,
        },
    ] {
        let nv12 = tonemap_hdr_rgba_to_nv12(&pixels, width, height, &params)
            .expect("non-finite HDR pixels must sanitize cleanly");
        assert_eq!(nv12.len(), width * height * 3 / 2);
        let (y_plane, uv_plane) = nv12.split_at(width * height);
        for &y in y_plane {
            assert!((16..=235).contains(&y), "Y sample out of [16, 235]: {y}");
        }
        for &uv in uv_plane {
            assert!((16..=240).contains(&uv), "UV sample out of [16, 240]: {uv}");
        }
    }

    // Verify specific ACES edge outputs stay finite and ordered.
    assert_eq!(aces_filmic_channel(f32::NAN), 0.0);
    assert_eq!(aces_filmic_channel(f32::NEG_INFINITY), 0.0);
    assert_eq!(aces_filmic_channel(-10.0), 0.0);
    assert_eq!(aces_filmic_channel(f32::INFINITY), 1.0);
    assert_eq!(aces_filmic_channel(1e30), 1.0);
}

#[test]
fn frame_pacer_clamps_zero_target_fps_safely() {
    let mut pacer = FramePacer::new(0);
    assert!(pacer.target_fps() >= 1);
    assert_eq!(pacer.target_fps(), 15);
    assert_eq!(pacer.frame_interval_us(), 1_000_000 / 15);

    pacer.submit_source_frame(0, 640, 480, vec![0x11; 4]);
    let f0 = pacer.tick(0).expect("first frame emitted without panic");
    assert_eq!(f0.frame_index, 0);
    assert!(!f0.is_repeat);
}
