use std::f32::consts::PI;
use std::sync::Arc;

use truongchat_audio_engine::{
    AUDIO_DSP_FRAME_SAMPLES_10MS, AUDIO_FRAME_SAMPLES_20MS, AUDIO_SAMPLE_RATE_HZ,
    AdaptiveJitterBuffer, AudioMixer, CaptureDspPipeline, DecodedSoundboardClip, DriftResampler,
    JitterOutput, MAX_JITTER_TARGET_MS, MIN_JITTER_TARGET_MS, MixerControls, PttController,
    SoundboardTrack, VoiceDecoder, VoiceEncoder, VoiceEngine, VoiceEngineMode, VoicePacketMeta,
    check_input_monitoring_permission, compute_rms_db, create_render_ref_channel,
    detect_bluetooth_hfp, has_bluetooth_hfp_conflict, seq_diff,
};
use truongchat_protocol::{
    AudioDeviceInfo, NoiseSuppressionMode, PeerId, VOICE_DATAGRAM_VERSION, VOICE_FLAG_STEREO,
    VoiceConfig, VoiceDatagramPacket,
};

fn sine_wave(freq_hz: f32, samples_per_ch: usize, channels: usize, amplitude: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity(samples_per_ch * channels);
    for i in 0..samples_per_ch {
        let t = i as f32 / AUDIO_SAMPLE_RATE_HZ as f32;
        let v = (2.0 * PI * freq_hz * t).sin() * amplitude;
        for _ in 0..channels {
            out.push(v);
        }
    }
    out
}

fn make_packet(seq: u16, ssrc: u32, payload: Vec<u8>) -> VoiceDatagramPacket {
    VoiceDatagramPacket {
        version: VOICE_DATAGRAM_VERSION,
        flags: 0,
        sequence: seq,
        timestamp_samples: u32::from(seq) * AUDIO_FRAME_SAMPLES_20MS as u32,
        epoch_id: 1,
        sender_ssrc: ssrc,
        opus_payload: payload,
    }
}

fn make_peer_id(seed: u8) -> PeerId {
    PeerId::from_bytes([seed; 32])
}

#[test]
fn opus_mono_voip_and_stereo_music_roundtrip_plus_plc() {
    // 1. Mono VoIP (with in-band FEC & DTX enabled).
    let mut voip_enc = VoiceEncoder::new(false, 64).expect("voip encoder init");
    let mut voip_dec = VoiceDecoder::new(1).expect("voip decoder init");
    let mono_in = sine_wave(440.0, AUDIO_FRAME_SAMPLES_20MS, 1, 0.4);
    let mut pkt_buf = [0u8; 4000];
    let mut mono_out = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS];

    let mut last_packet = Vec::new();
    for frame_idx in 0..5u16 {
        let n = voip_enc
            .encode_into(&mono_in, AUDIO_FRAME_SAMPLES_20MS, &mut pkt_buf)
            .expect("voip encode");
        assert!(n > 0);
        let decoded_samples = voip_dec
            .decode(&pkt_buf[..n], AUDIO_FRAME_SAMPLES_20MS, &mut mono_out)
            .expect("voip decode");
        assert_eq!(decoded_samples, AUDIO_FRAME_SAMPLES_20MS);
        assert!(mono_out.iter().all(|s| s.is_finite()));
        if frame_idx == 4 {
            last_packet = pkt_buf[..n].to_vec();
        }
    }
    let rms_db = compute_rms_db(&mono_out);
    assert!(
        rms_db > -25.0,
        "expected audible mono round-trip, got {rms_db} dB"
    );

    // Packet Loss Concealment on dropped frame.
    let mut plc_out = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS];
    let plc_samples = voip_dec
        .decode_plc(AUDIO_FRAME_SAMPLES_20MS, &mut plc_out)
        .expect("plc decode");
    assert_eq!(plc_samples, AUDIO_FRAME_SAMPLES_20MS);
    assert!(plc_out.iter().all(|s| s.is_finite()));

    // FEC recovery path (falls back cleanly to PLC when frame has no redundant SILK copy).
    let mut fec_out = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS];
    let fec_samples = voip_dec
        .decode_fec_or_plc(&last_packet, AUDIO_FRAME_SAMPLES_20MS, &mut fec_out)
        .expect("fec or plc decode");
    assert_eq!(fec_samples, AUDIO_FRAME_SAMPLES_20MS);
    assert!(fec_out.iter().all(|s| s.is_finite()));

    // 2. Stereo uncapped high-bitrate music mode (512 kbps).
    let mut music_enc = VoiceEncoder::new(true, 512).expect("stereo encoder init");
    let mut music_dec = VoiceDecoder::new(2).expect("stereo decoder init");
    assert!(music_enc.is_stereo_music_mode());
    assert_eq!(music_enc.channels(), 2);

    let stereo_in = sine_wave(523.25, AUDIO_FRAME_SAMPLES_20MS, 2, 0.5);
    let mut stereo_out = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];
    for seq in 0..4u16 {
        let pkt = music_enc
            .encode_datagram(
                &stereo_in,
                AUDIO_FRAME_SAMPLES_20MS,
                VoicePacketMeta {
                    sequence: seq,
                    timestamp_samples: u32::from(seq) * AUDIO_FRAME_SAMPLES_20MS as u32,
                    epoch_id: 1,
                    sender_ssrc: 42,
                    is_dtx: false,
                    is_app_audio: false,
                },
            )
            .expect("stereo encode_datagram");
        assert_ne!(pkt.flags & VOICE_FLAG_STEREO, 0);
        let decoded = music_dec
            .decode(&pkt.opus_payload, AUDIO_FRAME_SAMPLES_20MS, &mut stereo_out)
            .expect("stereo decode");
        assert_eq!(decoded, AUDIO_FRAME_SAMPLES_20MS);
        assert!(stereo_out.iter().all(|s| s.is_finite()));
    }
    let stereo_rms = compute_rms_db(&stereo_out);
    assert!(
        stereo_rms > -25.0,
        "expected audible stereo round-trip, got {stereo_rms} dB"
    );
}

