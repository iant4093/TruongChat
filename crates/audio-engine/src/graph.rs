//! Real-time DSP utilities, `opus-pure` codec wrapper, and lock-free `rtrb` graph wiring.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use opus_pure::{Application, MAX_PACKET_BYTES, OpusDecoder, OpusEncoder, RateControl};
use rtrb::{Consumer, Producer, RingBuffer};
use truongchat_protocol::{
    VOICE_DATAGRAM_VERSION, VOICE_FLAG_APP_AUDIO, VOICE_FLAG_DTX, VOICE_FLAG_STEREO,
    VoiceDatagramPacket,
};

use crate::{
    AUDIO_DSP_FRAME_SAMPLES_10MS, AUDIO_FRAME_SAMPLES_20MS, AUDIO_SAMPLE_RATE_HZ, AudioEngineError,
};

/// Maximum number of simultaneous voice peers mixed in a single TruongChat room.
pub const MAX_VOICE_PEERS: usize = 10;

/// Maximum Opus bitrate allowed in stereo music mode (512 kbps).
pub const MAX_OPUS_BITRATE_KBPS: u32 = 512;

/// Minimum Opus bitrate allowed for voice mode (6 kbps).
pub const MIN_OPUS_BITRATE_KBPS: u32 = 6;

/// Default RMS dBFS threshold above which a peer is reported as actively speaking.
pub const SPEAKING_THRESHOLD_DB: f32 = -48.0;

/// Silence floor in dBFS returned when signal energy is zero or non-finite.
pub const SILENCE_FLOOR_DB: f32 = -96.0;

/// Pre-allocated fixed-size packet buffer carried over `rtrb` if zero-alloc framing is desired.
#[derive(Clone, Debug)]
pub struct EncodedOpusFrame {
    pub flags: u8,
    pub sequence: u16,
    pub timestamp_samples: u32,
    pub epoch_id: u32,
    pub sender_ssrc: u32,
    pub len: usize,
    pub payload: [u8; MAX_PACKET_BYTES],
}

impl EncodedOpusFrame {
    /// Converts this frame into a protocol [`VoiceDatagramPacket`].
    #[must_use]
    pub fn to_packet(&self) -> VoiceDatagramPacket {
        VoiceDatagramPacket {
            version: VOICE_DATAGRAM_VERSION,
            flags: self.flags,
            sequence: self.sequence,
            timestamp_samples: self.timestamp_samples,
            epoch_id: self.epoch_id,
            sender_ssrc: self.sender_ssrc,
            opus_payload: self.payload[..self.len].to_vec(),
        }
    }
}

/// Applies a smooth `tanh` soft-clipper / brickwall limiter, strictly clamping every output
/// sample to `[-1.0, 1.0]` and sanitizing `NaN`/`Inf` values to `0.0`.
#[inline]
#[must_use]
pub fn soft_clip_tanh(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    // Preserve linear response for typical listening levels, then smoothly saturate past ~0.8.
    let limited = sample.tanh();
    limited.clamp(-1.0, 1.0)
}

/// Computes RMS loudness in dBFS for an interleaved PCM buffer.
/// Returns [`SILENCE_FLOOR_DB`] for empty or silent buffers.
#[inline]
#[must_use]
pub fn compute_rms_db(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return SILENCE_FLOOR_DB;
    }
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for &s in samples {
        if s.is_finite() {
            let v = f64::from(s);
            sum_sq += v * v;
            count += 1;
        }
    }
    if count == 0 {
        return SILENCE_FLOOR_DB;
    }
    let rms = (sum_sq / count as f64).sqrt();
    if rms <= 1e-5 {
        return SILENCE_FLOOR_DB;
    }
    let db = 20.0 * rms.log10();
    (db as f32).clamp(SILENCE_FLOOR_DB, 0.0)
}

/// Downmixes interleaved stereo PCM (`[L0, R0, L1, R1, ...]`) to mono in `out`.
/// Processes `min(stereo.len() / 2, out.len())` frames without allocating.
#[inline]
pub fn stereo_to_mono_into(stereo: &[f32], out: &mut [f32]) -> usize {
    let frames = (stereo.len() / 2).min(out.len());
    for (i, dst) in out.iter_mut().take(frames).enumerate() {
        *dst = 0.5 * (stereo[i * 2] + stereo[i * 2 + 1]);
    }
    frames
}

