//! Strictly lock-free real-time audio mixer summing up to 10 peers, screen-share app audio,
//! and soundboard clips with per-user volume (`0.0..=2.0`), automatic screen-share ducking,
//! `tanh` brickwall soft-clipping, speaking-level snapshots, and AEC3 render reference tap.
//!
//! ZERO heap allocations, ZERO mutex locks, and ZERO network I/O occur inside [`AudioMixer::mix_into`].

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use rtrb::{Consumer, Producer, RingBuffer};
use truongchat_protocol::{PeerAudioLevel, PeerId};

use crate::graph::{
    MAX_VOICE_PEERS, SILENCE_FLOOR_DB, SPEAKING_THRESHOLD_DB, compute_rms_db, soft_clip_tanh,
};
use crate::{AUDIO_DSP_FRAME_SAMPLES_10MS, AUDIO_FRAME_SAMPLES_20MS};

/// Maximum per-peer and master volume multiplier (200%).
pub const MAX_VOLUME_GAIN: f32 = 2.0;

/// Minimum volume multiplier (muted).
pub const MIN_VOLUME_GAIN: f32 = 0.0;

/// Pre-allocated per-peer PCM queue depth (~240 ms stereo interleaved at 48 kHz).
pub const PEER_QUEUE_CAPACITY_SAMPLES: usize = AUDIO_FRAME_SAMPLES_20MS * 2 * 12;

/// Lock-free atomic state shared between the RT mixer and the async control/telemetry thread.
#[derive(Debug)]
pub struct PeerMeterHandle {
    pub volume_bits: AtomicU32,
    pub rms_db_bits: AtomicU32,
    pub is_speaking: AtomicBool,
    pub active: AtomicBool,
    pub muted: AtomicBool,
}

impl Default for PeerMeterHandle {
    fn default() -> Self {
        Self {
            volume_bits: AtomicU32::new(1.0f32.to_bits()),
            rms_db_bits: AtomicU32::new(SILENCE_FLOOR_DB.to_bits()),
            is_speaking: AtomicBool::new(false),
            active: AtomicBool::new(false),
            muted: AtomicBool::new(false),
        }
    }
}

impl PeerMeterHandle {
    #[inline]
    pub fn set_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
        } else {
            1.0
        };
        self.volume_bits.store(clamped.to_bits(), Ordering::Relaxed);
    }

    #[inline]
    #[must_use]
    pub fn volume(&self) -> f32 {
        let v = f32::from_bits(self.volume_bits.load(Ordering::Relaxed));
        if v.is_finite() {
            v.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
        } else {
            1.0
        }
    }

    #[inline]
    #[must_use]
    pub fn rms_db(&self) -> f32 {
        f32::from_bits(self.rms_db_bits.load(Ordering::Relaxed))
    }

    #[inline]
    #[must_use]
    pub fn is_speaking(&self) -> bool {
        self.is_speaking.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }
}

/// RT-side mixer slot for one remote peer.
pub struct PeerMixerSlot {
    consumer: Consumer<f32>,
    meter: Arc<PeerMeterHandle>,
    scratch: [f32; AUDIO_FRAME_SAMPLES_20MS * 2],
}

/// Control-side handle for pushing decoded stereo PCM into a mixer slot and tuning volume.
pub struct PeerMixerProducer {
    pub peer_id: PeerId,
    pub slot_index: usize,
    pub producer: Producer<f32>,
    pub meter: Arc<PeerMeterHandle>,
}

/// Shared global mixer controls readable lock-free inside OS audio callbacks.
#[derive(Debug)]
pub struct MixerControls {
    pub master_gain_bits: AtomicU32,
    pub duck_screen_share_pct: AtomicU32,
    pub deafened: AtomicBool,
    pub app_audio_volume_bits: AtomicU32,
    pub soundboard_volume_bits: AtomicU32,
}