#[test]
fn mixer_nine_peers_at_200_pct_with_ducking_and_tanh_limiter() {
    let controls = Arc::new(MixerControls::default());
    controls.set_duck_screen_share_pct(50);
    controls.set_master_gain(1.5);

    let mut mixer = AudioMixer::new(Arc::clone(&controls));
    let (mut app_tx, app_rx) = rtrb::RingBuffer::<f32>::new(AUDIO_FRAME_SAMPLES_20MS * 2 * 4);
    let (aec_tx, mut aec_rx) = create_render_ref_channel();
    mixer.set_app_audio_consumer(app_rx);
    mixer.set_aec_render_ref_producer(aec_tx);

    // Push 9 simultaneous loud peers at 200% volume (2.0).
    let mut peer_ids: [Option<PeerId>; 10] = std::array::from_fn(|_| None);
    let mut producers = Vec::new();
    for (i, slot) in peer_ids.iter_mut().enumerate().take(9) {
        let pid = make_peer_id(i as u8 + 1);
        let (prod, cons, meter) = AudioMixer::create_peer_channel(pid.clone(), i);
        meter.set_volume(2.0);
        mixer.attach_peer_slot(i, cons, meter);
        *slot = Some(pid);
        producers.push(prod);
    }

    let loud_stereo = sine_wave(300.0, AUDIO_FRAME_SAMPLES_20MS, 2, 0.85);
    for prod in &mut producers {
        for &s in &loud_stereo {
            prod.producer.push(s).expect("peer push");
        }
    }
    // Feed NaN/Inf edge samples through app audio bus too, ensuring limiter sanitizes cleanly.
    let mut app_audio = sine_wave(1000.0, AUDIO_FRAME_SAMPLES_20MS, 2, 0.6);
    app_audio[10] = f32::NAN;
    app_audio[11] = f32::INFINITY;
    app_audio[12] = f32::NEG_INFINITY;
    for &s in &app_audio {
        app_tx.push(s).expect("app audio push");
    }

    let mut out = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];
    let any_speaking = mixer.mix_into(&mut out);
    assert!(any_speaking, "9 loud peers must trigger speaking state");

    // Verify automatic ducking engaged (< 1.0).
    assert!(
        mixer.current_duck_gain() < 0.9,
        "expected ducking gain < 0.9, got {}",
        mixer.current_duck_gain()
    );

    // Every single output sample must be strictly finite and within [-1.0, 1.0].
    for (idx, &s) in out.iter().enumerate() {
        assert!(s.is_finite(), "non-finite sample at index {idx}: {s}");
        assert!(
            (-1.0..=1.0).contains(&s),
            "sample out of [-1.0, 1.0] at index {idx}: {s}"
        );
    }

    // AEC3 render reference must have received the mono downmix of this 20 ms frame (960 samples).
    assert_eq!(aec_rx.slots(), AUDIO_FRAME_SAMPLES_20MS);
    let _ = aec_rx.pop().unwrap();

    // Speaking level snapshots must report all 9 active peers.
    let levels = mixer.snapshot_levels(&peer_ids);
    assert_eq!(levels.len(), 9);
    assert!(levels.iter().all(|l| l.is_speaking && l.rms_db > -20.0));
}

