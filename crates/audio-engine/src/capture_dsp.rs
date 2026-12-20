//! Real-time capture DSP pipeline:
//! 1. `rubato 5.1.1` hardware clock-drift & sample-rate resampler (e.g. 44.1 kHz -> 48 kHz)
//! 2. `sonora-aec3 0.3.0` acoustic echo cancellation (fed with final post-mix render reference)
//! 3. Selectable noise suppression: `nnnoiseless 0.5.2` (`RnNoise`), `sonora-ns 0.3.0` (`Studio`), or `Off`
//! 4. Hybrid energy/spectral VAD + Opus DTX gate
//!
//! All scratch buffers are pre-allocated at construction so steady-state frame processing
//! performs zero heap allocations.

use nnnoiseless::DenoiseState;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable, Async, FixedAsync, PolynomialDegree, Resampler};
use sonora_aec3::block::Block;
use sonora_aec3::block_framer::BlockFramer;
use sonora_aec3::block_processor::{BlockProcessor, BlockProcessorMetricsOutput};
use sonora_aec3::common::SUB_FRAME_LENGTH;
use sonora_aec3::config::EchoCanceller3Config;
use sonora_aec3::frame_blocker::FrameBlocker;
use sonora_ns::config::{NS_FRAME_SIZE, NsConfig, SuppressionLevel};
use sonora_ns::noise_suppressor::NoiseSuppressor;
use truongchat_protocol::NoiseSuppressionMode;

use crate::graph::{SPEAKING_THRESHOLD_DB, compute_rms_db};
use crate::{AUDIO_DSP_FRAME_SAMPLES_10MS, AUDIO_SAMPLE_RATE_HZ, AudioEngineError};

/// Scale factor converting normalized float PCM (`[-1.0, 1.0]`) to WebRTC/RNNoise `i16` range.
const FLOAT_TO_S16: f32 = 32_767.0;
const S16_TO_FLOAT: f32 = 1.0 / 32_767.0;

/// Internal 16 kHz processing rate for `sonora-aec3` / `sonora-ns` speech band (0–8 kHz).
const SPEECH_BAND_RATE_HZ: usize = 16_000;

/// Pre-allocated hardware clock-drift and sample-rate converter wrapping `rubato 5.1.1`.
pub struct DriftResampler {
    inner: Async<f32>,
    input_rate_hz: u32,
    output_rate_hz: u32,
    channels: usize,
    input_scratch: Vec<f32>,
    output_scratch: Vec<f32>,
    pending_in: Vec<f32>,
    pending_out: Vec<f32>,
    pending_out_read: usize,
}

impl DriftResampler {
    /// Creates a new asynchronous polynomial resampler converting `input_rate_hz` ->
    /// `output_rate_hz` with ±5% continuous clock-drift trim headroom.
    pub fn new(
        input_rate_hz: u32,
        output_rate_hz: u32,
        channels: usize,
        chunk_frames: usize,
    ) -> Result<Self, AudioEngineError> {
        let ch = channels.max(1);
        let in_rate = input_rate_hz.max(8_000);
        let out_rate = output_rate_hz.max(8_000);
        let ratio = f64::from(out_rate) / f64::from(in_rate);

        let inner = Async::<f32>::new_poly(
            ratio,
            1.05, // ±5% relative drift compensation headroom
            PolynomialDegree::Cubic,
            chunk_frames.max(64),
            ch,
            FixedAsync::Input,
        )
        .map_err(|e| AudioEngineError::Dsp(format!("failed to create rubato resampler: {e}")))?;

        let in_frames = inner.input_frames_max();
        let out_frames = inner.output_frames_max();

        Ok(Self {
            inner,
            input_rate_hz: in_rate,
            output_rate_hz: out_rate,
            channels: ch,
            input_scratch: vec![0.0; in_frames * ch],
            output_scratch: vec![0.0; out_frames * ch],
            pending_in: Vec::with_capacity(in_frames * ch * 4),
            pending_out: Vec::with_capacity(out_frames * ch * 4),
            pending_out_read: 0,
        })
    }

