//! Adaptive sequence-ordered jitter buffer (20–120 ms target latency) with reordering,
//! burst-loss tracking, PLC triggers, and in-band FEC recovery signalling.

use std::collections::BTreeMap;

use truongchat_protocol::VoiceDatagramPacket;

/// Minimum adaptive jitter buffer target latency (1 × 20 ms frame).
pub const MIN_JITTER_TARGET_MS: u32 = 20;

/// Maximum adaptive jitter buffer target latency (6 × 20 ms frames).
pub const MAX_JITTER_TARGET_MS: u32 = 120;

/// Frame duration represented by each voice datagram sequence increment.
pub const FRAME_DURATION_MS: u32 = 20;

/// Signed circular difference `a - b` in 16-bit sequence space (`-32768..=32767`).
#[inline]
#[must_use]
pub fn seq_diff(a: u16, b: u16) -> i32 {
    i32::from(a.wrapping_sub(b) as i16)
}

/// Output produced when popping one 20 ms slot from [`AdaptiveJitterBuffer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitterOutput {
    /// Initial preroll buffering in progress; emit silence.
    Buffering,
    /// In-order packet ready for normal Opus decode.
    Packet(VoiceDatagramPacket),
    /// Sequence `missing_seq` did not arrive, but the next packet is already queued and can be
    /// passed to `OpusDecoder::decode_fec`.
    RecoverWithFec {
        missing_seq: u16,
        next_packet: VoiceDatagramPacket,
    },
    /// Sequence `missing_seq` is missing with no immediate FEC packet available; invoke PLC.
    Plc { missing_seq: u16 },
}

/// Telemetry snapshot for a peer's adaptive jitter buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JitterStats {
    pub target_latency_ms: u32,
    pub buffered_frames: usize,
    pub jitter_estimate_ms: f32,
    pub packets_received: u64,
    pub packets_reordered: u64,
    pub packets_late_dropped: u64,
    pub packets_lost: u64,
    pub fec_recoveries: u64,
    pub plc_frames: u64,
}

/// Per-peer adaptive jitter buffer enforcing strict sequence ordering and dynamic 20–120 ms target.
#[derive(Debug)]
pub struct AdaptiveJitterBuffer {
    packets: BTreeMap<i32, VoiceDatagramPacket>,
    base_seq: Option<u16>,
    next_playout_idx: i32,
    highest_received_idx: i32,
    started: bool,
    target_latency_ms: u32,
    min_target_ms: u32,
    max_target_ms: u32,
    clean_frames_streak: u32,
    consecutive_misses: u32,
    last_arrival_ms: Option<u64>,
    last_timestamp_ms: Option<u32>,
    jitter_estimate_ms: f32,
    packets_received: u64,
    packets_reordered: u64,
    packets_late_dropped: u64,
    packets_lost: u64,
    fec_recoveries: u64,
    plc_frames: u64,
}

impl Default for AdaptiveJitterBuffer {
    fn default() -> Self {
        Self::new(40)
    }
}

impl AdaptiveJitterBuffer {
    /// Creates a new jitter buffer starting at `initial_target_ms` (clamped to `20..=120`).
    #[must_use]
    pub fn new(initial_target_ms: u32) -> Self {
        let target = initial_target_ms.clamp(MIN_JITTER_TARGET_MS, MAX_JITTER_TARGET_MS);
        Self {
            packets: BTreeMap::new(),
            base_seq: None,
            next_playout_idx: 0,
            highest_received_idx: 0,
            started: false,
            target_latency_ms: target,
            min_target_ms: MIN_JITTER_TARGET_MS,
            max_target_ms: MAX_JITTER_TARGET_MS,
            clean_frames_streak: 0,
            consecutive_misses: 0,
            last_arrival_ms: None,
            last_timestamp_ms: None,
            jitter_estimate_ms: 0.0,
            packets_received: 0,
            packets_reordered: 0,
            packets_late_dropped: 0,
            packets_lost: 0,
            fec_recoveries: 0,
            plc_frames: 0,
        }
    }

    /// Returns the current adaptive target latency in milliseconds (`20..=120`).
    #[must_use]
    pub fn target_latency_ms(&self) -> u32 {
        self.target_latency_ms
    }

    /// Returns the target frame count (`1..=6`).
    #[must_use]
    pub fn target_frames(&self) -> usize {
        self.target_latency_ms.div_ceil(FRAME_DURATION_MS).max(1) as usize
    }