#[test]
fn adaptive_jitter_buffer_reordering_burst_loss_and_latency_bounds() {
    assert_eq!(seq_diff(0, u16::MAX), 1);
    assert_eq!(seq_diff(u16::MAX, 0), -1);

    let mut jb = AdaptiveJitterBuffer::new(40);
    assert_eq!(jb.target_latency_ms(), 40);

    // Out-of-order arrival: seq 2 arrives before seq 1 and seq 0.
    assert!(jb.push(make_packet(2, 7, vec![2]), 40));
    assert!(jb.push(make_packet(0, 7, vec![0]), 45));
    // Initial target is 40 ms (2 frames), so we can immediately pop in strict order starting at 0.
    match jb.pop() {
        JitterOutput::Packet(p) => assert_eq!(p.sequence, 0),
        other => panic!("expected seq 0, got {other:?}"),
    }
    // Seq 1 is missing while seq 2 is already buffered -> RecoverWithFec.
    match jb.pop() {
        JitterOutput::RecoverWithFec {
            missing_seq,
            next_packet,
        } => {
            assert_eq!(missing_seq, 1);
            assert_eq!(next_packet.sequence, 2);
        }
        other => panic!("expected FEC recovery for seq 1, got {other:?}"),
    }
    match jb.pop() {
        JitterOutput::Packet(p) => assert_eq!(p.sequence, 2),
        other => panic!("expected seq 2, got {other:?}"),
    }

    // Burst loss: pop 5 missing frames in a row -> PLC + target latency grows, capped at 120 ms.
    for expected_missing in 3..8u16 {
        match jb.pop() {
            JitterOutput::Plc { missing_seq } => assert_eq!(missing_seq, expected_missing),
            other => panic!("expected PLC for seq {expected_missing}, got {other:?}"),
        }
        assert!(jb.target_latency_ms() >= MIN_JITTER_TARGET_MS);
        assert!(jb.target_latency_ms() <= MAX_JITTER_TARGET_MS);
    }
    assert!(
        jb.target_latency_ms() > 40,
        "expected target latency to adapt upward on burst loss, got {}",
        jb.target_latency_ms()
    );
    assert_eq!(
        jb.target_latency_ms(),
        MAX_JITTER_TARGET_MS.min(jb.target_latency_ms())
    );

    // Verify 16-bit sequence wraparound works cleanly.
    let mut wrap_jb = AdaptiveJitterBuffer::new(20);
    wrap_jb.push(make_packet(u16::MAX, 9, vec![1]), 0);
    wrap_jb.push(make_packet(0, 9, vec![2]), 20);
    wrap_jb.push(make_packet(1, 9, vec![3]), 40);
    assert_eq!(
        match wrap_jb.pop() {
            JitterOutput::Packet(p) => p.sequence,
            other => panic!("unexpected {other:?}"),
        },
        u16::MAX
    );
    assert_eq!(
        match wrap_jb.pop() {
            JitterOutput::Packet(p) => p.sequence,
            other => panic!("unexpected {other:?}"),
        },
        0
    );
    assert_eq!(
        match wrap_jb.pop() {
            JitterOutput::Packet(p) => p.sequence,
            other => panic!("unexpected {other:?}"),
        },
        1
    );

    let stats = jb.stats();
    assert!(stats.packets_reordered >= 1);
    assert!(stats.fec_recoveries >= 1);
    assert!(stats.plc_frames >= 5);
}