    /// Returns the configured input sample rate in Hz.
    #[must_use]
    pub fn input_rate_hz(&self) -> u32 {
        self.input_rate_hz
    }

    /// Returns the configured output sample rate in Hz.
    #[must_use]
    pub fn output_rate_hz(&self) -> u32 {
        self.output_rate_hz
    }

    /// Applies a small relative clock-drift ratio adjustment (e.g. `1.0002` or `0.9998`).
    pub fn set_drift_ratio_relative(&mut self, factor: f64) -> Result<(), AudioEngineError> {
        let clamped = if factor.is_finite() {
            factor.clamp(0.95, 1.05)
        } else {
            1.0
        };
        self.inner
            .set_resample_ratio_relative(clamped, true)
            .map_err(|e| AudioEngineError::Dsp(format!("failed to adjust drift ratio: {e}")))
    }

    /// Pushes interleaved input samples at `input_rate_hz` and appends resampled output at
    /// `output_rate_hz` into `out`.
    pub fn process_chunk(
        &mut self,
        interleaved_in: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<usize, AudioEngineError> {
        self.pending_in.extend_from_slice(interleaved_in);
        let ch = self.channels;
        let mut produced_samples = 0;

        loop {
            let needed_frames = self.inner.input_frames_next();
            let needed_samples = needed_frames * ch;
            if self.pending_in.len() < needed_samples {
                break;
            }
            self.input_scratch[..needed_samples]
                .copy_from_slice(&self.pending_in[..needed_samples]);
            self.pending_in.drain(..needed_samples);

            let out_frames_cap = self.inner.output_frames_next();
            let out_samples_cap = out_frames_cap * ch;
            if self.output_scratch.len() < out_samples_cap {
                self.output_scratch.resize(out_samples_cap, 0.0);
            }

            let in_adapter =
                InterleavedSlice::new(&self.input_scratch[..needed_samples], ch, needed_frames)
                    .map_err(|e| {
                        AudioEngineError::Dsp(format!("resampler input adapter error: {e}"))
                    })?;
            let mut out_adapter = InterleavedSlice::new_mut(
                &mut self.output_scratch[..out_samples_cap],
                ch,
                out_frames_cap,
            )
            .map_err(|e| AudioEngineError::Dsp(format!("resampler output adapter error: {e}")))?;

            let (_, frames_out) = self
                .inner
                .process_into_buffer(&in_adapter, &mut out_adapter, None)
                .map_err(|e| AudioEngineError::Dsp(format!("resampler process error: {e}")))?;

            let samples_out = frames_out * ch;
            out.extend_from_slice(&self.output_scratch[..samples_out]);
            produced_samples += samples_out;
        }

        Ok(produced_samples)
    }

    /// Reads exactly `dst.len()` queued resampled samples if available.
    pub fn drain_exact(&mut self, dst: &mut [f32]) -> bool {
        let avail = self.pending_out.len().saturating_sub(self.pending_out_read);
        if avail < dst.len() {
            return false;
        }
        let end = self.pending_out_read + dst.len();
        dst.copy_from_slice(&self.pending_out[self.pending_out_read..end]);
        self.pending_out_read = end;
        if self.pending_out_read == self.pending_out.len() {
            self.pending_out.clear();
            self.pending_out_read = 0;
        }
        true
    }
}

/// Simple zero-alloc 3:1 anti-aliased decimation (48 kHz -> 16 kHz) and delta interpolation
/// (16 kHz -> 48 kHz) used so `sonora-aec3` and `sonora-ns` operate on the 0–8 kHz speech band
/// with transparent pass-through when idle.
struct SpeechBandConverter {
    lp_history: [f32; 4],
    prev_delta: f32,
}

impl Default for SpeechBandConverter {
    fn default() -> Self {
        Self {
            lp_history: [0.0; 4],
            prev_delta: 0.0,
        }
    }
}

impl SpeechBandConverter {
    /// Decimates 480 mono samples (48 kHz) to 160 mono samples (16 kHz) with a 5-tap FIR low-pass
    /// filter (`[0.1, 0.2, 0.4, 0.2, 0.1]`), writing `i16`-scaled samples into `out_16k`.
    fn downsample_48_to_16(
        &mut self,
        in_48k: &[f32; AUDIO_DSP_FRAME_SAMPLES_10MS],
        out_16k: &mut [f32; NS_FRAME_SIZE],
    ) {
        const W: [f32; 5] = [0.1, 0.2, 0.4, 0.2, 0.1];
        for (i, dst) in out_16k.iter_mut().enumerate() {
            let base = i * 3;
            let sample_at = |offset: isize| -> f32 {
                let idx = base as isize + offset;
                if idx < 0 {
                    self.lp_history[(4 + idx) as usize]
                } else {
                    in_48k[idx as usize]
                }
            };
            let filtered = W[0] * sample_at(-2)
                + W[1] * sample_at(-1)
                + W[2] * sample_at(0)
                + W[3] * sample_at(1)
                + W[4] * sample_at(2);
            let scaled = filtered * FLOAT_TO_S16;
            *dst = if scaled.is_finite() {
                scaled.clamp(-32_768.0, 32_767.0)
            } else {
                0.0
            };
        }
        self.lp_history
            .copy_from_slice(&in_48k[AUDIO_DSP_FRAME_SAMPLES_10MS - 4..]);
    }