    /// Returns the number of packets currently buffered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.packets.len()
    }

    /// Returns `true` if no packets are buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    /// Returns a statistics snapshot for telemetry and tests.
    #[must_use]
    pub fn stats(&self) -> JitterStats {
        JitterStats {
            target_latency_ms: self.target_latency_ms,
            buffered_frames: self.packets.len(),
            jitter_estimate_ms: self.jitter_estimate_ms,
            packets_received: self.packets_received,
            packets_reordered: self.packets_reordered,
            packets_late_dropped: self.packets_late_dropped,
            packets_lost: self.packets_lost,
            fec_recoveries: self.fec_recoveries,
            plc_frames: self.plc_frames,
        }
    }

    /// Inserts an arriving datagram packet with its local arrival timestamp in milliseconds.
    /// Returns `false` if the packet was too late and dropped.
    pub fn push(&mut self, packet: VoiceDatagramPacket, arrival_ms: u64) -> bool {
        let idx = match self.base_seq {
            None => {
                self.base_seq = Some(packet.sequence);
                self.next_playout_idx = 0;
                self.highest_received_idx = 0;
                0
            }
            Some(base) => {
                let rel = seq_diff(packet.sequence, base);
                // Rebase cleanly if sender jumped far ahead/behind (e.g. epoch/stream restart).
                if !(-1024..=1024).contains(&rel) {
                    self.reset();
                    self.base_seq = Some(packet.sequence);
                    self.next_playout_idx = 0;
                    self.highest_received_idx = 0;
                    0
                } else {
                    rel
                }
            }
        };

        // Drop packets older than the current playout cursor (already played or concealed).
        if self.started && idx < self.next_playout_idx {
            self.packets_late_dropped += 1;
            self.increase_target_latency(FRAME_DURATION_MS);
            return false;
        }

        // Duplicate sequence check.
        if self.packets.contains_key(&idx) {
            return true;
        }

        // Update RFC 3550 interarrival jitter estimate (in ms), ignoring huge wrap/jump outliers.
        let ts_ms = packet.timestamp_samples / 48;
        if let (Some(prev_arr), Some(prev_ts)) = (self.last_arrival_ms, self.last_timestamp_ms) {
            let arrival_delta = arrival_ms.saturating_sub(prev_arr) as i64;
            let ts_delta = i64::from(ts_ms.wrapping_sub(prev_ts) as i32);
            if ts_delta.unsigned_abs() <= 5_000 && arrival_delta <= 5_000 {
                let transit_diff = (arrival_delta - ts_delta).unsigned_abs() as f32;
                self.jitter_estimate_ms += (transit_diff - self.jitter_estimate_ms) / 16.0;
                let desired = ((self.jitter_estimate_ms * 2.5).ceil() as u32)
                    .clamp(self.min_target_ms, self.max_target_ms);
                if desired > self.target_latency_ms {
                    self.target_latency_ms = desired.clamp(self.min_target_ms, self.max_target_ms);
                    self.clean_frames_streak = 0;
                }
            }
        }
        self.last_arrival_ms = Some(arrival_ms);
        self.last_timestamp_ms = Some(ts_ms);

        if idx < self.highest_received_idx {
            self.packets_reordered += 1;
        } else {
            self.highest_received_idx = idx;
        }

        self.packets_received += 1;
        self.packets.insert(idx, packet);

        // Hard cap queue depth (~240 ms) to prevent unbounded latency buildup.
        let max_buffered = ((self.max_target_ms / FRAME_DURATION_MS) * 2).max(8) as usize;
        while self.packets.len() > max_buffered {
            if let Some((&oldest_idx, _)) = self.packets.first_key_value() {
                self.packets.remove(&oldest_idx);
                if self.next_playout_idx <= oldest_idx {
                    self.next_playout_idx = oldest_idx + 1;
                }
            }
        }

        true
    }

    /// Pops the next 20 ms playout decision in strict sequence order.
    pub fn pop(&mut self) -> JitterOutput {
        let Some(base) = self.base_seq else {
            return JitterOutput::Buffering;
        };

        if !self.started {
            if self.packets.len() < self.target_frames() {
                return JitterOutput::Buffering;
            }
            if let Some((&first_idx, _)) = self.packets.first_key_value() {
                self.next_playout_idx = first_idx;
            }
            self.started = true;
        }

        let current_idx = self.next_playout_idx;
        if let Some(packet) = self.packets.remove(&current_idx) {
            self.next_playout_idx += 1;
            self.consecutive_misses = 0;
            self.clean_frames_streak = self.clean_frames_streak.saturating_add(1);
            // Gently lower target latency after 50 consecutive clean frames (~1 s).
            if self.clean_frames_streak >= 50 && self.target_latency_ms > self.min_target_ms {
                self.clean_frames_streak = 0;
                let jitter_floor = ((self.jitter_estimate_ms * 2.0).ceil() as u32)
                    .clamp(self.min_target_ms, self.max_target_ms);
                let next = self
                    .target_latency_ms
                    .saturating_sub(FRAME_DURATION_MS)
                    .max(jitter_floor)
                    .max(self.min_target_ms);
                self.target_latency_ms = next;
            }
            return JitterOutput::Packet(packet);
        }

        // Packet missing at current_idx.
        let missing_seq = base.wrapping_add(current_idx as u16);
        self.next_playout_idx += 1;
        self.packets_lost += 1;
        self.consecutive_misses += 1;
        self.clean_frames_streak = 0;

        // Grow target latency on burst loss so future jitter spikes are absorbed smoothly.
        if self.consecutive_misses >= 2 {
            self.increase_target_latency(FRAME_DURATION_MS);
        }

        // If the immediately following packet is already here, signal in-band FEC recovery.
        if let Some(next_pkt) = self.packets.get(&(current_idx + 1)) {
            self.fec_recoveries += 1;
            return JitterOutput::RecoverWithFec {
                missing_seq,
                next_packet: next_pkt.clone(),
            };
        }

        self.plc_frames += 1;
        JitterOutput::Plc { missing_seq }
    }

    /// Resets the jitter buffer state while keeping bounds intact.
    pub fn reset(&mut self) {
        self.packets.clear();
        self.base_seq = None;
        self.next_playout_idx = 0;
        self.highest_received_idx = 0;
        self.started = false;
        self.clean_frames_streak = 0;
        self.consecutive_misses = 0;
        self.last_arrival_ms = None;
        self.last_timestamp_ms = None;
        self.jitter_estimate_ms = 0.0;
    }

    fn increase_target_latency(&mut self, delta_ms: u32) {
        self.target_latency_ms = self
            .target_latency_ms
            .saturating_add(delta_ms)
            .clamp(self.min_target_ms, self.max_target_ms);
        self.clean_frames_streak = 0;
    }
}