impl Default for MixerControls {
    fn default() -> Self {
        Self {
            master_gain_bits: AtomicU32::new(1.0f32.to_bits()),
            duck_screen_share_pct: AtomicU32::new(35),
            deafened: AtomicBool::new(false),
            app_audio_volume_bits: AtomicU32::new(1.0f32.to_bits()),
            soundboard_volume_bits: AtomicU32::new(0.8f32.to_bits()),
        }
    }
}

impl MixerControls {
    #[inline]
    pub fn set_master_gain(&self, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
        } else {
            1.0
        };
        self.master_gain_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    #[inline]
    #[must_use]
    pub fn master_gain(&self) -> f32 {
        let g = f32::from_bits(self.master_gain_bits.load(Ordering::Relaxed));
        if g.is_finite() {
            g.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
        } else {
            1.0
        }
    }

    #[inline]
    pub fn set_duck_screen_share_pct(&self, pct: u8) {
        self.duck_screen_share_pct
            .store(u32::from(pct.min(100)), Ordering::Relaxed);
    }

    #[inline]
    #[must_use]
    pub fn duck_screen_share_pct(&self) -> u8 {
        self.duck_screen_share_pct.load(Ordering::Relaxed).min(100) as u8
    }

    #[inline]
    pub fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::Relaxed);
    }

    #[inline]
    #[must_use]
    pub fn is_deafened(&self) -> bool {
        self.deafened.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_app_audio_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
        } else {
            1.0
        };
        self.app_audio_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }

    #[inline]
    pub fn set_soundboard_volume(&self, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
        } else {
            0.8
        };
        self.soundboard_volume_bits
            .store(clamped.to_bits(), Ordering::Relaxed);
    }
}

/// Lock-free real-time stereo audio mixer (48 kHz interleaved).
pub struct AudioMixer {
    slots: [Option<PeerMixerSlot>; MAX_VOICE_PEERS],
    app_audio_rx: Option<Consumer<f32>>,
    soundboard_rx: Option<Consumer<f32>>,
    aec_render_ref_tx: Option<Producer<f32>>,
    controls: Arc<MixerControls>,
    current_duck_gain: f32,
    duck_scratch: [f32; AUDIO_FRAME_SAMPLES_20MS * 2],
    sb_scratch: [f32; AUDIO_FRAME_SAMPLES_20MS * 2],
}

