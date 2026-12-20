//! Thread-safe controller hosting [`truongchat_audio_engine::VoiceEngine`] on a dedicated
//! worker thread (since live OS `cpal::Stream` handles are `!Send` on macOS/Windows).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

use parking_lot::Mutex;
use truongchat_audio_engine::{
    AUDIO_SAMPLE_RATE_HZ, DecodedSoundboardClip, MAX_OPUS_BITRATE_KBPS, MIN_OPUS_BITRATE_KBPS,
    PttController, VoiceEngine, enumerate_audio_devices,
};
use truongchat_protocol::{AudioDeviceInfo, PeerAudioLevel, PeerId, VoiceConfig};

enum VoiceCmd {
    StartHeadless {
        epoch_id: u32,
    },
    Stop,
    UpdateConfig {
        config: VoiceConfig,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    SetMuted(bool),
    SetDeafened(bool),
    SetPeerVolume {
        peer_id: PeerId,
        volume: f32,
    },
    PlaySoundboardClip(DecodedSoundboardClip),
    SpeakingLevels {
        reply: mpsc::SyncSender<Vec<PeerAudioLevel>>,
    },
    Shutdown,
}

/// Thread-safe handle to a real [`VoiceEngine`] instance running on a dedicated worker thread.
pub struct VoiceController {
    cmd_tx: Sender<VoiceCmd>,
    ptt: PttController,
    config: Mutex<VoiceConfig>,
    peer_volumes: Mutex<BTreeMap<PeerId, f32>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl VoiceController {
    /// Spawns a dedicated voice worker hosting a real [`VoiceEngine`].
    ///
    /// Uses headless mode when `headless == true` (tests / CI) or falls back cleanly to headless
    /// mode whenever live audio I/O is not active.
    pub fn spawn(initial_config: VoiceConfig, local_ssrc: u32, epoch_id: u32) -> Self {
        let sanitized = sanitize_voice_config(initial_config);
        let (cmd_tx, cmd_rx) = mpsc::channel::<VoiceCmd>();
        let (ptt_tx, ptt_rx) = mpsc::sync_channel::<PttController>(1);
        let thread_cfg = sanitized.clone();

        let handle = thread::Builder::new()
            .name("truongchat-voice-engine".into())
            .spawn(move || {
                let mut engine = VoiceEngine::new(thread_cfg.clone(), local_ssrc, epoch_id)
                    .or_else(|_| VoiceEngine::new(VoiceConfig::default(), local_ssrc, epoch_id))
                    .expect("failed to initialize VoiceEngine");
                let _ = ptt_tx.send(engine.ptt_controller());

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        VoiceCmd::StartHeadless { epoch_id } => {
                            engine.set_epoch_id(epoch_id);
                            engine.start_headless();
                        }
                        VoiceCmd::Stop => {
                            engine.stop();
                        }
                        VoiceCmd::UpdateConfig { config, reply } => {
                            let res = engine.update_config(config).map_err(|e| e.to_string());
                            let _ = reply.send(res);
                        }
                        VoiceCmd::SetMuted(muted) => {
                            engine.set_muted(muted);
                        }
                        VoiceCmd::SetDeafened(deafened) => {
                            engine.set_deafened(deafened);
                        }
                        VoiceCmd::SetPeerVolume { peer_id, volume } => {
                            engine.set_peer_volume(&peer_id, volume);
                        }
                        VoiceCmd::PlaySoundboardClip(clip) => {
                            engine.play_soundboard_clip(clip);
                        }
                        VoiceCmd::SpeakingLevels { reply } => {
                            let _ = reply.send(engine.speaking_levels());
                        }
                        VoiceCmd::Shutdown => {
                            engine.stop();
                            break;
                        }
                    }
                }
            })
            .expect("failed to spawn truongchat-voice-engine thread");

        let ptt = ptt_rx.recv().unwrap_or_else(|_| {
            PttController::new(sanitized.ptt_enabled, sanitized.ptt_keybind.clone())
        });

