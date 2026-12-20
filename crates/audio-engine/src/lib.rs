//! Real-time audio capture, DSP (RNNoise, Sonora NS/AEC3), resampling (`rubato`),
//! lock-free SPSC ring buffers (`rtrb`), and pure-Rust Opus (`opus-pure`) engine.
//!
//! Scaffolded for Phase 2 parallel implementation (Lane C).

use thiserror::Error;
use truongchat_protocol::{AudioDeviceInfo, NoiseSuppressionMode, VoiceConfig};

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

/// Runtime state and configuration handle for the local voice engine.
#[derive(Debug, Clone)]
pub struct AudioEngine {
    config: VoiceConfig,
    ptt_active: bool,
}

impl AudioEngine {
    /// Creates a new audio engine with the supplied [`VoiceConfig`].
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

    /// Enumerates audio devices (Phase 2 Lane C replaces with live `cpal`/`wasapi` enumeration).
    pub fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioEngineError> {
        Ok(Vec::new())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_engine_scaffold_and_dsp_deps_link() {
        let mut engine = AudioEngine::default();
        assert!(engine.is_mic_open());
        let mut cfg = engine.config().clone();
        cfg.ptt_enabled = true;
        engine.update_config(cfg);
        assert!(!engine.is_mic_open());
        engine.set_ptt_active(true);
        assert!(engine.is_mic_open());

        // Verify lock-free SPSC ring buffer & RNNoise state instantiate cleanly.
        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(AUDIO_FRAME_SAMPLES_20MS);
        prod.push(0.5).unwrap();
        assert_eq!(cons.pop().unwrap(), 0.5);

        let _denoise = nnnoiseless::DenoiseState::new();
    }
}
