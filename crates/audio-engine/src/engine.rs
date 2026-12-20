//! High-level [`VoiceEngine`] facade uniting device enumeration & hot-swap, capture DSP,
//! `opus-pure` encode/decode, per-peer adaptive jitter buffers, lock-free `AudioMixer`,
//! Bluetooth HFP conflict detection, Push-to-Talk, and Soundboard injection.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rtrb::{Consumer, Producer, RingBuffer};
use truongchat_protocol::{
    AudioDeviceInfo, PeerAudioLevel, PeerId, VoiceConfig, VoiceDatagramPacket,
};

use crate::capture_dsp::CaptureDspPipeline;
use crate::devices::{AudioDeviceWatcher, enumerate_audio_devices, has_bluetooth_hfp_conflict};
use crate::graph::{
    MAX_VOICE_PEERS, VoiceDecoder, VoiceEncoder, VoicePacketMeta, mono_to_stereo_into,
};
use crate::io::LiveAudioStreams;
use crate::jitter::{AdaptiveJitterBuffer, JitterOutput};
use crate::mixer::{AudioMixer, MixerControls, PeerMixerProducer, create_render_ref_channel};
use crate::ptt::PttController;
use crate::soundboard::{DecodedSoundboardClip, SoundboardTrack};
use crate::{
    AUDIO_DSP_FRAME_SAMPLES_10MS, AUDIO_FRAME_SAMPLES_20MS, AUDIO_SAMPLE_RATE_HZ, AudioEngineError,
};

/// Running mode of [`VoiceEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceEngineMode {
    Stopped,
    /// Headless mock-I/O mode for automated tests and `chaos-sim`.
    Headless,
    /// Live OS `cpal` capture and playback mode.
    Live,
}

struct RemotePeerState {
    slot_index: usize,
    jitter: AdaptiveJitterBuffer,
    decoder: VoiceDecoder,
    producer: PeerMixerProducer,
    decode_scratch: Vec<f32>,
    stereo_scratch: [f32; AUDIO_FRAME_SAMPLES_20MS * 2],
}

/// Complete real-time voice engine controller suitable for `truongchat-daemon` integration.
pub struct VoiceEngine {
    config: VoiceConfig,
    mode: VoiceEngineMode,
    muted: bool,
    deafened: bool,
    epoch_id: u32,
    local_ssrc: u32,
    sequence: u16,
    timestamp_samples: u32,
    peer_volumes: HashMap<PeerId, f32>,
    ssrc_to_peer: HashMap<u32, PeerId>,
    peers: HashMap<PeerId, RemotePeerState>,
    slot_peer_ids: [Option<PeerId>; MAX_VOICE_PEERS],
    mixer_controls: Arc<MixerControls>,
    mixer: AudioMixer,
    capture_dsp: CaptureDspPipeline,
    encoder: VoiceEncoder,
    ptt: PttController,
    soundboard: SoundboardTrack,
    soundboard_tx: Producer<f32>,
    app_audio_tx: Producer<f32>,
    aec_render_ref_rx: Consumer<f32>,
    live_streams: Option<LiveAudioStreams>,
    device_watcher: Option<AudioDeviceWatcher>,
    cached_devices: Vec<AudioDeviceInfo>,
    outbound_datagrams_tx: Producer<VoiceDatagramPacket>,
    outbound_datagrams_rx: Consumer<VoiceDatagramPacket>,
    inbound_datagrams_tx: Producer<VoiceDatagramPacket>,
    inbound_datagrams_rx: Consumer<VoiceDatagramPacket>,
    capture_accum: Vec<f32>,
}