/// Upmixes mono PCM to interleaved stereo (`[M, M, ...]`) in `out`.
/// Processes `min(mono.len(), out.len() / 2)` frames without allocating.
#[inline]
pub fn mono_to_stereo_into(mono: &[f32], out: &mut [f32]) -> usize {
    let frames = mono.len().min(out.len() / 2);
    for (i, &m) in mono.iter().take(frames).enumerate() {
        out[i * 2] = m;
        out[i * 2 + 1] = m;
    }
    frames
}

/// Header metadata stamped onto an encoded [`VoiceDatagramPacket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoicePacketMeta {
    pub sequence: u16,
    pub timestamp_samples: u32,
    pub epoch_id: u32,
    pub sender_ssrc: u32,
    pub is_dtx: bool,
    pub is_app_audio: bool,
}

/// Pure-Rust Opus 48 kHz encoder wrapper supporting both VoIP speech and uncapped stereo music
/// (up to 512 kbps), in-band FEC, and DTX.
pub struct VoiceEncoder {
    inner: OpusEncoder,
    channels: usize,
    stereo_music_mode: bool,
    bitrate_kbps: u32,
    packet_buf: [u8; MAX_PACKET_BYTES],
}

impl VoiceEncoder {
    /// Creates a new 48 kHz [`VoiceEncoder`].
    pub fn new(stereo_music_mode: bool, bitrate_kbps: u32) -> Result<Self, AudioEngineError> {
        let channels = if stereo_music_mode { 2 } else { 1 };
        let app = if stereo_music_mode {
            Application::Audio
        } else {
            Application::Voip
        };
        let clamped_kbps = bitrate_kbps.clamp(MIN_OPUS_BITRATE_KBPS, MAX_OPUS_BITRATE_KBPS);

        let mut inner = OpusEncoder::new(AUDIO_SAMPLE_RATE_HZ as i32, channels, app)
            .map_err(|e| AudioEngineError::Codec(format!("failed to create Opus encoder: {e}")))?;

        inner.bitrate_bps = (clamped_kbps * 1000) as i32;
        inner.complexity = if stereo_music_mode { 9 } else { 7 };
        inner.rate_control = RateControl::ConstrainedVbr;
        inner.use_inband_fec = !stereo_music_mode;
        inner.use_dtx = !stereo_music_mode;
        inner.packet_loss_perc = if stereo_music_mode { 0 } else { 10 };

        Ok(Self {
            inner,
            channels,
            stereo_music_mode,
            bitrate_kbps: clamped_kbps,
            packet_buf: [0u8; MAX_PACKET_BYTES],
        })
    }

    /// Returns the number of channels expected by the encoder (`1` or `2`).
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Returns whether the encoder is configured for stereo music mode.
    #[must_use]
    pub fn is_stereo_music_mode(&self) -> bool {
        self.stereo_music_mode
    }