impl AudioMixer {
    /// Creates a new lock-free [`AudioMixer`] sharing `controls`.
    #[must_use]
    pub fn new(controls: Arc<MixerControls>) -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            app_audio_rx: None,
            soundboard_rx: None,
            aec_render_ref_tx: None,
            controls,
            current_duck_gain: 1.0,
            duck_scratch: [0.0; AUDIO_FRAME_SAMPLES_20MS * 2],
            sb_scratch: [0.0; AUDIO_FRAME_SAMPLES_20MS * 2],
        }
    }

    /// Attaches a lock-free stereo screen-share application audio ring buffer.
    pub fn set_app_audio_consumer(&mut self, consumer: Consumer<f32>) {
        self.app_audio_rx = Some(consumer);
    }

    /// Attaches a lock-free stereo soundboard playback ring buffer.
    pub fn set_soundboard_consumer(&mut self, consumer: Consumer<f32>) {
        self.soundboard_rx = Some(consumer);
    }

    /// Attaches the mono 48 kHz AEC3 render-reference ring buffer producer.
    pub fn set_aec_render_ref_producer(&mut self, producer: Producer<f32>) {
        self.aec_render_ref_tx = Some(producer);
    }

    /// Attaches a peer slot consumer (call during setup or control swap, never inside RT loop).
    pub fn attach_peer_slot(
        &mut self,
        slot_index: usize,
        consumer: Consumer<f32>,
        meter: Arc<PeerMeterHandle>,
    ) {
        if slot_index < MAX_VOICE_PEERS {
            meter.active.store(true, Ordering::Relaxed);
            self.slots[slot_index] = Some(PeerMixerSlot {
                consumer,
                meter,
                scratch: [0.0; AUDIO_FRAME_SAMPLES_20MS * 2],
            });
        }
    }

    /// Detaches a peer slot.
    pub fn detach_peer_slot(&mut self, slot_index: usize) {
        if slot_index < MAX_VOICE_PEERS
            && let Some(slot) = self.slots[slot_index].take()
        {
            slot.meter.active.store(false, Ordering::Relaxed);
            slot.meter.is_speaking.store(false, Ordering::Relaxed);
            slot.meter
                .rms_db_bits
                .store(SILENCE_FLOOR_DB.to_bits(), Ordering::Relaxed);
        }
    }

    /// Creates a new peer ring buffer pair sized for stereo 48 kHz playback.
    #[must_use]
    pub fn create_peer_channel(
        peer_id: PeerId,
        slot_index: usize,
    ) -> (PeerMixerProducer, Consumer<f32>, Arc<PeerMeterHandle>) {
        let (producer, consumer) = RingBuffer::<f32>::new(PEER_QUEUE_CAPACITY_SAMPLES);
        let meter = Arc::new(PeerMeterHandle::default());
        let handle = PeerMixerProducer {
            peer_id,
            slot_index,
            producer,
            meter: Arc::clone(&meter),
        };
        (handle, consumer, meter)
    }

    /// Returns the currently applied screen-share ducking gain (`0.0..=1.0`).
    #[must_use]
    pub fn current_duck_gain(&self) -> f32 {
        self.current_duck_gain
    }

    /// Mixes up to `out_stereo.len()` interleaved stereo `f32` samples with ZERO heap allocations
    /// and ZERO locks. Guarantees every sample written to `out_stereo` is finite and in `[-1.0, 1.0]`.
    ///
    /// Also pushes a mono downmix of the final post-mix render buffer into the AEC3 render
    /// reference ring buffer (if attached).
    ///
    /// Returns `true` if at least one remote peer was actively speaking during this block.
    pub fn mix_into(&mut self, out_stereo: &mut [f32]) -> bool {
        let total_samples = out_stereo.len();
        if total_samples == 0 {
            return false;
        }
        out_stereo.fill(0.0);

        let deafened = self.controls.is_deafened();
        let master_gain = if deafened {
            0.0
        } else {
            self.controls.master_gain()
        };

        let mut any_peer_speaking = false;
        let mut offset = 0;

        while offset < total_samples {
            let chunk_len = (total_samples - offset).min(self.duck_scratch.len());
            let dst = &mut out_stereo[offset..offset + chunk_len];

            // 1. Sum all active remote peers with per-user volume scaling (0.0..=2.0).
            for slot in self.slots.iter_mut().flatten() {
                if !slot.meter.active.load(Ordering::Relaxed) {
                    continue;
                }
                let scratch = &mut slot.scratch[..chunk_len];
                let popped = pop_samples_zero_pad(&mut slot.consumer, scratch);

                let rms_db = if popped > 0 {
                    compute_rms_db(&scratch[..popped])
                } else {
                    SILENCE_FLOOR_DB
                };
                let speaking = rms_db > SPEAKING_THRESHOLD_DB;
                slot.meter
                    .rms_db_bits
                    .store(rms_db.to_bits(), Ordering::Relaxed);
                slot.meter.is_speaking.store(speaking, Ordering::Relaxed);

                if speaking {
                    any_peer_speaking = true;
                }

                if slot.meter.muted.load(Ordering::Relaxed) || popped == 0 {
                    continue;
                }
                let gain = slot.meter.volume();
                for (d, &s) in dst.iter_mut().zip(scratch.iter()) {
                    if s.is_finite() {
                        *d += s * gain;
                    }
                }
            }

            // 2. Smooth automatic screen-share audio ducking envelope (fast attack, gentle release).
            let duck_pct = self.controls.duck_screen_share_pct();
            let target_duck = if any_peer_speaking {
                1.0 - (f32::from(duck_pct) / 100.0)
            } else {
                1.0
            };
            let coeff = if target_duck < self.current_duck_gain {
                0.45 // Fast duck down when a friend starts talking
            } else {
                0.08 // Smooth recovery when they pause
            };
            self.current_duck_gain += (target_duck - self.current_duck_gain) * coeff;
            self.current_duck_gain = self.current_duck_gain.clamp(0.0, 1.0);

            // 3. Mix optional screen-share application audio with ducking applied.
            if let Some(app_rx) = self.app_audio_rx.as_mut() {
                let scratch = &mut self.duck_scratch[..chunk_len];
                let popped = pop_samples_zero_pad(app_rx, scratch);
                if popped > 0 {
                    let raw_app =
                        f32::from_bits(self.controls.app_audio_volume_bits.load(Ordering::Relaxed));
                    let app_gain = (if raw_app.is_finite() {
                        raw_app.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
                    } else {
                        1.0
                    }) * self.current_duck_gain;
                    for (d, &s) in dst.iter_mut().zip(scratch.iter()) {
                        if s.is_finite() {
                            *d += s * app_gain;
                        }
                    }
                }
            }

            // 4. Mix optional soundboard clip audio.
            if let Some(sb_rx) = self.soundboard_rx.as_mut() {
                let scratch = &mut self.sb_scratch[..chunk_len];
                let popped = pop_samples_zero_pad(sb_rx, scratch);
                if popped > 0 {
                    let raw_sb = f32::from_bits(
                        self.controls.soundboard_volume_bits.load(Ordering::Relaxed),
                    );
                    let sb_gain = if raw_sb.is_finite() {
                        raw_sb.clamp(MIN_VOLUME_GAIN, MAX_VOLUME_GAIN)
                    } else {
                        0.8
                    };
                    for (d, &s) in dst.iter_mut().zip(scratch.iter()) {
                        if s.is_finite() {
                            *d += s * sb_gain;
                        }
                    }
                }
            }

            // 5. Master gain + tanh soft-clipper / brickwall limiter (strictly [-1.0, 1.0]).
            for sample in dst.iter_mut() {
                *sample = soft_clip_tanh(*sample * master_gain);
            }

            // 6. Tap final post-mix mono reference into AEC3 render ring buffer.
            if let Some(aec_tx) = self.aec_render_ref_tx.as_mut() {
                let frames = chunk_len / 2;
                let mut f = 0;
                while f < frames {
                    let mono = 0.5 * (dst[f * 2] + dst[f * 2 + 1]);
                    if aec_tx.push(mono).is_err() {
                        break;
                    }
                    f += 1;
                }
            }

            offset += chunk_len;
        }

        any_peer_speaking
    }

    /// Collects lock-free speaking-level snapshots for all active peers (safe to call from async).
    pub fn snapshot_levels(
        &self,
        peer_ids: &[Option<PeerId>; MAX_VOICE_PEERS],
    ) -> Vec<PeerAudioLevel> {
        let mut out = Vec::with_capacity(MAX_VOICE_PEERS);
        for (i, slot_opt) in self.slots.iter().enumerate() {
            if let (Some(slot), Some(peer_id)) = (slot_opt, &peer_ids[i])
                && slot.meter.active.load(Ordering::Relaxed)
            {
                out.push(PeerAudioLevel {
                    peer_id: peer_id.clone(),
                    rms_db: slot.meter.rms_db(),
                    is_speaking: slot.meter.is_speaking(),
                });
            }
        }
        out
    }
}

/// Pops up to `dst.len()` samples from an `rtrb::Consumer<f32>` without allocating, zero-padding
/// any remainder on underrun. Returns how many live samples were read.
#[inline]
fn pop_samples_zero_pad(cons: &mut Consumer<f32>, dst: &mut [f32]) -> usize {
    let mut read = 0;
    for sample in dst.iter_mut() {
        match cons.pop() {
            Ok(s) => {
                *sample = s;
                read += 1;
            }
            Err(_) => {
                *sample = 0.0;
            }
        }
    }
    read
}

/// Helper creating an `rtrb` mono render-reference buffer pair sized for 200 ms at 48 kHz.
#[must_use]
pub fn create_render_ref_channel() -> (Producer<f32>, Consumer<f32>) {
    RingBuffer::<f32>::new(AUDIO_DSP_FRAME_SAMPLES_10MS * 20)
}