#[test]
fn capture_dsp_rubato_44k1_to_48k_aec3_and_ns_modes() {
    // 1. Standalone rubato 44.1 kHz -> 48 kHz drift resampling test.
    let mut resampler = DriftResampler::new(44_100, 48_000, 1, 441).expect("rubato init");
    let mut input_44k1 = Vec::with_capacity(4410);
    for i in 0..4410 {
        let t = i as f32 / 44_100.0;
        input_44k1.push((2.0 * PI * 440.0 * t).sin() * 0.4);
    }
    let mut out_48k = Vec::new();
    resampler
        .process_chunk(&input_44k1, &mut out_48k)
        .expect("rubato resample");
    // 100 ms at 48 kHz is ~4800 samples (allow small filter startup latency margin).
    assert!(
        (4500..=5000).contains(&out_48k.len()),
        "expected ~4800 resampled samples, got {}",
        out_48k.len()
    );
    assert!(out_48k.iter().all(|s| s.is_finite()));

    // Slight clock-drift trim must succeed without error.
    resampler
        .set_drift_ratio_relative(1.0005)
        .expect("drift adjust");
    resampler
        .process_chunk(&input_44k1[..882], &mut out_48k)
        .expect("rubato drift chunk");

    // 2. CaptureDspPipeline across all three NS modes with AEC3 render reference fed first.
    for mode in [
        NoiseSuppressionMode::RnNoise,
        NoiseSuppressionMode::Studio,
        NoiseSuppressionMode::Off,
    ] {
        let mut dsp = CaptureDspPipeline::new(44_100, mode, true, 1.0).expect("dsp init");
        let mut resampled = Vec::new();
        dsp.resample_to_48k(&input_44k1[..1323], &mut resampled)
            .expect("pipeline resample");
        assert!(resampled.len() >= AUDIO_DSP_FRAME_SAMPLES_10MS);

        let render_vec = sine_wave(600.0, AUDIO_DSP_FRAME_SAMPLES_10MS, 1, 0.3);
        let render_frame: [f32; AUDIO_DSP_FRAME_SAMPLES_10MS] =
            render_vec.try_into().expect("480 samples");

        let mut capture_vec = sine_wave(350.0, AUDIO_DSP_FRAME_SAMPLES_10MS, 1, 0.4);
        // Add simulated echo leak from render reference.
        for (c, &r) in capture_vec.iter_mut().zip(render_frame.iter()) {
            *c += r * 0.25;
        }
        let mut capture_frame: [f32; AUDIO_DSP_FRAME_SAMPLES_10MS] =
            capture_vec.try_into().expect("480 samples");

        let mut last_stats = None;
        for _ in 0..4 {
            dsp.feed_render_reference_10ms(&render_frame);
            let mut work = capture_frame;
            last_stats = Some(dsp.process_10ms(&mut work));
            assert!(
                work.iter()
                    .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
            );
            capture_frame = work;
        }
        let stats = last_stats.unwrap();
        assert!(stats.rms_db.is_finite());
        assert!((0.0..=1.0).contains(&stats.vad_probability));
        let metrics = dsp.aec_metrics();
        assert!(metrics.delay_ms >= 0);
    }
}

#[test]
fn bluetooth_hfp_detection_and_conflict_checks() {
    assert!(detect_bluetooth_hfp("AirPods Pro Hands-Free AG Audio"));
    assert!(detect_bluetooth_hfp("WH-1000XM5 Hands-Free"));
    assert!(detect_bluetooth_hfp("Bluetooth Headset (HFP)"));
    assert!(!detect_bluetooth_hfp("Shure SM7B USB Microphone"));
    assert!(!detect_bluetooth_hfp("Scarlett 2i2 Stereo"));

    let bt_in = AudioDeviceInfo {
        id: "in-1".into(),
        name: "AirPods Pro Hands-Free".into(),
        is_input: true,
        is_default: true,
        is_bluetooth_hfp: detect_bluetooth_hfp("AirPods Pro Hands-Free"),
        sample_rate_hz: 16_000,
        channels: 1,
    };
    let bt_out = AudioDeviceInfo {
        id: "out-1".into(),
        name: "AirPods Pro Stereo".into(),
        is_input: false,
        is_default: true,
        is_bluetooth_hfp: false,
        sample_rate_hz: 48_000,
        channels: 2,
    };
    let usb_in = AudioDeviceInfo {
        id: "in-2".into(),
        name: "Shure MV7 USB".into(),
        is_input: true,
        is_default: false,
        is_bluetooth_hfp: false,
        sample_rate_hz: 48_000,
        channels: 1,
    };

    assert!(has_bluetooth_hfp_conflict(&bt_in, &bt_out));
    assert!(!has_bluetooth_hfp_conflict(&usb_in, &bt_out));
}

