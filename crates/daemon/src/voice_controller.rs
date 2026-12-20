//! Thread-safe controller hosting [`truongchat_audio_engine::VoiceEngine`] on a dedicated
//! worker thread (since live OS `cpal::Stream` handles are `!Send` on macOS/Windows).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::mpsc as tokio_mpsc;
use truongchat_audio_engine::rtrb::{Consumer, Producer, RingBuffer};
use truongchat_audio_engine::{
    AUDIO_FRAME_SAMPLES_20MS, AUDIO_SAMPLE_RATE_HZ, DecodedSoundboardClip, MAX_OPUS_BITRATE_KBPS,
    MIN_OPUS_BITRATE_KBPS, PttController, VoiceEngine, enumerate_audio_devices,
};
use truongchat_protocol::{
    AudioDeviceInfo, PeerAudioLevel, PeerId, VoiceConfig, VoiceDatagramPacket,
};
use truongchat_state_crdt::now_ms;

const VOICE_TICK_INTERVAL: Duration = Duration::from_millis(20);
const LIVE_RING_CAPACITY: usize = AUDIO_FRAME_SAMPLES_20MS * 16;

enum VoiceCmd {
    Start {
        epoch_id: u32,
        live_audio: bool,
    },
    Stop,
    SetEpochId(u32),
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
    AddPeer {
        peer_id: PeerId,
        ssrc: u32,
    },
    RemovePeer {
        peer_id: PeerId,
    },
    PlaySoundboardClip(DecodedSoundboardClip),
    PushInboundDatagram(VoiceDatagramPacket),
    SetOutboundSink(Option<tokio_mpsc::UnboundedSender<VoiceDatagramPacket>>),
    SetDeviceChangeSink(Option<tokio_mpsc::UnboundedSender<Vec<AudioDeviceInfo>>>),
    DevicesChanged(Vec<AudioDeviceInfo>),
    InjectCaptureFrame20ms(Box<[f32; AUDIO_FRAME_SAMPLES_20MS]>),
    SpeakingLevels {
        reply: mpsc::SyncSender<Vec<PeerAudioLevel>>,
    },
    Shutdown,
}

struct LiveIoHandles {
    capture_rx: Consumer<f32>,
    playback_tx: Producer<f32>,
    _xrun_flag: Arc<AtomicBool>,
    capture_accum: Vec<f32>,
}

#[allow(clippy::too_many_arguments)]
fn apply_device_change<T, F, G>(
    ctx: &mut T,
    live_slot: &mut Option<LiveIoHandles>,
    live_wanted: bool,
    live_flag: &AtomicBool,
    dev_sink: &Option<tokio_mpsc::UnboundedSender<Vec<AudioDeviceInfo>>>,
    devices: Vec<AudioDeviceInfo>,
    restart_fn: F,
    fallback_headless: G,
) where
    F: FnOnce(&mut T, Producer<f32>, Consumer<f32>, Arc<AtomicBool>) -> Result<(), String>,
    G: FnOnce(&mut T),
{
    let was_live = live_slot.is_some();
    let should_attempt_live = was_live || (live_wanted && !devices.is_empty());
    if should_attempt_live {
        let (cap_tx, cap_rx) = RingBuffer::<f32>::new(LIVE_RING_CAPACITY);
        let (pb_tx, pb_rx) = RingBuffer::<f32>::new(LIVE_RING_CAPACITY);
        let xrun = Arc::new(AtomicBool::new(false));
        let xrun_clone = Arc::clone(&xrun);
        let restart_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            restart_fn(ctx, cap_tx, pb_rx, xrun_clone)
        }));
        match restart_res {
            Ok(Ok(())) => {
                live_flag.store(true, Ordering::Relaxed);
                *live_slot = Some(LiveIoHandles {
                    capture_rx: cap_rx,
                    playback_tx: pb_tx,
                    _xrun_flag: xrun,
                    capture_accum: Vec::with_capacity(AUDIO_FRAME_SAMPLES_20MS * 2),
                });
                if was_live {
                    tracing::info!(
                        devices = devices.len(),
                        "restarted live audio I/O after OS device change"
                    );
                } else {
                    tracing::info!(
                        devices = devices.len(),
                        "recovered live audio I/O after OS device re-plug"
                    );
                }
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    "failed to restart live audio I/O on device change; falling back to headless mode"
                );
                *live_slot = None;
                live_flag.store(false, Ordering::Relaxed);
                fallback_headless(ctx);
            }
            Err(_) => {
                tracing::warn!("live audio I/O hot-swap panicked; falling back to headless mode");
                *live_slot = None;
                live_flag.store(false, Ordering::Relaxed);
                fallback_headless(ctx);
            }
        }
    }
    if let Some(tx) = dev_sink {
        let _ = tx.send(devices);
    }
}