    /// Updates target bitrate in kbps (`6..=512`).
    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) {
        let clamped = bitrate_kbps.clamp(MIN_OPUS_BITRATE_KBPS, MAX_OPUS_BITRATE_KBPS);
        self.bitrate_kbps = clamped;
        self.inner.bitrate_bps = (clamped * 1000) as i32;
    }

    /// Updates expected packet loss percentage (`0..=100`) to tune in-band FEC aggressiveness.
    pub fn set_expected_packet_loss_pct(&mut self, loss_pct: i32) {
        self.inner.packet_loss_perc = loss_pct.clamp(0, 100);
    }

    /// Encodes a single 48 kHz frame (typically 960 samples/ch = 20 ms) and returns the encoded
    /// Opus bytes as a `Vec<u8>`.
    pub fn encode_frame(
        &mut self,
        pcm: &[f32],
        frame_samples_per_ch: usize,
    ) -> Result<Vec<u8>, AudioEngineError> {
        let expected = frame_samples_per_ch * self.channels;
        if pcm.len() < expected {
            return Err(AudioEngineError::Codec(format!(
                "PCM frame too short: got {}, expected {expected}",
                pcm.len()
            )));
        }
        let n = self
            .inner
            .encode(&pcm[..expected], frame_samples_per_ch, &mut self.packet_buf)
            .map_err(|e| AudioEngineError::Codec(format!("Opus encode failed: {e}")))?;
        Ok(self.packet_buf[..n].to_vec())
    }

    /// Encodes a single 48 kHz frame directly into a caller-provided buffer (zero allocations).
    pub fn encode_into(
        &mut self,
        pcm: &[f32],
        frame_samples_per_ch: usize,
        out: &mut [u8],
    ) -> Result<usize, AudioEngineError> {
        let expected = frame_samples_per_ch * self.channels;
        if pcm.len() < expected {
            return Err(AudioEngineError::Codec(format!(
                "PCM frame too short: got {}, expected {expected}",
                pcm.len()
            )));
        }
        self.inner
            .encode(&pcm[..expected], frame_samples_per_ch, out)
            .map_err(|e| AudioEngineError::Codec(format!("Opus encode failed: {e}")))
    }

    /// Encodes a frame directly into a [`VoiceDatagramPacket`].
    pub fn encode_datagram(
        &mut self,
        pcm: &[f32],
        frame_samples_per_ch: usize,
        meta: VoicePacketMeta,
    ) -> Result<VoiceDatagramPacket, AudioEngineError> {
        let expected = frame_samples_per_ch * self.channels;
        if pcm.len() < expected {
            return Err(AudioEngineError::Codec(format!(
                "PCM frame too short: got {}, expected {expected}",
                pcm.len()
            )));
        }
        let n = self
            .inner
            .encode(&pcm[..expected], frame_samples_per_ch, &mut self.packet_buf)
            .map_err(|e| AudioEngineError::Codec(format!("Opus encode failed: {e}")))?;
        let mut flags = 0u8;
        if self.channels == 2 {
            flags |= VOICE_FLAG_STEREO;
        }
        if meta.is_dtx || n <= 2 {
            flags |= VOICE_FLAG_DTX;
        }
        if meta.is_app_audio {
            flags |= VOICE_FLAG_APP_AUDIO;
        }
        Ok(VoiceDatagramPacket {
            version: VOICE_DATAGRAM_VERSION,
            flags,
            sequence: meta.sequence,
            timestamp_samples: meta.timestamp_samples,
            epoch_id: meta.epoch_id,
            sender_ssrc: meta.sender_ssrc,
            opus_payload: self.packet_buf[..n].to_vec(),
        })
    }

    /// Resets encoder coding state.
    pub fn reset(&mut self) -> Result<(), AudioEngineError> {
        self.inner
            .reset_state()
            .map_err(|e| AudioEngineError::Codec(format!("Opus encoder reset failed: {e}")))
    }
}

/// Pure-Rust Opus 48 kHz decoder wrapper supporting normal decode, PLC, and in-band FEC recovery.
pub struct VoiceDecoder {
    inner: OpusDecoder,
    channels: usize,
}

impl VoiceDecoder {
    /// Creates a new 48 kHz [`VoiceDecoder`] outputting `channels` (`1` or `2`).
    pub fn new(channels: usize) -> Result<Self, AudioEngineError> {
        let ch = if channels >= 2 { 2 } else { 1 };
        let inner = OpusDecoder::new(AUDIO_SAMPLE_RATE_HZ as i32, ch)
            .map_err(|e| AudioEngineError::Codec(format!("failed to create Opus decoder: {e}")))?;
        Ok(Self {
            inner,
            channels: ch,
        })
    }

    /// Returns output channel count (`1` or `2`).
    #[must_use]
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Decodes an Opus packet into `out` (returns decoded samples per channel).
    pub fn decode(
        &mut self,
        packet: &[u8],
        frame_samples_per_ch: usize,
        out: &mut [f32],
    ) -> Result<usize, AudioEngineError> {
        self.inner
            .decode(packet, frame_samples_per_ch, out)
            .map_err(|e| AudioEngineError::Codec(format!("Opus decode failed: {e}")))
    }

    /// Generates packet-loss concealment (PLC) audio for a missing frame.
    pub fn decode_plc(
        &mut self,
        frame_samples_per_ch: usize,
        out: &mut [f32],
    ) -> Result<usize, AudioEngineError> {
        self.inner
            .decode(&[], frame_samples_per_ch, out)
            .map_err(|e| AudioEngineError::Codec(format!("Opus PLC failed: {e}")))
    }