#[test]
fn ptt_controller_and_soundboard_mixing() {
    let _permission = check_input_monitoring_permission();

    let ptt = PttController::new(false, Some("V".into()));
    assert!(
        ptt.is_transmitting(),
        "open mic transmits when PTT disabled"
    );

    ptt.set_enabled(true);
    assert!(!ptt.is_transmitting(), "PTT closed until activated");

    ptt.set_active(true);
    assert!(ptt.is_transmitting(), "PTT open while held");

    ptt.set_active(false);
    assert!(!ptt.is_transmitting());

    // Soundboard simultaneous local stereo + outbound mono mixing.
    let mut sb = SoundboardTrack::new();
    sb.set_master_volume(1.0);
    let tone = sine_wave(880.0, AUDIO_FRAME_SAMPLES_20MS * 2, 1, 0.5);
    let clip = DecodedSoundboardClip::from_mono_48k("airhorn", &tone, 1.0);
    assert_eq!(clip.duration_ms(), 40);
    sb.trigger(clip);
    assert_eq!(sb.active_count(), 1);

    let mut local_stereo = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];
    let mut outbound_mono = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS];
    assert_eq!(sb.mix_local_stereo(&mut local_stereo), 1);
    assert_eq!(sb.mix_outbound_mono(&mut outbound_mono), 1);
    assert!(compute_rms_db(&local_stereo) > -20.0);
    assert!(compute_rms_db(&outbound_mono) > -20.0);
    assert_eq!(sb.active_count(), 1, "half of 40ms clip remains");

    assert_eq!(sb.mix_local_stereo(&mut local_stereo), 1);
    assert_eq!(sb.mix_outbound_mono(&mut outbound_mono), 1);
    assert_eq!(sb.active_count(), 0, "finished clip pruned automatically");
}

#[test]
fn voice_engine_headless_end_to_end_loop() {
    let config = VoiceConfig {
        bitrate_kbps: 96,
        stereo_music_mode: false,
        noise_suppression: NoiseSuppressionMode::RnNoise,
        echo_cancellation: true,
        duck_screen_share_pct: 40,
        ..VoiceConfig::default()
    };

    let mut sender = VoiceEngine::new(config.clone(), 1001, 1).expect("sender engine");
    let mut receiver = VoiceEngine::new(config, 2002, 1).expect("receiver engine");
    sender.start_headless();
    receiver.start_headless();
    assert_eq!(sender.mode(), VoiceEngineMode::Headless);

    let sender_peer_id = make_peer_id(0xAA);
    receiver
        .add_peer(sender_peer_id.clone(), 1001)
        .expect("add peer");
    receiver.set_peer_volume(&sender_peer_id, 1.4);

    let mic_vec = sine_wave(440.0, AUDIO_FRAME_SAMPLES_20MS, 1, 0.45);
    let mic_frame: [f32; AUDIO_FRAME_SAMPLES_20MS] = mic_vec.try_into().expect("960 samples");
    let mut out_stereo = [0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];

    let mut delivered = 0usize;
    for i in 0..8u64 {
        let maybe_pkt = sender
            .process_capture_frame_20ms(&mic_frame)
            .expect("capture encode");
        assert!(maybe_pkt.is_some());
        let pkt = sender
            .pop_outbound_datagram()
            .expect("outbound ring must contain packet");

        // Verify binary wire format round-trip matches QUIC Priority 0 datagram contract.
        let raw = pkt.encode_datagram();
        let decoded = VoiceDatagramPacket::decode_datagram(&raw).expect("wire decode");
        assert!(receiver.push_inbound_datagram(decoded));
        delivered += receiver.drain_inbound_to_jitter(i * 20);

        receiver
            .render_playback_frame_20ms(&mut out_stereo)
            .expect("render playback");
        assert!(
            out_stereo
                .iter()
                .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
        );
    }

    assert_eq!(delivered, 8);
    let levels = receiver.speaking_levels();
    assert_eq!(levels.len(), 1);
    assert_eq!(levels[0].peer_id, sender_peer_id);

    // Muting stops mic transmission unless soundboard plays.
    sender.set_muted(true);
    assert!(
        sender
            .process_capture_frame_20ms(&mic_frame)
            .expect("muted capture")
            .is_none()
    );

    let sb_tone = sine_wave(660.0, AUDIO_FRAME_SAMPLES_20MS, 1, 0.4);
    sender.play_soundboard_clip(DecodedSoundboardClip::from_mono_48k("ping", &sb_tone, 1.0));
    assert!(
        sender
            .process_capture_frame_20ms(&mic_frame)
            .expect("muted with soundboard")
            .is_some()
    );

    sender.stop();
    receiver.stop();
    assert_eq!(sender.mode(), VoiceEngineMode::Stopped);
}