impl VoiceEngine {
    /// Creates a new [`VoiceEngine`] with the given [`VoiceConfig`], local SSRC, and epoch ID.
    pub fn new(
        config: VoiceConfig,
        local_ssrc: u32,
        epoch_id: u32,
    ) -> Result<Self, AudioEngineError> {
        let mixer_controls = Arc::new(MixerControls::default());
        mixer_controls.set_master_gain(config.output_gain);
        mixer_controls.set_duck_screen_share_pct(config.duck_screen_share_pct);

        let mut mixer = AudioMixer::new(Arc::clone(&mixer_controls));
        let (sb_tx, sb_rx) = RingBuffer::<f32>::new(AUDIO_FRAME_SAMPLES_20MS * 2 * 10);
        let (app_tx, app_rx) = RingBuffer::<f32>::new(AUDIO_FRAME_SAMPLES_20MS * 2 * 10);
        let (aec_ref_tx, aec_ref_rx) = create_render_ref_channel();
        mixer.set_soundboard_consumer(sb_rx);
        mixer.set_app_audio_consumer(app_rx);
        mixer.set_aec_render_ref_producer(aec_ref_tx);

        let capture_dsp = CaptureDspPipeline::new(
            AUDIO_SAMPLE_RATE_HZ,
            config.noise_suppression,
            config.echo_cancellation,
            config.input_gain,
        )?;
        let encoder = VoiceEncoder::new(config.stereo_music_mode, config.bitrate_kbps)?;
        let ptt = PttController::new(config.ptt_enabled, config.ptt_keybind.clone());
        let (outbound_datagrams_tx, outbound_datagrams_rx) = RingBuffer::new(256);
        let (inbound_datagrams_tx, inbound_datagrams_rx) = RingBuffer::new(256);

        Ok(Self {
            config,
            mode: VoiceEngineMode::Stopped,
            muted: false,
            deafened: false,
            epoch_id,
            local_ssrc,
            sequence: 0,
            timestamp_samples: 0,
            peer_volumes: HashMap::new(),
            ssrc_to_peer: HashMap::new(),
            peers: HashMap::new(),
            slot_peer_ids: std::array::from_fn(|_| None),
            mixer_controls,
            mixer,
            capture_dsp,
            encoder,
            ptt,
            soundboard: SoundboardTrack::new(),
            soundboard_tx: sb_tx,
            app_audio_tx: app_tx,
            aec_render_ref_rx: aec_ref_rx,
            live_streams: None,
            device_watcher: None,
            cached_devices: Vec::new(),
            outbound_datagrams_tx,
            outbound_datagrams_rx,
            inbound_datagrams_tx,
            inbound_datagrams_rx,
            capture_accum: Vec::with_capacity(AUDIO_FRAME_SAMPLES_20MS * 2),
        })
    }

    /// Starts the engine in headless mock-I/O mode (no OS audio hardware opened).
    pub fn start_headless(&mut self) {
        self.live_streams = None;
        self.mode = VoiceEngineMode::Headless;
    }

