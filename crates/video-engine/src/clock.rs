//! Unified monotonic microsecond clock and receiver A/V sync controller.
//!
//! Uses `mach_absolute_time` on macOS, `QueryPerformanceCounter` on Windows,
//! and `std::time::Instant` as a portable monotonic fallback.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Maximum permissible drift between video PTS and audio playout clock (±25 ms).
pub const AV_SYNC_THRESHOLD_US: i64 = 25_000;

/// High-resolution monotonic clock returning microseconds since an arbitrary epoch.
#[derive(Debug, Default, Clone, Copy)]
pub struct MonotonicClock;

impl MonotonicClock {
    /// Creates a handle to the platform monotonic clock.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Returns the current monotonic timestamp in microseconds.
    #[must_use]
    pub fn now_us(&self) -> u64 {
        platform_now_us()
    }
}

/// Convenience helper returning the current platform monotonic timestamp in microseconds.
#[must_use]
pub fn monotonic_now_us() -> u64 {
    platform_now_us()
}

#[cfg(target_os = "macos")]
fn platform_now_us() -> u64 {
    use std::sync::OnceLock;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_absolute_time() -> u64;
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    }

    static TIMEBASE: OnceLock<(u128, u128)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `info` is a valid, properly aligned writable `MachTimebaseInfo`.
        let status = unsafe { mach_timebase_info(&mut info) };
        if status != 0 || info.denom == 0 {
            (1, 1)
        } else {
            (u128::from(info.numer), u128::from(info.denom))
        }
    });

    // SAFETY: `mach_absolute_time` takes no arguments and is always safe to call.
    let ticks = u128::from(unsafe { mach_absolute_time() });
    let nanos = (ticks * numer) / denom;
    (nanos / 1_000) as u64
}

#[cfg(target_os = "windows")]
fn platform_now_us() -> u64 {
    use std::sync::OnceLock;

    unsafe extern "system" {
        fn QueryPerformanceCounter(lp_performance_count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(lp_frequency: *mut i64) -> i32;
    }

    static FREQ: OnceLock<u128> = OnceLock::new();
    let freq = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: `f` is a valid writable `i64`.
        let ok = unsafe { QueryPerformanceFrequency(&mut f) };
        if ok != 0 && f > 0 { f as u128 } else { 1 }
    });

    let mut counter = 0i64;
    // SAFETY: `counter` is a valid writable `i64`.
    let ok = unsafe { QueryPerformanceCounter(&mut counter) };
    if ok == 0 || counter <= 0 {
        return 0;
    }
    ((counter as u128 * 1_000_000) / freq) as u64
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn platform_now_us() -> u64 {
    use std::sync::OnceLock;
    use std::time::Instant;

    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_micros() as u64
}

/// Action recommended by [`AvSyncController`] for a decoded video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvSyncDecision {
    /// Video frame is within the `±threshold_us` window; render normally.
    Present { delta_us: i64 },
    /// Video frame lags behind audio playout by more than `threshold_us`; drop to catch up.
    DropLate { delta_us: i64 },
    /// Video frame is ahead of audio playout by more than `threshold_us`; repeat previous frame.
    RepeatEarly { delta_us: i64 },
}

/// Receiver-side A/V sync controller enforcing a strict `±25 ms` drop/repeat threshold
/// against the live audio playout clock.
#[derive(Debug)]
pub struct AvSyncController {
    threshold_us: i64,
    audio_clock_us: AtomicU64,
    last_offset_us: AtomicI64,
    presented_frames: AtomicU64,
    dropped_frames: AtomicU64,
    repeated_frames: AtomicU64,
}

impl Default for AvSyncController {
    fn default() -> Self {
        Self::new(AV_SYNC_THRESHOLD_US)
    }
}

impl AvSyncController {
    /// Creates a new sync controller with the given symmetric threshold in microseconds.
    #[must_use]
    pub fn new(threshold_us: i64) -> Self {
        Self {
            threshold_us: threshold_us.abs(),
            audio_clock_us: AtomicU64::new(0),
            last_offset_us: AtomicI64::new(0),
            presented_frames: AtomicU64::new(0),
            dropped_frames: AtomicU64::new(0),
            repeated_frames: AtomicU64::new(0),
        }
    }

    /// Updates the reference audio playout clock timestamp in microseconds.
    pub fn update_audio_clock_us(&self, audio_pts_us: u64) {
        self.audio_clock_us.store(audio_pts_us, Ordering::Relaxed);
    }

    /// Returns the currently recorded audio playout clock timestamp in microseconds.
    #[must_use]
    pub fn audio_clock_us(&self) -> u64 {
        self.audio_clock_us.load(Ordering::Relaxed)
    }

    /// Returns the most recent signed offset (`video_pts_us - audio_pts_us`) in microseconds.
    #[must_use]
    pub fn last_offset_us(&self) -> i64 {
        self.last_offset_us.load(Ordering::Relaxed)
    }

    /// Returns the configured symmetric drift threshold in microseconds.
    #[must_use]
    pub const fn threshold_us(&self) -> i64 {
        self.threshold_us
    }

    /// Evaluates a video frame PTS against the stored audio playout clock.
    #[must_use]
    pub fn evaluate_against_current_audio(&self, video_pts_us: u64) -> AvSyncDecision {
        let audio_pts_us = self.audio_clock_us.load(Ordering::Relaxed);
        self.evaluate_video_pts(video_pts_us, audio_pts_us)
    }

    /// Evaluates a video frame PTS against an explicit audio playout timestamp.
    ///
    /// Signed offset is `delta_us = video_pts_us - audio_pts_us`:
    /// - `delta_us < -threshold_us`: video is late -> [`AvSyncDecision::DropLate`]
    /// - `delta_us >  threshold_us`: video is early -> [`AvSyncDecision::RepeatEarly`]
    /// - otherwise: [`AvSyncDecision::Present`]
    #[must_use]
    pub fn evaluate_video_pts(&self, video_pts_us: u64, audio_pts_us: u64) -> AvSyncDecision {
        self.audio_clock_us.store(audio_pts_us, Ordering::Relaxed);
        let delta_us = (i128::from(video_pts_us) - i128::from(audio_pts_us))
            .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
        self.last_offset_us.store(delta_us, Ordering::Relaxed);

        if delta_us < -self.threshold_us {
            self.dropped_frames.fetch_add(1, Ordering::Relaxed);
            AvSyncDecision::DropLate { delta_us }
        } else if delta_us > self.threshold_us {
            self.repeated_frames.fetch_add(1, Ordering::Relaxed);
            AvSyncDecision::RepeatEarly { delta_us }
        } else {
            self.presented_frames.fetch_add(1, Ordering::Relaxed);
            AvSyncDecision::Present { delta_us }
        }
    }

    /// Returns cumulative `(presented, dropped, repeated)` counters.
    #[must_use]
    pub fn counters(&self) -> (u64, u64, u64) {
        (
            self.presented_frames.load(Ordering::Relaxed),
            self.dropped_frames.load(Ordering::Relaxed),
            self.repeated_frames.load(Ordering::Relaxed),
        )
    }
}