#[test]
fn non_finite_volumes_gains_and_dsp_inputs_never_inject_nan() {
    let bad_values = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -5.0, 99.0];
    let peer_id = make_peer_id(0x42);

    // 1. MixerControls & PeerMeterHandle sanitize direct setter calls and direct atomic corruption.
    let controls = Arc::new(MixerControls::default());
    let mut mixer = AudioMixer::new(Arc::clone(&controls));
    let (mut peer_prod, peer_cons, meter) = AudioMixer::create_peer_channel(peer_id.clone(), 0);
    mixer.attach_peer_slot(0, peer_cons, Arc::clone(&meter));

    for bad in bad_values {
        controls.set_master_gain(bad);
        assert!(controls.master_gain().is_finite());
        assert!((0.0..=2.0).contains(&controls.master_gain()));

        controls.set_app_audio_volume(bad);
        let app_v = f32::from_bits(
            controls
                .app_audio_volume_bits
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        assert!(app_v.is_finite() && (0.0..=2.0).contains(&app_v));

        controls.set_soundboard_volume(bad);
        let sb_v = f32::from_bits(
            controls
                .soundboard_volume_bits
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        assert!(sb_v.is_finite() && (0.0..=2.0).contains(&sb_v));

        meter.set_volume(bad);
        assert!(meter.volume().is_finite());
        assert!((0.0..=2.0).contains(&meter.volume()));
    }

    // Even if raw NaN bits are written directly into public atomics and PCM contains NaN/Inf,
    // AudioMixer::mix_into must stay strictly finite in [-1.0, 1.0].
    controls
        .master_gain_bits
        .store(f32::NAN.to_bits(), std::sync::atomic::Ordering::Relaxed);
    meter.volume_bits.store(
        f32::INFINITY.to_bits(),
        std::sync::atomic::Ordering::Relaxed,
    );
    for (i, s) in sine_wave(440.0, AUDIO_FRAME_SAMPLES_20MS, 2, 0.5)
        .into_iter()
        .enumerate()
    {
        let sample = match i % 7 {
            0 => f32::NAN,
            1 => f32::INFINITY,
            2 => f32::NEG_INFINITY,
            _ => s,
        };
        let _ = peer_prod.producer.push(sample);
    }
    let mut mixed = vec![0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];
    let _ = mixer.mix_into(&mut mixed);
    assert!(
        mixed
            .iter()
            .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
    );

    // 2. VoiceEngine config & peer volume reject non-finite floats.
    let bad_cfg = VoiceConfig {
        input_gain: f32::NAN,
        output_gain: f32::INFINITY,
        duck_screen_share_pct: 250,
        ..VoiceConfig::default()
    };
    let mut engine = VoiceEngine::new(bad_cfg, 100, 1).expect("init with bad floats");
    for bad in bad_values {
        engine.set_peer_volume(&peer_id, bad);
        let v = engine.peer_volume(&peer_id);
        assert!(v.is_finite() && (0.0..=2.0).contains(&v));
    }

    // 3. CaptureDspPipeline & DriftResampler sanitize non-finite inputs across NS modes.
    for mode in [
        NoiseSuppressionMode::Off,
        NoiseSuppressionMode::RnNoise,
        NoiseSuppressionMode::Studio,
    ] {
        let mut dsp = CaptureDspPipeline::new(AUDIO_SAMPLE_RATE_HZ, mode, true, f32::NAN)
            .expect("dsp init with NaN gain");
        dsp.set_input_gain(f32::NEG_INFINITY);
        let mut frame = [0.2f32; AUDIO_DSP_FRAME_SAMPLES_10MS];
        frame[0] = f32::NAN;
        frame[1] = f32::INFINITY;
        frame[2] = f32::NEG_INFINITY;
        let stats = dsp.process_10ms(&mut frame);
        assert!(stats.rms_db.is_finite());
        assert!(stats.vad_probability.is_finite());
        assert!(
            frame
                .iter()
                .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
        );
    }

    let mut resampler = DriftResampler::new(44_100, 48_000, 1, 441).expect("resampler init");
    resampler
        .set_drift_ratio_relative(f64::NAN)
        .expect("NaN drift ratio sanitized");

    // 4. Soundboard clips sanitize non-finite volume and samples.
    let mut sb = SoundboardTrack::new();
    sb.set_master_volume(f32::NAN);
    assert!(sb.master_volume().is_finite());
    let clip =
        DecodedSoundboardClip::from_mono_48k("bad", &[0.3, f32::NAN, f32::INFINITY], f32::NAN);
    assert!(clip.volume.is_finite() && (0.0..=2.0).contains(&clip.volume));
    sb.trigger(clip);
    let mut sb_out = [0.0f32; 6];
    let _ = sb.mix_local_stereo(&mut sb_out);
    assert!(
        sb_out
            .iter()
            .all(|s| s.is_finite() && (-1.0..=1.0).contains(s))
    );
}

#[test]
fn jitter_buffer_handles_extreme_sequence_jumps_and_100pct_loss_burst() {
    let mut jb = AdaptiveJitterBuffer::new(40);

    // Seed near u16::MAX wrap boundary, then jump +32767 and -32768 (extreme sequence jumps).
    assert!(jb.push(make_packet(65_530, 1, vec![1]), 0));
    assert!(jb.push(make_packet(65_531, 1, vec![2]), 20));
    assert!(jb.push(make_packet(65_532, 1, vec![3]), 40));
    assert!(matches!(jb.pop(), JitterOutput::Packet(p) if p.sequence == 65_530));

    // Extreme forward jump (>1024) triggers clean rebase instead of panicking or stalling.
    assert!(jb.push(make_packet(32_000, 1, vec![4]), 100));
    assert!(jb.push(make_packet(32_001, 1, vec![5]), 120));
    assert!(matches!(jb.pop(), JitterOutput::Packet(p) if p.sequence == 32_000));
    assert!(matches!(jb.pop(), JitterOutput::Packet(p) if p.sequence == 32_001));

    // 100% loss burst for 250 consecutive frames (5 seconds): PLC only, latency capped at max.
    for _ in 0..250 {
        assert!(matches!(jb.pop(), JitterOutput::Plc { .. }));
    }
    let stats = jb.stats();
    assert!(stats.target_latency_ms <= MAX_JITTER_TARGET_MS);
    assert!(stats.target_latency_ms >= MIN_JITTER_TARGET_MS);
    assert!(stats.jitter_estimate_ms.is_finite());
    assert_eq!(stats.plc_frames, 250);
    assert_eq!(stats.packets_lost, 250);

    // Backward arrival timestamp jump (clock skew) must never underflow or corrupt jitter estimate.
    // After rebasing with target_latency_ms grown to 120 ms (6 frames), preroll waits until filled.
    let needed = jb.target_frames();
    for i in 0..needed {
        let arrival = if i % 2 == 0 { 50 } else { 0 };
        assert!(jb.push(make_packet(10 + i as u16, 1, vec![6 + i as u8]), arrival));
    }
    assert!(jb.stats().jitter_estimate_ms.is_finite());
    assert!(matches!(jb.pop(), JitterOutput::Packet(p) if p.sequence == 10));
}