    /// Reconstructs 480 mono samples by linearly interpolating the 16 kHz modification delta
    /// (`processed_16k - orig_16k`) onto `in_48k`, optionally scaling the high-frequency residual
    /// by `hf_gain` (`0.0..=1.0`).
    fn apply_delta_16_to_48(
        &mut self,
        in_48k: &[f32; AUDIO_DSP_FRAME_SAMPLES_10MS],
        orig_16k: &[f32; NS_FRAME_SIZE],
        processed_16k: &[f32; NS_FRAME_SIZE],
        hf_gain: f32,
        out_48k: &mut [f32; AUDIO_DSP_FRAME_SAMPLES_10MS],
    ) {
        let mut prev = self.prev_delta;
        let clamped_hf = if hf_gain.is_finite() {
            hf_gain.clamp(0.0, 1.0)
        } else {
            1.0
        };
        for i in 0..NS_FRAME_SIZE {
            let curr = (processed_16k[i] - orig_16k[i]) * S16_TO_FLOAT;
            let base = i * 3;
            let d0 = prev + (curr - prev) * (1.0 / 3.0);
            let d1 = prev + (curr - prev) * (2.0 / 3.0);
            let d2 = curr;

            // Band-0 estimate interpolated back to 48 kHz for optional upper-band gain scaling.
            let orig_val = orig_16k[i] * S16_TO_FLOAT;
            let hf0 = in_48k[base] - orig_val;
            let hf1 = in_48k[base + 1] - orig_val;
            let hf2 = in_48k[base + 2] - orig_val;

            let s0 = orig_val + hf0 * clamped_hf + d0;
            let s1 = orig_val + hf1 * clamped_hf + d1;
            let s2 = orig_val + hf2 * clamped_hf + d2;
            out_48k[base] = if s0.is_finite() {
                s0.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            out_48k[base + 1] = if s1.is_finite() {
                s1.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            out_48k[base + 2] = if s2.is_finite() {
                s2.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            prev = if curr.is_finite() { curr } else { 0.0 };
        }
        self.prev_delta = prev;
    }
}

/// Echo canceller wrapper around `sonora-aec3 0.3.0` (16 kHz speech band, zero-alloc per frame).
pub struct EchoCanceller {
    processor: BlockProcessor,
    render_blocker: FrameBlocker,
    capture_blocker: FrameBlocker,
    capture_framer: BlockFramer,
    render_conv: SpeechBandConverter,
    capture_conv: SpeechBandConverter,
    render_16k: [f32; NS_FRAME_SIZE],
    capture_16k_orig: [f32; NS_FRAME_SIZE],
    capture_16k_out: [f32; NS_FRAME_SIZE],
    render_block: Block,
    capture_block: Block,
    sub_frame_buf: Vec<Vec<Vec<f32>>>,
    sub_frame_out: Vec<Vec<Vec<f32>>>,
    render_has_signal: bool,
}

impl Default for EchoCanceller {
    fn default() -> Self {
        Self::new()
    }
}

impl EchoCanceller {
    /// Creates a new `sonora-aec3` echo canceller configured for mono 48 kHz voice IO.
    #[must_use]
    pub fn new() -> Self {
        let config = EchoCanceller3Config::default();
        let processor = BlockProcessor::new(&config, SPEECH_BAND_RATE_HZ, 1, 1);
        let render_blocker = FrameBlocker::new(1, 1);
        let capture_blocker = FrameBlocker::new(1, 1);
        let capture_framer = BlockFramer::new(1, 1);
        Self {
            processor,
            render_blocker,
            capture_blocker,
            capture_framer,
            render_conv: SpeechBandConverter::default(),
            capture_conv: SpeechBandConverter::default(),
            render_16k: [0.0; NS_FRAME_SIZE],
            capture_16k_orig: [0.0; NS_FRAME_SIZE],
            capture_16k_out: [0.0; NS_FRAME_SIZE],
            render_block: Block::new(1, 1),
            capture_block: Block::new(1, 1),
            sub_frame_buf: vec![vec![vec![0.0; SUB_FRAME_LENGTH]]],
            sub_frame_out: vec![vec![vec![0.0; SUB_FRAME_LENGTH]]],
            render_has_signal: false,
        }
    }

    /// Feeds one 10 ms (480-sample) mono 48 kHz post-mix speaker render reference frame into AEC3.
    /// MUST be called before [`Self::process_capture_10ms`] for the corresponding capture interval.
    pub fn feed_render_10ms(&mut self, render_48k: &[f32; AUDIO_DSP_FRAME_SAMPLES_10MS]) {
        self.render_conv
            .downsample_48_to_16(render_48k, &mut self.render_16k);
        self.render_has_signal = self.render_16k.iter().any(|&v| v.abs() > 1.0);

        for sf in 0..2 {
            let src = &self.render_16k[sf * SUB_FRAME_LENGTH..(sf + 1) * SUB_FRAME_LENGTH];
            self.sub_frame_buf[0][0].copy_from_slice(src);
            self.render_blocker
                .insert_owned_sub_frame_and_extract_block(
                    &self.sub_frame_buf,
                    &mut self.render_block,
                );
            self.processor.buffer_render(&self.render_block);
            if self.render_blocker.is_block_available() {
                self.render_blocker.extract_block(&mut self.render_block);
                self.processor.buffer_render(&self.render_block);
            }
        }
    }

    /// Cancels acoustic echo from one 10 ms (480-sample) mono 48 kHz microphone frame in place.
    pub fn process_capture_10ms(&mut self, capture_48k: &mut [f32; AUDIO_DSP_FRAME_SAMPLES_10MS]) {
        self.capture_conv
            .downsample_48_to_16(capture_48k, &mut self.capture_16k_orig);
        let mut saturated = false;
        for &s in capture_48k.iter() {
            if s.abs() >= 0.999 {
                saturated = true;
                break;
            }
        }

        for sf in 0..2 {
            let range = sf * SUB_FRAME_LENGTH..(sf + 1) * SUB_FRAME_LENGTH;
            self.sub_frame_buf[0][0].copy_from_slice(&self.capture_16k_orig[range.clone()]);
            self.capture_blocker
                .insert_owned_sub_frame_and_extract_block(
                    &self.sub_frame_buf,
                    &mut self.capture_block,
                );
            self.processor
                .process_capture(false, saturated, None, &mut self.capture_block);
            self.capture_framer
                .insert_block_and_extract_sub_frame(&self.capture_block, &mut self.sub_frame_out);
            self.capture_16k_out[range].copy_from_slice(&self.sub_frame_out[0][0]);

            if self.capture_blocker.is_block_available() {
                self.capture_blocker.extract_block(&mut self.capture_block);
                self.processor
                    .process_capture(false, saturated, None, &mut self.capture_block);
                self.capture_framer.insert_block(&self.capture_block);
            }
        }

        // Apply delta back to full 48 kHz while preserving clean HF content.
        let orig_48k = *capture_48k;
        self.capture_conv.apply_delta_16_to_48(
            &orig_48k,
            &self.capture_16k_orig,
            &self.capture_16k_out,
            1.0,
            capture_48k,
        );
    }

    /// Returns the current AEC3 metrics snapshot (ERL, ERLE, delay).
    #[must_use]
    pub fn metrics(&self) -> BlockProcessorMetricsOutput {
        self.processor.get_metrics()
    }
}

/// Output metadata emitted by [`CaptureDspPipeline::process_10ms`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CaptureFrameStats {
    /// Post-DSP frame loudness in dBFS.
    pub rms_db: f32,
    /// Speech probability in `0.0..=1.0` (from RNNoise when enabled, or energy VAD).
    pub vad_probability: f32,
    /// `true` when the VAD gate considers this frame active speech.
    pub is_speech: bool,
}

/// Complete mono 48 kHz capture DSP chain (`rubato` -> `sonora-aec3` -> RNNoise / Sonora NS / Off -> VAD).
pub struct CaptureDspPipeline {
    noise_mode: NoiseSuppressionMode,
    echo_cancellation: bool,
    input_gain: f32,
    resampler: Option<DriftResampler>,
    aec: EchoCanceller,
    rnnoise: Box<DenoiseState<'static>>,
    sonora_ns: NoiseSuppressor,
    ns_conv: SpeechBandConverter,
    rnnoise_in: [f32; AUDIO_DSP_FRAME_SAMPLES_10MS],
    rnnoise_out: [f32; AUDIO_DSP_FRAME_SAMPLES_10MS],
    ns_16k_orig: [f32; NS_FRAME_SIZE],
    ns_16k_proc: [f32; NS_FRAME_SIZE],
    vad_hangover_frames: u32,
}

impl CaptureDspPipeline {
    /// Creates a new capture DSP pipeline. If `input_rate_hz != 48_000`, instantiates a
    /// `rubato 5.1.1` clock-drift resampler automatically.
    pub fn new(
        input_rate_hz: u32,
        noise_mode: NoiseSuppressionMode,
        echo_cancellation: bool,
        input_gain: f32,
    ) -> Result<Self, AudioEngineError> {
        let resampler = if input_rate_hz != AUDIO_SAMPLE_RATE_HZ {
            Some(DriftResampler::new(
                input_rate_hz,
                AUDIO_SAMPLE_RATE_HZ,
                1,
                (input_rate_hz as usize / 100).max(64),
            )?)
        } else {
            None
        };

        let ns_config = NsConfig {
            target_level: SuppressionLevel::K12dB,
        };

        Ok(Self {
            noise_mode,
            echo_cancellation,
            input_gain: if input_gain.is_finite() {
                input_gain.clamp(0.0, 2.0)
            } else {
                1.0
            },
            resampler,
            aec: EchoCanceller::new(),
            rnnoise: DenoiseState::new(),
            sonora_ns: NoiseSuppressor::new_with_bands(ns_config, 3),
            ns_conv: SpeechBandConverter::default(),
            rnnoise_in: [0.0; AUDIO_DSP_FRAME_SAMPLES_10MS],
            rnnoise_out: [0.0; AUDIO_DSP_FRAME_SAMPLES_10MS],
            ns_16k_orig: [0.0; NS_FRAME_SIZE],
            ns_16k_proc: [0.0; NS_FRAME_SIZE],
            vad_hangover_frames: 0,
        })
    }

    /// Updates noise suppression mode dynamically without tearing down the stream.
    pub fn set_noise_suppression(&mut self, mode: NoiseSuppressionMode) {
        self.noise_mode = mode;
    }

    /// Enables or disables `sonora-aec3` echo cancellation.
    pub fn set_echo_cancellation(&mut self, enabled: bool) {
        self.echo_cancellation = enabled;
    }

    /// Sets linear microphone input gain (`0.0..=2.0`).
    pub fn set_input_gain(&mut self, gain: f32) {
        self.input_gain = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
    }

    /// Feeds one 10 ms mono 48 kHz speaker render reference frame into AEC3.
    pub fn feed_render_reference_10ms(&mut self, render_48k: &[f32; AUDIO_DSP_FRAME_SAMPLES_10MS]) {
        if self.echo_cancellation {
            self.aec.feed_render_10ms(render_48k);
        }
    }

    /// Resamples raw mono input samples from the device sample rate to 48 kHz (pass-through when
    /// already 48 kHz).
    pub fn resample_to_48k(
        &mut self,
        raw_mono: &[f32],
        out: &mut Vec<f32>,
    ) -> Result<usize, AudioEngineError> {
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.process_chunk(raw_mono, out)
        } else {
            out.extend_from_slice(raw_mono);
            Ok(raw_mono.len())
        }
    }

    /// Processes a single 10 ms (480-sample) mono 48 kHz capture frame in place.
    ///
    /// Returns loudness and VAD/DTX activity metadata for the encoder.
    pub fn process_10ms(
        &mut self,
        frame: &mut [f32; AUDIO_DSP_FRAME_SAMPLES_10MS],
    ) -> CaptureFrameStats {
        // 1. Apply input gain & sanitize non-finite samples.
        for s in frame.iter_mut() {
            *s = if s.is_finite() {
                (*s * self.input_gain).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }

        // 2. Acoustic Echo Cancellation (sonora-aec3).
        if self.echo_cancellation {
            self.aec.process_capture_10ms(frame);
        }

        // 3. Selectable noise suppression (RNNoise / Sonora NS Studio / Off).
        let mut vad_probability = 0.0f32;
        match self.noise_mode {
            NoiseSuppressionMode::Off => {}
            NoiseSuppressionMode::RnNoise => {
                for (dst, &src) in self.rnnoise_in.iter_mut().zip(frame.iter()) {
                    *dst = if src.is_finite() {
                        (src * FLOAT_TO_S16).clamp(-32_768.0, 32_767.0)
                    } else {
                        0.0
                    };
                }
                vad_probability = self
                    .rnnoise
                    .process_frame(&mut self.rnnoise_out, &self.rnnoise_in);
                for (dst, &src) in frame.iter_mut().zip(self.rnnoise_out.iter()) {
                    *dst = if src.is_finite() {
                        (src * S16_TO_FLOAT).clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
            }
            NoiseSuppressionMode::Studio => {
                let raw_48k = *frame;
                self.ns_conv
                    .downsample_48_to_16(&raw_48k, &mut self.ns_16k_orig);
                self.ns_16k_proc = self.ns_16k_orig;
                self.sonora_ns.analyze(&self.ns_16k_orig);
                self.sonora_ns.process(&mut self.ns_16k_proc);
                let upper_gain = self.sonora_ns.upper_band_gain();
                self.ns_conv.apply_delta_16_to_48(
                    &raw_48k,
                    &self.ns_16k_orig,
                    &self.ns_16k_proc,
                    upper_gain,
                    frame,
                );
            }
        }

        // 4. Hybrid energy + RNNoise VAD with 150 ms (15-frame) hangover so word tails aren't clipped.
        let rms_db = compute_rms_db(frame);
        let energy_speech = rms_db > SPEAKING_THRESHOLD_DB;
        if self.noise_mode != NoiseSuppressionMode::RnNoise {
            vad_probability = if energy_speech {
                ((rms_db - SPEAKING_THRESHOLD_DB) / 36.0).clamp(0.35, 1.0)
            } else {
                0.0
            };
        }

        let triggered = energy_speech
            || (self.noise_mode == NoiseSuppressionMode::RnNoise && vad_probability > 0.65);
        if triggered {
            self.vad_hangover_frames = 15;
        } else {
            self.vad_hangover_frames = self.vad_hangover_frames.saturating_sub(1);
        }

        CaptureFrameStats {
            rms_db,
            vad_probability,
            is_speech: triggered || self.vad_hangover_frames > 0,
        }
    }

    /// Returns current echo canceller metrics.
    #[must_use]
    pub fn aec_metrics(&self) -> BlockProcessorMetricsOutput {
        self.aec.metrics()
    }
}