    /// Attempts in-band FEC recovery for a missing frame using the *following* Opus packet.
    /// Falls back cleanly to PLC if the packet carries no FEC or decoding fails.
    pub fn decode_fec_or_plc(
        &mut self,
        next_packet: &[u8],
        frame_samples_per_ch: usize,
        out: &mut [f32],
    ) -> Result<usize, AudioEngineError> {
        match self
            .inner
            .decode_fec(next_packet, frame_samples_per_ch, out)
        {
            Ok(samples) if samples > 0 => Ok(samples),
            _ => self.decode_plc(frame_samples_per_ch, out),
        }
    }

    /// Resets decoder coding state.
    pub fn reset(&mut self) -> Result<(), AudioEngineError> {
        self.inner
            .reset_state()
            .map_err(|e| AudioEngineError::Codec(format!("Opus decoder reset failed: {e}")))
    }
}

/// Lock-free `rtrb` ring-buffer pair endpoints separating the OS audio callback from async tasks.
pub struct AudioGraphChannels {
    /// Mic PCM samples produced by OS capture callback (mono 48 kHz or native rate).
    pub capture_pcm_rx: Consumer<f32>,
    /// Final mixed speaker PCM consumed by OS playback callback (stereo interleaved 48 kHz).
    pub playback_pcm_tx: Producer<f32>,
    /// Post-mix speaker render reference pushed by playback/mixer for AEC3.
    pub aec_render_ref_rx: Consumer<f32>,
    /// Outbound encoded voice datagrams ready for Tokio QUIC Priority 0 dispatch.
    pub outbound_datagram_rx: Consumer<VoiceDatagramPacket>,
    /// Inbound encoded voice datagrams received from Tokio QUIC transport.
    pub inbound_datagram_tx: Producer<VoiceDatagramPacket>,
    /// Flag set by audio callbacks if an overrun/underrun occurs (never blocks or logs in RT).
    pub xrun_flag: Arc<AtomicBool>,
}

/// OS callback-side endpoints (strictly `Send` and lock-free: zero mutexes, zero heap allocs).
pub struct AudioCallbackEndpoints {
    pub capture_pcm_tx: Producer<f32>,
    pub playback_pcm_rx: Consumer<f32>,
    pub xrun_flag: Arc<AtomicBool>,
}

/// Creates paired lock-free `rtrb` ring buffers for the full voice graph.
#[must_use]
pub fn create_audio_graph_buffers() -> (
    AudioGraphChannels,
    AudioCallbackEndpoints,
    Producer<f32>,
    Producer<VoiceDatagramPacket>,
    Consumer<VoiceDatagramPacket>,
) {
    // ~200 ms capture & playback buffers at 48 kHz stereo (19,200 f32s).
    let pcm_cap = AUDIO_FRAME_SAMPLES_20MS * 2 * 10;
    let (capture_pcm_tx, capture_pcm_rx) = RingBuffer::<f32>::new(pcm_cap);
    let (playback_pcm_tx, playback_pcm_rx) = RingBuffer::<f32>::new(pcm_cap);
    // ~200 ms mono render reference buffer for AEC3 (9,600 f32s = 20 × 10 ms frames).
    let (aec_render_ref_tx, aec_render_ref_rx) =
        RingBuffer::<f32>::new(AUDIO_DSP_FRAME_SAMPLES_10MS * 20);
    // 256 datagrams ≈ 5 seconds of 20 ms Opus frames.
    let (outbound_datagram_tx, outbound_datagram_rx) = RingBuffer::<VoiceDatagramPacket>::new(256);
    let (inbound_datagram_tx, inbound_datagram_rx) = RingBuffer::<VoiceDatagramPacket>::new(256);
    let xrun_flag = Arc::new(AtomicBool::new(false));

    let graph = AudioGraphChannels {
        capture_pcm_rx,
        playback_pcm_tx,
        aec_render_ref_rx,
        outbound_datagram_rx,
        inbound_datagram_tx,
        xrun_flag: Arc::clone(&xrun_flag),
    };
    let callback = AudioCallbackEndpoints {
        capture_pcm_tx,
        playback_pcm_rx,
        xrun_flag,
    };
    (
        graph,
        callback,
        aec_render_ref_tx,
        outbound_datagram_tx,
        inbound_datagram_rx,
    )
}

/// Convenience helper for signalling an audio xrun atomically from an RT callback.
#[inline]
pub fn record_xrun(flag: &AtomicBool) {
    flag.store(true, Ordering::Relaxed);
}
