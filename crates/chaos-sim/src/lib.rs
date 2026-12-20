//! Deterministic network chaos simulator for testing voice jitter/PLC, GoP TTL `RESET_STREAM`
//! drops, ABR 4K60 -> 1080p60 fallback, and P2P relay-tree failover under adverse link conditions.
//!
//! Scaffolded for Phase 4 parallel implementation (Lane F).

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Deterministic link impairment profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChaosProfile {
    pub name: String,
    pub packet_loss_pct: f32,
    pub base_rtt_ms: u32,
    pub jitter_ms: u32,
    pub bandwidth_cap_kbps: Option<u32>,
    pub seed: u64,
}

impl Default for ChaosProfile {
    fn default() -> Self {
        Self {
            name: "clean-lan".into(),
            packet_loss_pct: 0.0,
            base_rtt_ms: 8,
            jitter_ms: 1,
            bandwidth_cap_kbps: None,
            seed: 42,
        }
    }
}

/// Errors produced by chaos simulation scenarios.
#[derive(Debug, Error)]
pub enum ChaosSimError {
    #[error("invalid chaos profile: {0}")]
    InvalidProfile(String),
    #[error("simulation assertion failed: {0}")]
    AssertionFailed(String),
}

/// Minimal deterministic PRNG (SplitMix64) for reproducible packet drop & jitter decisions.
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    /// Creates a new deterministic RNG seeded with `seed`.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generates the next deterministic `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Returns a deterministic uniform sample in `[0.0, 100.0)`.
    pub fn next_percent(&mut self) -> f32 {
        let unit = (self.next_u64() >> 40) as f32 / ((1u64 << 24) as f32);
        unit * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_rng_reproduces_identical_sequences() {
        let mut a = DeterministicRng::new(1337);
        let mut b = DeterministicRng::new(1337);
        for _ in 0..16 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
        let profile = ChaosProfile::default();
        assert_eq!(profile.packet_loss_pct, 0.0);
    }
}