        Self {
            cmd_tx,
            ptt,
            config: Mutex::new(sanitized),
            peer_volumes: Mutex::new(BTreeMap::new()),
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Enumerates live OS audio devices via `cpal` including Bluetooth HFP flagging.
    #[must_use]
    pub fn list_devices(&self) -> Vec<AudioDeviceInfo> {
        match std::panic::catch_unwind(enumerate_audio_devices) {
            Ok(Ok(devices)) => devices,
            Ok(Err(err)) => {
                tracing::debug!(error = %err, "cpal audio device enumeration returned error");
                Vec::new()
            }
            Err(_) => {
                tracing::warn!(
                    "cpal audio device enumeration panicked; returning empty device list"
                );
                Vec::new()
            }
        }
    }

    /// Returns the active [`VoiceConfig`].
    #[must_use]
    pub fn config(&self) -> VoiceConfig {
        self.config.lock().clone()
    }

    /// Updates [`VoiceConfig`] dynamically on the real [`VoiceEngine`].
    pub fn update_config(&self, config: VoiceConfig) -> Result<VoiceConfig, String> {
        let sanitized = sanitize_voice_config(config);
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(VoiceCmd::UpdateConfig {
                config: sanitized.clone(),
                reply: reply_tx,
            })
            .map_err(|_| "voice engine worker is not running".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "voice engine worker did not reply".to_owned())??;
        *self.config.lock() = sanitized.clone();
        Ok(sanitized)
    }

    /// Starts the engine for an active voice room (headless DSP/mixer mode).
    pub fn start_voice_session(&self, epoch_id: u32) {
        let _ = self.cmd_tx.send(VoiceCmd::StartHeadless { epoch_id });
    }

    /// Stops the active voice session and clears playing soundboard clips.
    pub fn stop_voice_session(&self) {
        let _ = self.cmd_tx.send(VoiceCmd::Stop);
    }

    /// Updates local microphone mute and output deafen states on [`VoiceEngine`].
    pub fn set_voice_state(&self, muted: bool, deafened: bool) {
        let _ = self.cmd_tx.send(VoiceCmd::SetMuted(muted || deafened));
        let _ = self.cmd_tx.send(VoiceCmd::SetDeafened(deafened));
    }

    /// Sets per-peer playback volume (`0.0..=2.0`) on [`VoiceEngine`].
    pub fn set_peer_volume(&self, peer_id: PeerId, volume: f32) -> f32 {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.peer_volumes.lock().insert(peer_id.clone(), clamped);
        let _ = self.cmd_tx.send(VoiceCmd::SetPeerVolume {
            peer_id,
            volume: clamped,
        });
        clamped
    }

    /// Returns the stored playback volume for `peer_id` (`1.0` default).
    #[must_use]
    pub fn peer_volume(&self, peer_id: &PeerId) -> f32 {
        self.peer_volumes
            .lock()
            .get(peer_id)
            .copied()
            .unwrap_or(1.0)
    }

    /// Toggles Push-to-Talk active state atomically on [`VoiceEngine`].
    pub fn set_ptt_active(&self, active: bool) {
        self.ptt.set_active(active);
    }

    /// Returns whether PTT allows transmitting right now.
    #[must_use]
    pub fn is_ptt_transmitting(&self) -> bool {
        self.ptt.is_transmitting()
    }

    /// Triggers a decoded soundboard clip on [`VoiceEngine`].
    pub fn play_soundboard_clip(&self, clip: DecodedSoundboardClip) {
        let _ = self.cmd_tx.send(VoiceCmd::PlaySoundboardClip(clip));
    }

    /// Returns current speaking level meters from [`VoiceEngine`].
    #[must_use]
    pub fn speaking_levels(&self) -> Vec<PeerAudioLevel> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self
            .cmd_tx
            .send(VoiceCmd::SpeakingLevels { reply: reply_tx })
            .is_err()
        {
            return Vec::new();
        }
        reply_rx.recv().unwrap_or_default()
    }

    /// Cleanly shuts down the background voice thread.
    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(VoiceCmd::Shutdown);
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
    }
}

impl Drop for VoiceController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Sanitizes user-supplied [`VoiceConfig`] bounds (32..=512 kbps Opus, gains, ducking 0..=100).
#[must_use]
pub fn sanitize_voice_config(mut config: VoiceConfig) -> VoiceConfig {
    config.bitrate_kbps = config
        .bitrate_kbps
        .clamp(MIN_OPUS_BITRATE_KBPS, MAX_OPUS_BITRATE_KBPS);
    config.input_gain = if config.input_gain.is_finite() {
        config.input_gain.clamp(0.0, 2.0)
    } else {
        1.0
    };
    config.output_gain = if config.output_gain.is_finite() {
        config.output_gain.clamp(0.0, 2.0)
    } else {
        1.0
    };
    config.duck_screen_share_pct = config.duck_screen_share_pct.min(100);
    config
}

/// Attempts to decode an Ogg Opus soundboard clip from disk; falls back to a short gentle chime
/// when the file is unavailable or in another format (e.g. test paths / placeholder WAVs).
#[must_use]
pub fn load_or_synthesize_soundboard_clip(
    clip_id: &str,
    file_path: Option<&Path>,
    volume: f32,
) -> DecodedSoundboardClip {
    if let Some(path) = file_path
        && let Ok(bytes) = std::fs::read(path)
        && let Ok(decoded) = DecodedSoundboardClip::from_ogg_opus_bytes(clip_id, &bytes, volume)
        && !decoded.pcm_stereo_48k.is_empty()
    {
        return decoded;
    }

    // Gentle 80 ms 880 Hz fade-out chime at 48 kHz mono so VoiceEngine soundboard mixing always
    // exercises real PCM frames even in headless tests.
    let samples = (AUDIO_SAMPLE_RATE_HZ as usize) * 80 / 1000;
    let mut mono = Vec::with_capacity(samples);
    for i in 0..samples {
        let t = (i as f32) / (AUDIO_SAMPLE_RATE_HZ as f32);
        let env = 1.0 - (i as f32 / samples as f32);
        mono.push(0.15 * env * (2.0 * std::f32::consts::PI * 880.0 * t).sin());
    }
    DecodedSoundboardClip::from_mono_48k(clip_id, &mono, volume)
}