    /// Starts live OS `cpal` capture/playback streams and endpoint hot-swap watcher.
    ///
    /// Returns the `AudioCallbackEndpoints`-backed `rtrb` capture consumer and playback producer
    /// wiring inside `LiveAudioStreams` for the daemon's audio pump thread.
    pub fn start_live(
        &mut self,
        capture_tx: Producer<f32>,
        playback_rx: Consumer<f32>,
        xrun_flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<tokio::sync::mpsc::Receiver<Vec<AudioDeviceInfo>>, AudioEngineError> {
        let streams = LiveAudioStreams::start(
            self.config.input_device_id.as_deref(),
            self.config.output_device_id.as_deref(),
            capture_tx,
            playback_rx,
            xrun_flag,
        )?;
        let input_rate = streams.input_sample_rate_hz();
        self.capture_dsp = CaptureDspPipeline::new(
            input_rate,
            self.config.noise_suppression,
            self.config.echo_cancellation,
            self.config.input_gain,
        )?;
        self.cached_devices = enumerate_audio_devices().unwrap_or_default();
        self.live_streams = Some(streams);

        let (watcher, rx) = AudioDeviceWatcher::start(Duration::from_secs(2));
        self.device_watcher = Some(watcher);
        self.mode = VoiceEngineMode::Live;
        Ok(rx)
    }

    /// Rebuilds live OS capture/playback streams on device hot-swap without dropping QUIC sessions.
    pub fn restart_audio_io(
        &mut self,
        capture_tx: Producer<f32>,
        playback_rx: Consumer<f32>,
        xrun_flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), AudioEngineError> {
        if let Some(mut streams) = self.live_streams.take() {
            streams.stop();
        }
        let streams = LiveAudioStreams::start(
            self.config.input_device_id.as_deref(),
            self.config.output_device_id.as_deref(),
            capture_tx,
            playback_rx,
            xrun_flag,
        )?;
        let input_rate = streams.input_sample_rate_hz();
        self.capture_dsp = CaptureDspPipeline::new(
            input_rate,
            self.config.noise_suppression,
            self.config.echo_cancellation,
            self.config.input_gain,
        )?;
        self.live_streams = Some(streams);
        self.cached_devices = enumerate_audio_devices().unwrap_or_default();
        Ok(())
    }

    /// Gracefully stops audio streams and background device watcher.
    pub fn stop(&mut self) {
        if let Some(mut streams) = self.live_streams.take() {
            streams.stop();
        }
        if let Some(mut watcher) = self.device_watcher.take() {
            watcher.stop();
        }
        self.soundboard.stop_all();
        self.capture_accum.clear();
        self.mode = VoiceEngineMode::Stopped;
    }

    /// Returns the current engine mode.
    #[must_use]
    pub fn mode(&self) -> VoiceEngineMode {
        self.mode
    }

    /// Returns the active [`VoiceConfig`].
    #[must_use]
    pub fn config(&self) -> &VoiceConfig {
        &self.config
    }

    /// Updates [`VoiceConfig`] dynamically (reconfiguring DSP, bitrate, stereo mode, ducking, PTT).
    pub fn update_config(&mut self, config: VoiceConfig) -> Result<(), AudioEngineError> {
        let rebuild_encoder = config.stereo_music_mode != self.config.stereo_music_mode;
        self.capture_dsp
            .set_noise_suppression(config.noise_suppression);
        self.capture_dsp
            .set_echo_cancellation(config.echo_cancellation);
        self.capture_dsp.set_input_gain(config.input_gain);
        self.mixer_controls.set_master_gain(config.output_gain);
        self.mixer_controls
            .set_duck_screen_share_pct(config.duck_screen_share_pct);
        self.ptt.set_enabled(config.ptt_enabled);
        self.ptt.set_keybind(config.ptt_keybind.clone());

        if rebuild_encoder {
            self.encoder = VoiceEncoder::new(config.stereo_music_mode, config.bitrate_kbps)?;
        } else {
            self.encoder.set_bitrate_kbps(config.bitrate_kbps);
        }
        self.config = config;
        Ok(())
    }

    /// Enumerates live OS audio devices via `cpal`.
    pub fn list_devices(&mut self) -> Result<Vec<AudioDeviceInfo>, AudioEngineError> {
        let list = enumerate_audio_devices()?;
        self.cached_devices = list.clone();
        Ok(list)
    }

    /// Returns `true` if the currently selected input & output devices have a Bluetooth HFP conflict.
    #[must_use]
    pub fn has_active_bt_hfp_conflict(&self) -> bool {
        let input = self
            .config
            .input_device_id
            .as_deref()
            .and_then(|id| {
                self.cached_devices
                    .iter()
                    .find(|d| d.is_input && d.id == id)
            })
            .or_else(|| {
                self.cached_devices
                    .iter()
                    .find(|d| d.is_input && d.is_default)
            });
        let output = self
            .config
            .output_device_id
            .as_deref()
            .and_then(|id| {
                self.cached_devices
                    .iter()
                    .find(|d| !d.is_input && d.id == id)
            })
            .or_else(|| {
                self.cached_devices
                    .iter()
                    .find(|d| !d.is_input && d.is_default)
            });
        match (input, output) {
            (Some(i), Some(o)) => has_bluetooth_hfp_conflict(i, o),
            _ => false,
        }
    }

    /// Sets local microphone mute state.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Returns whether local microphone is muted.
    #[must_use]
    pub fn is_muted(&self) -> bool {
        self.muted
    }

    /// Sets local deafen state (also silences mixer output).
    pub fn set_deafened(&mut self, deafened: bool) {
        self.deafened = deafened;
        self.mixer_controls.set_deafened(deafened);
    }

    /// Returns whether local output is deafened.
    #[must_use]
    pub fn is_deafened(&self) -> bool {
        self.deafened
    }

    /// Sets manual Push-to-Talk active state.
    pub fn set_ptt_active(&self, active: bool) {
        self.ptt.set_active(active);
    }

    /// Returns a clone of the underlying [`PttController`].
    #[must_use]
    pub fn ptt_controller(&self) -> PttController {
        self.ptt.clone()
    }

    /// Returns whether local capture is currently allowed to transmit (not muted, not deafened,
    /// and PTT gate open).
    #[must_use]
    pub fn is_transmitting(&self) -> bool {
        !self.muted && !self.deafened && self.ptt.is_transmitting()
    }

    /// Updates active encryption epoch ID stamped into outbound [`VoiceDatagramPacket`]s.
    pub fn set_epoch_id(&mut self, epoch_id: u32) {
        self.epoch_id = epoch_id;
    }

    /// Sets per-user playback volume (`0.0..=2.0`, default `1.0`).
    pub fn set_peer_volume(&mut self, peer_id: &PeerId, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.peer_volumes.insert(peer_id.clone(), clamped);
        if let Some(peer) = self.peers.get(peer_id) {
            peer.producer.meter.set_volume(clamped);
        }
    }

    /// Gets per-user playback volume (`0.0..=2.0`, default `1.0`).
    #[must_use]
    pub fn peer_volume(&self, peer_id: &PeerId) -> f32 {
        self.peer_volumes.get(peer_id).copied().unwrap_or(1.0)
    }

    /// Registers a remote peer into the lock-free mixer & jitter decoder graph.
    pub fn add_peer(&mut self, peer_id: PeerId, ssrc: u32) -> Result<usize, AudioEngineError> {
        if let Some(existing) = self.peers.get(&peer_id) {
            return Ok(existing.slot_index);
        }
        let slot_index = self
            .slot_peer_ids
            .iter()
            .position(Option::is_none)
            .ok_or_else(|| {
                AudioEngineError::Backend("voice mixer peer limit (10) reached".into())
            })?;

        let (producer, consumer, meter) =
            AudioMixer::create_peer_channel(peer_id.clone(), slot_index);
        meter.set_volume(self.peer_volume(&peer_id));
        self.mixer.attach_peer_slot(slot_index, consumer, meter);
        self.slot_peer_ids[slot_index] = Some(peer_id.clone());
        self.ssrc_to_peer.insert(ssrc, peer_id.clone());

        let decoder_channels = 2; // Decode directly to stereo for the lock-free mixer.
        let state = RemotePeerState {
            slot_index,
            jitter: AdaptiveJitterBuffer::default(),
            decoder: VoiceDecoder::new(decoder_channels)?,
            producer,
            decode_scratch: vec![0.0; AUDIO_FRAME_SAMPLES_20MS * decoder_channels],
            stereo_scratch: [0.0; AUDIO_FRAME_SAMPLES_20MS * 2],
        };
        self.peers.insert(peer_id, state);
        Ok(slot_index)
    }

    /// Removes a remote peer from the mixer and jitter graph.
    pub fn remove_peer(&mut self, peer_id: &PeerId) {
        if let Some(state) = self.peers.remove(peer_id) {
            self.mixer.detach_peer_slot(state.slot_index);
            self.slot_peer_ids[state.slot_index] = None;
            self.ssrc_to_peer.retain(|_, id| id != peer_id);
        }
    }

    /// Triggers a decoded soundboard clip for simultaneous local playback + outbound voice mix.
    pub fn play_soundboard_clip(&mut self, clip: DecodedSoundboardClip) {
        self.soundboard.trigger(clip);
    }

    /// Feeds one 20 ms mono 48 kHz capture frame (960 samples) through DSP -> Soundboard mix ->
    /// Opus encoder, pushing the resulting [`VoiceDatagramPacket`] to the outbound `rtrb` queue.
    ///
    /// Returns `Some(packet)` when a packet was enqueued (also available via
    /// [`Self::pop_outbound_datagram`]).
    pub fn process_capture_frame_20ms(
        &mut self,
        mono_pcm_960: &[f32; AUDIO_FRAME_SAMPLES_20MS],
    ) -> Result<Option<VoiceDatagramPacket>, AudioEngineError> {
        // Feed any pending post-mix render reference frames into AEC3 BEFORE processing capture.
        let mut ref_frame = [0.0f32; AUDIO_DSP_FRAME_SAMPLES_10MS];
        while self.aec_render_ref_rx.slots() >= AUDIO_DSP_FRAME_SAMPLES_10MS {
            for s in &mut ref_frame {
                *s = self.aec_render_ref_rx.pop().unwrap_or(0.0);
            }
            self.capture_dsp.feed_render_reference_10ms(&ref_frame);
        }

        let mut processed_mono = *mono_pcm_960;
        let mut any_speech = false;

        for chunk in processed_mono.chunks_exact_mut(AUDIO_DSP_FRAME_SAMPLES_10MS) {
            let Ok(frame_ref): Result<&mut [f32; AUDIO_DSP_FRAME_SAMPLES_10MS], _> =
                chunk.try_into()
            else {
                continue;
            };
            let stats = self.capture_dsp.process_10ms(frame_ref);
            if stats.is_speech {
                any_speech = true;
            }
        }

        // Mix active soundboard clips simultaneously into outbound voice + local speaker ring.
        let mut sb_local = [0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];
        let sb_active_local = self.soundboard.mix_local_stereo(&mut sb_local);
        if sb_active_local > 0 {
            for &s in &sb_local {
                let _ = self.soundboard_tx.push(s);
            }
        }

        let transmit_mic = self.is_transmitting();
        if !transmit_mic {
            processed_mono.fill(0.0);
        }

        let sb_active_out = self.soundboard.mix_outbound_mono(&mut processed_mono);
        if !transmit_mic && sb_active_out == 0 {
            return Ok(None);
        }

        let is_dtx = !any_speech && sb_active_out == 0;
        let seq = self.sequence;
        let ts = self.timestamp_samples;
        self.sequence = self.sequence.wrapping_add(1);
        self.timestamp_samples = self
            .timestamp_samples
            .wrapping_add(AUDIO_FRAME_SAMPLES_20MS as u32);

        let meta = VoicePacketMeta {
            sequence: seq,
            timestamp_samples: ts,
            epoch_id: self.epoch_id,
            sender_ssrc: self.local_ssrc,
            is_dtx,
            is_app_audio: false,
        };
        let pkt = if self.encoder.is_stereo_music_mode() {
            let mut stereo = [0.0f32; AUDIO_FRAME_SAMPLES_20MS * 2];
            mono_to_stereo_into(&processed_mono, &mut stereo);
            self.encoder
                .encode_datagram(&stereo, AUDIO_FRAME_SAMPLES_20MS, meta)?
        } else {
            self.encoder
                .encode_datagram(&processed_mono, AUDIO_FRAME_SAMPLES_20MS, meta)?
        };

        let _ = self.outbound_datagrams_tx.push(pkt.clone());
        Ok(Some(pkt))
    }

    /// Pops the next outbound [`VoiceDatagramPacket`] queued for QUIC Priority 0 dispatch.
    pub fn pop_outbound_datagram(&mut self) -> Option<VoiceDatagramPacket> {
        self.outbound_datagrams_rx.pop().ok()
    }

    /// Pushes an inbound [`VoiceDatagramPacket`] received from QUIC into the `rtrb` RX ring.
    pub fn push_inbound_datagram(&mut self, packet: VoiceDatagramPacket) -> bool {
        self.inbound_datagrams_tx.push(packet).is_ok()
    }

    /// Drains inbound datagrams into their per-peer [`AdaptiveJitterBuffer`]s.
    pub fn drain_inbound_to_jitter(&mut self, arrival_ms: u64) -> usize {
        let mut count = 0;
        while let Ok(pkt) = self.inbound_datagrams_rx.pop() {
            if let Some(peer_id) = self.ssrc_to_peer.get(&pkt.sender_ssrc)
                && let Some(peer) = self.peers.get_mut(peer_id)
            {
                peer.jitter.push(pkt, arrival_ms);
                count += 1;
            }
        }
        count
    }

    /// Decodes one 20 ms frame per active peer from its jitter buffer (with FEC/PLC) into the
    /// lock-free mixer queues, then renders `out_stereo` (48 kHz interleaved stereo) with ducking
    /// and `tanh` soft-clipping.
    ///
    /// Also pushes the post-mix render reference into the AEC3 reference buffer.
    pub fn render_playback_frame_20ms(
        &mut self,
        out_stereo: &mut [f32; AUDIO_FRAME_SAMPLES_20MS * 2],
    ) -> Result<bool, AudioEngineError> {
        for peer in self.peers.values_mut() {
            let decision = peer.jitter.pop();
            let decoded_samples = match decision {
                JitterOutput::Buffering => 0,
                JitterOutput::Packet(pkt) => {
                    if let Ok(n) = peer.decoder.decode(
                        &pkt.opus_payload,
                        AUDIO_FRAME_SAMPLES_20MS,
                        &mut peer.decode_scratch,
                    ) {
                        let count = n.min(AUDIO_FRAME_SAMPLES_20MS);
                        peer.stereo_scratch[..count * 2]
                            .copy_from_slice(&peer.decode_scratch[..count * 2]);
                        count
                    } else {
                        0
                    }
                }
                JitterOutput::RecoverWithFec { next_packet, .. } => {
                    if let Ok(n) = peer.decoder.decode_fec_or_plc(
                        &next_packet.opus_payload,
                        AUDIO_FRAME_SAMPLES_20MS,
                        &mut peer.decode_scratch,
                    ) {
                        let count = n.min(AUDIO_FRAME_SAMPLES_20MS);
                        peer.stereo_scratch[..count * 2]
                            .copy_from_slice(&peer.decode_scratch[..count * 2]);
                        count
                    } else {
                        0
                    }
                }
                JitterOutput::Plc { .. } => {
                    if let Ok(n) = peer
                        .decoder
                        .decode_plc(AUDIO_FRAME_SAMPLES_20MS, &mut peer.decode_scratch)
                    {
                        let count = n.min(AUDIO_FRAME_SAMPLES_20MS);
                        peer.stereo_scratch[..count * 2]
                            .copy_from_slice(&peer.decode_scratch[..count * 2]);
                        count
                    } else {
                        0
                    }
                }
            };

            if decoded_samples > 0 {
                for &s in &peer.stereo_scratch[..decoded_samples * 2] {
                    if peer.producer.producer.push(s).is_err() {
                        break;
                    }
                }
            }
        }

        let any_speaking = self.mixer.mix_into(out_stereo);
        Ok(any_speaking)
    }

    /// Pushes interleaved stereo 48 kHz screen-share application audio into the ducked mixer bus.
    pub fn push_app_audio_stereo(&mut self, stereo_pcm: &[f32]) -> usize {
        let mut pushed = 0;
        for &s in stereo_pcm {
            if self.app_audio_tx.push(s).is_err() {
                break;
            }
            pushed += 1;
        }
        pushed
    }

    /// Returns whether any soundboard clip is currently active/playing.
    #[must_use]
    pub fn has_active_soundboard(&self) -> bool {
        self.soundboard.active_count() > 0
    }

    /// Returns the number of inbound datagrams currently queued for jitter decoding.
    #[must_use]
    pub fn queued_inbound_count(&self) -> usize {
        self.inbound_datagrams_rx.slots()
    }

    /// Returns a lock-free snapshot of speaking levels (`rms_db`, `is_speaking`) for all active peers.
    #[must_use]
    pub fn speaking_levels(&self) -> Vec<PeerAudioLevel> {
        self.mixer.snapshot_levels(&self.slot_peer_ids)
    }
}