/// Thread-safe handle to a real [`VoiceEngine`] instance running on a dedicated worker thread.
pub struct VoiceController {
    cmd_tx: Sender<VoiceCmd>,
    ptt: PttController,
    config: Mutex<VoiceConfig>,
    peer_volumes: Mutex<BTreeMap<PeerId, f32>>,
    is_live: Arc<AtomicBool>,
    inbound_count: Arc<AtomicU64>,
    outbound_count: Arc<AtomicU64>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl VoiceController {
    /// Spawns a dedicated voice worker hosting a real [`VoiceEngine`].
    ///
    /// Uses headless mode when `live_audio == false` (tests / CI) or degrades cleanly to headless
    /// mode whenever OS audio devices or mic permissions are unavailable.
    pub fn spawn(initial_config: VoiceConfig, local_ssrc: u32, epoch_id: u32) -> Self {
        let sanitized = sanitize_voice_config(initial_config);
        let (cmd_tx, cmd_rx) = mpsc::channel::<VoiceCmd>();
        let (ptt_tx, ptt_rx) = mpsc::sync_channel::<PttController>(1);
        let thread_cfg = sanitized.clone();
        let is_live = Arc::new(AtomicBool::new(false));
        let inbound_count = Arc::new(AtomicU64::new(0));
        let outbound_count = Arc::new(AtomicU64::new(0));

        let worker_live = Arc::clone(&is_live);
        let worker_in = Arc::clone(&inbound_count);
        let worker_out = Arc::clone(&outbound_count);
        let rt_handle = tokio::runtime::Handle::try_current().ok();

        let handle = thread::Builder::new()
            .name("truongchat-voice-engine".into())
            .spawn(move || {
                let mut engine = VoiceEngine::new(thread_cfg.clone(), local_ssrc, epoch_id)
                    .or_else(|_| VoiceEngine::new(VoiceConfig::default(), local_ssrc, epoch_id))
                    .expect("failed to initialize VoiceEngine");
                let _ = ptt_tx.send(engine.ptt_controller());

                let mut session_active = false;
                let mut live_audio_wanted = false;
                let mut live_io: Option<LiveIoHandles> = None;
                let mut watcher_rx: Option<tokio_mpsc::Receiver<Vec<AudioDeviceInfo>>> = None;
                let mut outbound_sink: Option<tokio_mpsc::UnboundedSender<VoiceDatagramPacket>> =
                    None;
                let mut device_change_sink: Option<
                    tokio_mpsc::UnboundedSender<Vec<AudioDeviceInfo>>,
                > = None;
                let mut out_stereo = [0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];
                let silence_mono = [0.0f32; AUDIO_FRAME_SAMPLES_20MS];

                let drain_outbound =
                    |eng: &mut VoiceEngine,
                     sink: &Option<tokio_mpsc::UnboundedSender<VoiceDatagramPacket>>,
                     counter: &AtomicU64| {
                        while let Some(pkt) = eng.pop_outbound_datagram() {
                            counter.fetch_add(1, Ordering::Relaxed);
                            if let Some(tx) = sink {
                                let _ = tx.send(pkt);
                            }
                        }
                    };

                let handle_device_change =
                    |eng: &mut VoiceEngine,
                     live_slot: &mut Option<LiveIoHandles>,
                     live_wanted: bool,
                     live_flag: &AtomicBool,
                     dev_sink: &Option<tokio_mpsc::UnboundedSender<Vec<AudioDeviceInfo>>>,
                     devices: Vec<AudioDeviceInfo>| {
                        apply_device_change(
                            eng,
                            live_slot,
                            live_wanted,
                            live_flag,
                            dev_sink,
                            devices,
                            |e, cap_tx, pb_rx, xrun| {
                                e.restart_audio_io(cap_tx, pb_rx, xrun)
                                    .map_err(|err| err.to_string())
                            },
                            |e| e.start_headless(),
                        );
                    };

                loop {
                    let cmd_opt = if session_active {
                        match cmd_rx.recv_timeout(VOICE_TICK_INTERVAL) {
                            Ok(cmd) => Some(cmd),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match cmd_rx.recv() {
                            Ok(cmd) => Some(cmd),
                            Err(_) => break,
                        }
                    };

                    if let Some(cmd) = cmd_opt {
                        match cmd {
                            VoiceCmd::Start {
                                epoch_id,
                                live_audio,
                            } => {
                                engine.set_epoch_id(epoch_id);
                                live_io = None;
                                watcher_rx = None;
                                live_audio_wanted = live_audio;
                                worker_live.store(false, Ordering::Relaxed);
                                if live_audio {
                                    let (cap_tx, cap_rx) =
                                        RingBuffer::<f32>::new(LIVE_RING_CAPACITY);
                                    let (pb_tx, pb_rx) = RingBuffer::<f32>::new(LIVE_RING_CAPACITY);
                                    let xrun = Arc::new(AtomicBool::new(false));
                                    let xrun_clone = Arc::clone(&xrun);
                                    let start_res = std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(|| {
                                            // Enter Tokio handle so AudioDeviceWatcher::start can spawn cleanly.
                                            let _rt_guard = rt_handle.as_ref().map(|h| h.enter());
                                            engine.start_live(cap_tx, pb_rx, xrun_clone)
                                        }),
                                    );
                                    match start_res {
                                        Ok(Ok(rx)) => {
                                            worker_live.store(true, Ordering::Relaxed);
                                            watcher_rx = Some(rx);
                                            live_io = Some(LiveIoHandles {
                                                capture_rx: cap_rx,
                                                playback_tx: pb_tx,
                                                _xrun_flag: xrun,
                                                capture_accum: Vec::with_capacity(
                                                    AUDIO_FRAME_SAMPLES_20MS * 2,
                                                ),
                                            });
                                        }
                                        Ok(Err(err)) => {
                                            tracing::debug!(
                                                error = %err,
                                                "live cpal audio unavailable; falling back to headless voice mode"
                                            );
                                            engine.start_headless();
                                        }
                                        Err(_) => {
                                            tracing::warn!(
                                                "live cpal audio startup panicked; falling back to headless voice mode"
                                            );
                                            engine.start_headless();
                                        }
                                    }
                                } else {
                                    engine.start_headless();
                                }
                                session_active = true;
                            }
                            VoiceCmd::Stop => {
                                engine.stop();
                                live_io = None;
                                watcher_rx = None;
                                live_audio_wanted = false;
                                worker_live.store(false, Ordering::Relaxed);
                                session_active = false;
                            }
                            VoiceCmd::SetEpochId(epoch_id) => {
                                engine.set_epoch_id(epoch_id);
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
                            VoiceCmd::AddPeer { peer_id, ssrc } => {
                                if let Err(err) = engine.add_peer(peer_id, ssrc) {
                                    tracing::debug!(
                                        error = %err,
                                        "failed to add remote peer to voice mixer"
                                    );
                                }
                            }
                            VoiceCmd::RemovePeer { peer_id } => {
                                engine.remove_peer(&peer_id);
                            }
                            VoiceCmd::PlaySoundboardClip(clip) => {
                                engine.play_soundboard_clip(clip);
                            }
                            VoiceCmd::PushInboundDatagram(pkt) => {
                                if engine.push_inbound_datagram(pkt) {
                                    worker_in.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            VoiceCmd::SetOutboundSink(sink) => {
                                outbound_sink = sink;
                            }
                            VoiceCmd::SetDeviceChangeSink(sink) => {
                                device_change_sink = sink;
                            }
                            VoiceCmd::DevicesChanged(devices) => {
                                if session_active {
                                    handle_device_change(
                                        &mut engine,
                                        &mut live_io,
                                        live_audio_wanted,
                                        &worker_live,
                                        &device_change_sink,
                                        devices,
                                    );
                                } else if let Some(tx) = &device_change_sink {
                                    let _ = tx.send(devices);
                                }
                            }
                            VoiceCmd::InjectCaptureFrame20ms(frame) => {
                                if engine.process_capture_frame_20ms(&frame).is_ok() {
                                    drain_outbound(&mut engine, &outbound_sink, &worker_out);
                                }
                            }
                            VoiceCmd::SpeakingLevels { reply } => {
                                let _ = reply.send(engine.speaking_levels());
                            }
                            VoiceCmd::Shutdown => {
                                engine.stop();
                                drop(live_io);
                                drop(watcher_rx);
                                worker_live.store(false, Ordering::Relaxed);
                                break;
                            }
                        }
                    }

                    if session_active {
                        if let Some(rx) = watcher_rx.as_mut() {
                            let mut latest = None;
                            loop {
                                match rx.try_recv() {
                                    Ok(devices) => latest = Some(devices),
                                    Err(tokio_mpsc::error::TryRecvError::Empty) => break,
                                    Err(tokio_mpsc::error::TryRecvError::Disconnected) => {
                                        watcher_rx = None;
                                        break;
                                    }
                                }
                            }
                            if let Some(devices) = latest {
                                handle_device_change(
                                    &mut engine,
                                    &mut live_io,
                                    live_audio_wanted,
                                    &worker_live,
                                    &device_change_sink,
                                    devices,
                                );
                            }
                        }

                        if let Some(io) = live_io.as_mut() {
                            while let Ok(sample) = io.capture_rx.pop() {
                                io.capture_accum.push(sample);
                                if io.capture_accum.len() >= AUDIO_FRAME_SAMPLES_20MS {
                                    let mut frame = [0.0f32; AUDIO_FRAME_SAMPLES_20MS];
                                    frame.copy_from_slice(
                                        &io.capture_accum[..AUDIO_FRAME_SAMPLES_20MS],
                                    );
                                    io.capture_accum.drain(..AUDIO_FRAME_SAMPLES_20MS);
                                    if engine.process_capture_frame_20ms(&frame).is_ok() {
                                        drain_outbound(&mut engine, &outbound_sink, &worker_out);
                                    }
                                }
                            }
                        } else if engine.has_active_soundboard()
                            && engine.process_capture_frame_20ms(&silence_mono).is_ok()
                        {
                            drain_outbound(&mut engine, &outbound_sink, &worker_out);
                        }

                        if engine.queued_inbound_count() > 0 {
                            engine.drain_inbound_to_jitter(now_ms());
                        }
                        if engine.render_playback_frame_20ms(&mut out_stereo).is_ok()
                            && let Some(io) = live_io.as_mut()
                        {
                            for &s in &out_stereo {
                                if io.playback_tx.push(s).is_err() {
                                    break;
                                }
                            }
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
            is_live,
            inbound_count,
            outbound_count,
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

    /// Starts the engine for an active voice room in headless DSP/mixer mode.
    pub fn start_voice_session(&self, epoch_id: u32) {
        self.start_voice_session_with_mode(epoch_id, false);
    }

    /// Starts the engine for an active voice room, optionally attempting live OS `cpal` audio
    /// (falling back seamlessly to headless mode when no device or permission is available).
    pub fn start_voice_session_with_mode(&self, epoch_id: u32, live_audio: bool) {
        let _ = self.cmd_tx.send(VoiceCmd::Start {
            epoch_id,
            live_audio,
        });
    }

    /// Updates the encryption epoch ID stamped on outbound [`VoiceDatagramPacket`]s.
    pub fn set_epoch_id(&self, epoch_id: u32) {
        let _ = self.cmd_tx.send(VoiceCmd::SetEpochId(epoch_id));
    }

    /// Returns `true` if live OS `cpal` capture/playback is currently active.
    #[must_use]
    pub fn is_live_audio(&self) -> bool {
        self.is_live.load(Ordering::Relaxed)
    }

    /// Registers a remote peer and its deterministic SSRC in the voice jitter/mixer graph.
    pub fn add_peer(&self, peer_id: PeerId, ssrc: u32) {
        let _ = self.cmd_tx.send(VoiceCmd::AddPeer { peer_id, ssrc });
    }

    /// Removes a remote peer from the voice jitter/mixer graph.
    pub fn remove_peer(&self, peer_id: PeerId) {
        let _ = self.cmd_tx.send(VoiceCmd::RemovePeer { peer_id });
    }

    /// Pushes an authenticated/decrypted inbound [`VoiceDatagramPacket`] into the jitter RX ring.
    pub fn push_inbound_datagram(&self, packet: VoiceDatagramPacket) {
        let _ = self.cmd_tx.send(VoiceCmd::PushInboundDatagram(packet));
    }

    /// Attaches (or clears) the outbound [`VoiceDatagramPacket`] sink pumped to `/truongchat/media/1`.
    pub fn set_outbound_datagram_sink(
        &self,
        sink: Option<tokio_mpsc::UnboundedSender<VoiceDatagramPacket>>,
    ) {
        let _ = self.cmd_tx.send(VoiceCmd::SetOutboundSink(sink));
    }

    /// Attaches (or clears) the sink receiving updated OS audio device snapshots whenever
    /// [`truongchat_audio_engine::AudioDeviceWatcher`] detects a hot-swap change.
    pub fn set_device_change_sink(
        &self,
        sink: Option<tokio_mpsc::UnboundedSender<Vec<AudioDeviceInfo>>>,
    ) {
        let _ = self.cmd_tx.send(VoiceCmd::SetDeviceChangeSink(sink));
    }

    /// Triggers an immediate audio device change notification and (if live OS audio is active)
    /// restarts capture/playback I/O without dropping the active voice session.
    pub fn notify_audio_devices_changed(&self, devices: Vec<AudioDeviceInfo>) {
        let _ = self.cmd_tx.send(VoiceCmd::DevicesChanged(devices));
    }

    /// Feeds one 20 ms 48 kHz mono PCM frame through DSP + Opus encode + outbound sink.
    pub fn inject_capture_frame_20ms(&self, mono_pcm_960: [f32; AUDIO_FRAME_SAMPLES_20MS]) {
        let _ = self
            .cmd_tx
            .send(VoiceCmd::InjectCaptureFrame20ms(Box::new(mono_pcm_960)));
    }

    /// Total inbound datagrams accepted into the voice engine RX ring.
    #[must_use]
    pub fn inbound_datagram_count(&self) -> u64 {
        self.inbound_count.load(Ordering::Relaxed)
    }

    /// Total outbound datagrams emitted by the voice engine TX ring.
    #[must_use]
    pub fn outbound_datagram_count(&self) -> u64 {
        self.outbound_count.load(Ordering::Relaxed)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_change_notifies_sink_and_preserves_active_voice_session() {
        let vc = VoiceController::spawn(VoiceConfig::default(), 77, 3);
        let (dg_tx, mut dg_rx) = tokio_mpsc::unbounded_channel();
        let (dev_tx, mut dev_rx) = tokio_mpsc::unbounded_channel();
        vc.set_outbound_datagram_sink(Some(dg_tx));
        vc.set_device_change_sink(Some(dev_tx));
        vc.start_voice_session(3);
        vc.add_peer(PeerId("peer-remote".into()), 99);

        let updated_devices = vec![AudioDeviceInfo {
            id: "usb-headset-1".into(),
            name: "USB Studio Headset".into(),
            is_input: true,
            is_default: true,
            is_bluetooth_hfp: false,
            sample_rate_hz: 48_000,
            channels: 1,
        }];
        vc.notify_audio_devices_changed(updated_devices.clone());

        let got = dev_rx
            .blocking_recv()
            .expect("expected device change notification");
        assert_eq!(got, updated_devices);

        // Active voice session state (epoch, outbound sink, capture encoding) must stay intact.
        let mut tone = [0.0f32; AUDIO_FRAME_SAMPLES_20MS];
        for (i, sample) in tone.iter_mut().enumerate() {
            let t = i as f32 / AUDIO_SAMPLE_RATE_HZ as f32;
            *sample = 0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        }
        vc.inject_capture_frame_20ms(tone);
        let pkt = dg_rx
            .blocking_recv()
            .expect("outbound voice datagram must still flow after device hot-swap");
        assert_eq!(pkt.epoch_id, 3);
        assert_eq!(pkt.sender_ssrc, 77);
        assert!(vc.outbound_datagram_count() >= 1);

        vc.shutdown();
    }

    #[test]
    fn headless_fallback_recovers_live_audio_when_device_replugged() {
        let mut live_slot: Option<LiveIoHandles> = {
            let (_cap_tx, cap_rx) = RingBuffer::<f32>::new(LIVE_RING_CAPACITY);
            let (pb_tx, _pb_rx) = RingBuffer::<f32>::new(LIVE_RING_CAPACITY);
            Some(LiveIoHandles {
                capture_rx: cap_rx,
                playback_tx: pb_tx,
                _xrun_flag: Arc::new(AtomicBool::new(false)),
                capture_accum: Vec::new(),
            })
        };
        let live_flag = AtomicBool::new(true);
        let (dev_tx, mut dev_rx) = tokio_mpsc::unbounded_channel();
        let dev_sink = Some(dev_tx);

        // 1. User unplugs their only headset -> restart fails -> drops to headless mode.
        let mut fallback_called = false;
        apply_device_change(
            &mut fallback_called,
            &mut live_slot,
            true,
            &live_flag,
            &dev_sink,
            Vec::new(),
            |_, _, _, _| Err("no input device available".to_owned()),
            |called| *called = true,
        );
        assert!(fallback_called);
        assert!(live_slot.is_none());
        assert!(!live_flag.load(Ordering::Relaxed));
        assert_eq!(dev_rx.blocking_recv().expect("empty device list"), vec![]);

        // 2. While headless with no devices, do not attempt unnecessary restart.
        let mut restart_called = false;
        apply_device_change(
            &mut restart_called,
            &mut live_slot,
            true,
            &live_flag,
            &dev_sink,
            Vec::new(),
            |called, _, _, _| {
                *called = true;
                Ok(())
            },
            |_| {},
        );
        assert!(!restart_called);
        assert!(live_slot.is_none());
        assert!(!live_flag.load(Ordering::Relaxed));
        let _ = dev_rx.blocking_recv().expect("empty device list");

        // 3. Explicit headless-only sessions (live_wanted = false) must never open OS audio.
        let replugged = vec![AudioDeviceInfo {
            id: "usb-mic-replugged".into(),
            name: "USB Headset".into(),
            is_input: true,
            is_default: true,
            is_bluetooth_hfp: false,
            sample_rate_hz: 48_000,
            channels: 1,
        }];
        apply_device_change(
            &mut restart_called,
            &mut live_slot,
            false,
            &live_flag,
            &dev_sink,
            replugged.clone(),
            |called, _, _, _| {
                *called = true;
                Ok(())
            },
            |_| {},
        );
        assert!(!restart_called);
        assert!(live_slot.is_none());
        assert_eq!(dev_rx.blocking_recv().expect("device list"), replugged);

        // 4. User re-plugs headset during live call -> automatically recovers live OS audio!
        apply_device_change(
            &mut restart_called,
            &mut live_slot,
            true,
            &live_flag,
            &dev_sink,
            replugged.clone(),
            |called, _, _, _| {
                *called = true;
                Ok(())
            },
            |_| panic!("must not fall back when restart succeeds"),
        );
        assert!(restart_called);
        assert!(live_slot.is_some());
        assert!(live_flag.load(Ordering::Relaxed));
        assert_eq!(dev_rx.blocking_recv().expect("device list"), replugged);
    }
}
