//! Steady 60 Hz (or configured target FPS) frame pacer for damage-driven / VRR captures.
//!
//! When the desktop is idle and the OS produces no new damage frames, the pacer repeats
//! the last frame on cadence so the hardware encoder keeps a smooth constant frame rate.
//! When high-refresh VRR capture exceeds `target_fps`, redundant pending frames are
//! coalesced and counted under `dropped_frames`.

/// A frame emitted by [`FramePacer`] on a steady monotonic tick schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacedFrame {
    pub frame_index: u64,
    pub pts_us: u64,
    pub source_pts_us: u64,
    pub is_repeat: bool,
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
}

/// Cumulative pacing metrics reported by [`FramePacer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PacerMetrics {
    pub target_fps: u8,
    pub emitted_frames: u64,
    pub unique_frames: u64,
    pub repeated_frames: u64,
    pub dropped_frames: u64,
}

#[derive(Debug, Clone)]
struct SourceFrame {
    source_pts_us: u64,
    width: u16,
    height: u16,
    data: Vec<u8>,
}

/// Constant-rate frame pacer bridging bursty/idle VRR captures to fixed-cadence encoding.
#[derive(Debug)]
pub struct FramePacer {
    target_fps: u8,
    interval_us: u64,
    next_due_us: Option<u64>,
    emitted_frames: u64,
    unique_frames: u64,
    repeated_frames: u64,
    dropped_frames: u64,
    pending: Option<SourceFrame>,
    last_frame: Option<SourceFrame>,
}

impl FramePacer {
    /// Creates a new pacer targeting `target_fps` (clamped to `15..=120`).
    #[must_use]
    pub fn new(target_fps: u8) -> Self {
        let fps = target_fps.clamp(15, 120);
        let interval_us = 1_000_000u64 / u64::from(fps);
        Self {
            target_fps: fps,
            interval_us,
            next_due_us: None,
            emitted_frames: 0,
            unique_frames: 0,
            repeated_frames: 0,
            dropped_frames: 0,
            pending: None,
            last_frame: None,
        }
    }

    /// Returns the nominal inter-frame interval in microseconds (e.g. `16_666` at 60 Hz).
    #[must_use]
    pub const fn frame_interval_us(&self) -> u64 {
        self.interval_us
    }

    /// Returns the clamped target frame rate in Hz.
    #[must_use]
    pub const fn target_fps(&self) -> u8 {
        self.target_fps
    }

    /// Submits a newly captured source frame from the OS capture backend.
    ///
    /// If a previous frame was still waiting to be emitted on the next tick, it is replaced
    /// and accounted for in [`PacerMetrics::dropped_frames`].
    pub fn submit_source_frame(
        &mut self,
        source_pts_us: u64,
        width: u16,
        height: u16,
        data: Vec<u8>,
    ) {
        if self.pending.is_some() {
            self.dropped_frames += 1;
        }
        self.pending = Some(SourceFrame {
            source_pts_us,
            width,
            height,
            data,
        });
    }

    /// Advances the pacer clock to `now_us` and emits a frame if a cadence slot is due.
    ///
    /// - Emits a pending unique frame if available (`is_repeat = false`).
    /// - Otherwise repeats the last captured frame during idle periods (`is_repeat = true`).
    /// - Returns `None` if no frame has ever been captured or the next slot is not yet due.
    pub fn tick(&mut self, now_us: u64) -> Option<PacedFrame> {
        let due_us = match self.next_due_us {
            Some(due) => due,
            None => {
                // Anchor the cadence to the first tick once we have a frame to emit.
                if self.pending.is_none() && self.last_frame.is_none() {
                    return None;
                }
                self.next_due_us = Some(now_us);
                now_us
            }
        };

        if now_us < due_us {
            return None;
        }

        let (frame, is_repeat) = if let Some(fresh) = self.pending.take() {
            self.last_frame = Some(fresh.clone());
            self.unique_frames += 1;
            (fresh, false)
        } else if let Some(last) = self.last_frame.clone() {
            self.repeated_frames += 1;
            (last, true)
        } else {
            return None;
        };

        let frame_index = self.emitted_frames;
        self.emitted_frames += 1;

        // Advance cleanly without accumulating burst drift if the caller stalled briefly.
        let mut next = due_us.saturating_add(self.interval_us);
        if next <= now_us.saturating_sub(self.interval_us) {
            next = now_us.saturating_add(self.interval_us);
        }
        self.next_due_us = Some(next);

        Some(PacedFrame {
            frame_index,
            pts_us: due_us,
            source_pts_us: frame.source_pts_us,
            is_repeat,
            width: frame.width,
            height: frame.height,
            data: frame.data,
        })
    }

    /// Returns a snapshot of pacing metrics.
    #[must_use]
    pub const fn metrics(&self) -> PacerMetrics {
        PacerMetrics {
            target_fps: self.target_fps,
            emitted_frames: self.emitted_frames,
            unique_frames: self.unique_frames,
            repeated_frames: self.repeated_frames,
            dropped_frames: self.dropped_frames,
        }
    }

    /// Resets cadence state and cached frames while keeping `target_fps`.
    pub fn reset(&mut self) {
        self.next_due_us = None;
        self.emitted_frames = 0;
        self.unique_frames = 0;
        self.repeated_frames = 0;
        self.dropped_frames = 0;
        self.pending = None;
        self.last_frame = None;
    }
}
