//! Real-time 48 kHz Opus voice engine, DSP (`nnnoiseless` RNNoise, `sonora-ns`, `sonora-aec3`),
//! clock-drift resampling (`rubato`), lock-free SPSC ring buffers (`rtrb`), device hot-swap &
//! Bluetooth HFP detection (`cpal` + Windows `wasapi` process loopback), global Push-to-Talk,
//! and soundboard mixer for TruongChat.

pub mod capture_dsp;
pub mod devices;
pub mod engine;
pub mod graph;
pub mod io;
pub mod jitter;
pub mod mixer;
pub mod ptt;
pub mod soundboard;

use thiserror::Error;
use truongchat_protocol::{AudioDeviceInfo, NoiseSuppressionMode, VoiceConfig};

pub use capture_dsp::{CaptureDspPipeline, CaptureFrameStats, DriftResampler, EchoCanceller};
pub use devices::{
    AudioDeviceWatcher, detect_bluetooth_hfp, detect_bluetooth_output, did_devices_change,
    enumerate_audio_devices, has_bluetooth_hfp_conflict,
};
pub use engine::{VoiceEngine, VoiceEngineMode};
pub use graph::{
    AudioCallbackEndpoints, AudioGraphChannels, EncodedOpusFrame, MAX_OPUS_BITRATE_KBPS,
    MAX_VOICE_PEERS, MIN_OPUS_BITRATE_KBPS, SILENCE_FLOOR_DB, SPEAKING_THRESHOLD_DB, VoiceDecoder,
    VoiceEncoder, VoicePacketMeta, compute_rms_db, create_audio_graph_buffers, mono_to_stereo_into,
    soft_clip_tanh, stereo_to_mono_into,
};
pub use io::LiveAudioStreams;
pub use jitter::{
    AdaptiveJitterBuffer, FRAME_DURATION_MS, JitterOutput, JitterStats, MAX_JITTER_TARGET_MS,
    MIN_JITTER_TARGET_MS, seq_diff,
};
pub use mixer::{
    AudioMixer, MAX_VOLUME_GAIN, MIN_VOLUME_GAIN, MixerControls, PEER_QUEUE_CAPACITY_SAMPLES,
    PeerMeterHandle, PeerMixerProducer, create_render_ref_channel,
};
pub use ptt::{PttController, PttMonitorHandle, check_input_monitoring_permission};
pub use rtrb;
pub use soundboard::{DecodedSoundboardClip, SoundboardTrack};

/// Canonical internal voice processing sample rate (48 kHz, matching Opus RFC 6716).
pub const AUDIO_SAMPLE_RATE_HZ: u32 = 48_000;

/// Samples per channel in a standard 20 ms Opus voice frame at 48 kHz.
pub const AUDIO_FRAME_SAMPLES_20MS: usize = 960;

/// Samples per channel in a 10 ms RNNoise / WebRTC AEC3 processing block at 48 kHz.
pub const AUDIO_DSP_FRAME_SAMPLES_10MS: usize = 480;

/// Errors returned by the TruongChat audio engine.
#[derive(Debug, Error)]
pub enum AudioEngineError {
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),
    #[error("audio backend error: {0}")]
    Backend(String),
    #[error("DSP processing error: {0}")]
    Dsp(String),
    #[error("Opus codec error: {0}")]
    Codec(String),
}

/// Lightweight backward-compatible configuration handle retained for Phase 1 callers.
///
/// For the full real-time voice pipeline, use [`VoiceEngine`].
#[derive(Debug, Clone)]
pub struct AudioEngine {
    config: VoiceConfig,
    ptt_active: bool,
}

impl AudioEngine {
    /// Creates a new audio engine handle with the supplied [`VoiceConfig`].
    #[must_use]
    pub fn new(config: VoiceConfig) -> Self {
        Self {
            config,
            ptt_active: false,
        }
    }

    /// Returns the active [`VoiceConfig`].
    #[must_use]
    pub fn config(&self) -> &VoiceConfig {
        &self.config
    }

    /// Updates the active [`VoiceConfig`].
    pub fn update_config(&mut self, config: VoiceConfig) {
        self.config = config;
    }

    /// Sets Push-to-Talk active state.
    pub fn set_ptt_active(&mut self, active: bool) {
        self.ptt_active = active;
    }

    /// Returns whether microphone capture is currently gated open under PTT settings.
    #[must_use]
    pub fn is_mic_open(&self) -> bool {
        !self.config.ptt_enabled || self.ptt_active
    }

    /// Enumerates live OS audio devices via `cpal`.
    pub fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioEngineError> {
        enumerate_audio_devices()
    }

    /// Returns the active noise suppression mode.
    #[must_use]
    pub fn noise_suppression_mode(&self) -> NoiseSuppressionMode {
        self.config.noise_suppression
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new(VoiceConfig::default())
    }
}
