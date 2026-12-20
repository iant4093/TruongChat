//! Deterministic 10-node network chaos simulator for testing voice jitter/PLC, GoP TTL
//! `RESET_STREAM` drops, ABR 4K60 -> 1080p60 fallback, sub-second `iroh 1.7.0` relay-tree
//! failover, 10-peer partition CRDT/FTS5 convergence, and security fuzzing.

pub mod faults;
pub mod sim;

pub use faults::{
    ChaosProfile, DeterministicRng, FaultConfig, NodeLinkProfile, PacketImpairmentEngine,
};
pub use sim::{ChaosCluster, FailoverReport, SimNode};

use thiserror::Error;

/// Errors produced by chaos simulation scenarios.
#[derive(Debug, Error)]
pub enum ChaosSimError {
    #[error("invalid chaos profile: {0}")]
    InvalidProfile(String),
    #[error("simulation assertion failed: {0}")]
    AssertionFailed(String),
    #[error("media transport error: {0}")]
    MediaTransport(#[from] truongchat_media_transport::MediaTransportError),
    #[error("audio engine error: {0}")]
    AudioEngine(#[from] truongchat_audio_engine::AudioEngineError),
    #[error("state CRDT error: {0}")]
    StateCrdt(#[from] truongchat_state_crdt::StateCrdtError),
    #[error("protocol error: {0}")]
    Protocol(#[from] truongchat_protocol::ProtocolError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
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
