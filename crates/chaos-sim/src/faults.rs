//! Deterministic fault injection layer: upload caps, RTT/jitter, burst packet loss,
//! symmetric-NAT relaying, abrupt node kills, and network partition matrices.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use truongchat_protocol::{PeerId, RelayTelemetry};

/// Deterministic link impairment profile (preserved top-level summary type).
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

/// Minimal deterministic PRNG (SplitMix64) for reproducible packet drop, jitter, and fuzzing.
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

    /// Generates the next deterministic `u32`.
    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    /// Returns a deterministic uniform sample in `[0.0, 100.0)`.
    pub fn next_percent(&mut self) -> f32 {
        let unit = (self.next_u64() >> 40) as f32 / ((1u64 << 24) as f32);
        unit * 100.0
    }

    /// Returns a deterministic boolean that is `true` with probability `pct` (`0.0..=100.0`).
    pub fn next_bool_pct(&mut self, pct: f32) -> bool {
        if pct <= 0.0 {
            return false;
        }
        if pct >= 100.0 {
            return true;
        }
        self.next_percent() < pct
    }

    /// Returns a deterministic `usize` in `0..upper` (returns `0` when `upper == 0`).
    pub fn next_range_usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }

    /// Returns a deterministic `u32` in `min..=max`.
    pub fn next_range_u32(&mut self, min: u32, max: u32) -> u32 {
        if max <= min {
            return min;
        }
        let span = u64::from(max - min) + 1;
        min + (self.next_u64() % span) as u32
    }

    /// Fills `buf` with deterministic pseudo-random bytes.
    pub fn fill_bytes(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let word = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

/// Per-node network link characteristics injected into the chaos simulator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeLinkProfile {
    /// Upstream bandwidth cap in Mbps (nodes `< 35.0` MUST be pinned as leaves).
    pub upload_mbps: f32,
    /// Injected baseline round-trip latency to streamer in milliseconds (typically 30–150 ms).
    pub rtt_ms: u32,
    /// Symmetric jitter envelope (+/- ms) around `rtt_ms`.
    pub jitter_ms: u32,
    /// Independent per-packet drop probability (`0.0..=100.0`).
    pub packet_loss_pct: f32,
    /// Probability (`0.0..=100.0`) of entering a burst loss episode on a transmitted packet.
    pub burst_loss_prob_pct: f32,
    /// Number of consecutive packets dropped during a burst loss episode.
    pub burst_loss_len: u32,
    /// Symmetric-NAT simulation flag (`true` forces relay traversal and strict leaf pinning).
    pub is_relayed: bool,
}

impl Default for NodeLinkProfile {
    fn default() -> Self {
        Self {
            upload_mbps: 100.0,
            rtt_ms: 30,
            jitter_ms: 4,
            packet_loss_pct: 0.0,
            burst_loss_prob_pct: 0.0,
            burst_loss_len: 0,
            is_relayed: false,
        }
    }
}

impl NodeLinkProfile {
    /// Creates a healthy relay-eligible fiber node profile.
    #[must_use]
    pub const fn healthy_relay(upload_mbps: f32, rtt_ms: u32) -> Self {
        Self {
            upload_mbps,
            rtt_ms,
            jitter_ms: 3,
            packet_loss_pct: 0.0,
            burst_loss_prob_pct: 0.0,
            burst_loss_len: 0,
            is_relayed: false,
        }
    }

    /// Creates a symmetric-NAT node profile (`is_relayed = true`).
    #[must_use]
    pub const fn symmetric_nat(upload_mbps: f32, rtt_ms: u32) -> Self {
        Self {
            upload_mbps,
            rtt_ms,
            jitter_ms: 8,
            packet_loss_pct: 0.0,
            burst_loss_prob_pct: 0.0,
            burst_loss_len: 0,
            is_relayed: true,
        }
    }

    /// Creates a bandwidth-constrained node profile (`upload_mbps < 35.0`).
    #[must_use]
    pub const fn constrained_upload(upload_mbps: f32, rtt_ms: u32) -> Self {
        Self {
            upload_mbps,
            rtt_ms,
            jitter_ms: 6,
            packet_loss_pct: 0.5,
            burst_loss_prob_pct: 0.0,
            burst_loss_len: 0,
            is_relayed: false,
        }
    }

    /// Creates a degraded branch profile with high packet loss and burst drops.
    #[must_use]
    pub const fn lossy_bursty(
        upload_mbps: f32,
        rtt_ms: u32,
        packet_loss_pct: f32,
        burst_loss_prob_pct: f32,
        burst_loss_len: u32,
    ) -> Self {
        Self {
            upload_mbps,
            rtt_ms,
            jitter_ms: 15,
            packet_loss_pct,
            burst_loss_prob_pct,
            burst_loss_len,
            is_relayed: false,
        }
    }

    /// Converts this link profile into protocol [`RelayTelemetry`] for `peer_id`.
    #[must_use]
    pub fn to_relay_telemetry(&self, peer_id: PeerId, timestamp_ms: u64) -> RelayTelemetry {
        RelayTelemetry {
            peer_id,
            upload_mbps: self.upload_mbps,
            rtt_to_streamer_ms: self.rtt_ms,
            loss_pct: (self.packet_loss_pct / 100.0).clamp(0.0, 1.0),
            is_relayed: self.is_relayed,
            timestamp_ms,
        }
    }
}

/// Deterministic cluster-wide fault matrix covering upload caps, RTT, burst loss,
/// symmetric NAT, node kills, and network partitions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FaultConfig {
    pub seed: u64,
    pub node_profiles: Vec<NodeLinkProfile>,
    /// Blocked undirected node index pairs `(min(a, b), max(a, b))`.
    pub partitioned_pairs: BTreeSet<(usize, usize)>,
    /// Abruptly killed node indices.
    pub killed_nodes: BTreeSet<usize>,
}

impl FaultConfig {
    /// Creates a clean fault config with `node_count` healthy nodes.
    #[must_use]
    pub fn clean(node_count: usize, seed: u64) -> Self {
        Self {
            seed,
            node_profiles: vec![NodeLinkProfile::default(); node_count],
            partitioned_pairs: BTreeSet::new(),
            killed_nodes: BTreeSet::new(),
        }
    }

    /// Builds a realistic 10-node residential/NAT topology:
    /// - Node 0: Streamer (100 Mbps, 10 ms RTT)
    /// - Nodes 1..=6: Relay-eligible viewers (45–100 Mbps, 30–110 ms RTT)
    /// - Node 7: Symmetric NAT (`is_relayed = true`, 150 Mbps — must be leaf-pinned!)
    /// - Node 8: Upload-constrained (`20 Mbps < 35 Mbps` — must be leaf-pinned!)
    /// - Node 9: Symmetric NAT + constrained (`12 Mbps`, `is_relayed = true` — leaf-pinned!)
    #[must_use]
    pub fn realistic_10_node(seed: u64) -> Self {
        let node_profiles = vec![
            NodeLinkProfile::healthy_relay(100.0, 10), // 0: streamer
            NodeLinkProfile::healthy_relay(100.0, 30), // 1: L1 relay candidate
            NodeLinkProfile::healthy_relay(90.0, 38),  // 2: L1 relay candidate
            NodeLinkProfile::healthy_relay(75.0, 52),  // 3: L2 relay candidate
            NodeLinkProfile::healthy_relay(65.0, 64),  // 4: L2 relay candidate
            NodeLinkProfile::healthy_relay(55.0, 82),  // 5: L2 relay candidate
            NodeLinkProfile::healthy_relay(45.0, 110), // 6: L2 relay candidate
            NodeLinkProfile::symmetric_nat(150.0, 42), // 7: symmetric NAT -> LEAF PINNED
            NodeLinkProfile::constrained_upload(20.0, 35), // 8: < 35 Mbps -> LEAF PINNED
            NodeLinkProfile {
                upload_mbps: 12.0,
                rtt_ms: 150,
                jitter_ms: 12,
                packet_loss_pct: 1.0,
                burst_loss_prob_pct: 0.0,
                burst_loss_len: 0,
                is_relayed: true,
            }, // 9: symmetric NAT + < 35 Mbps -> LEAF PINNED
        ];
        Self {
            seed,
            node_profiles,
            partitioned_pairs: BTreeSet::new(),
            killed_nodes: BTreeSet::new(),
        }
    }

    /// Returns the link profile for `node_idx`.
    #[must_use]
    pub fn profile(&self, node_idx: usize) -> Option<&NodeLinkProfile> {
        self.node_profiles.get(node_idx)
    }

    /// Returns a mutable reference to the link profile for `node_idx`.
    pub fn profile_mut(&mut self, node_idx: usize) -> Option<&mut NodeLinkProfile> {
        self.node_profiles.get_mut(node_idx)
    }

    /// Returns `true` if either node is killed or the undirected link `(a, b)` is partitioned.
    #[must_use]
    pub fn is_partitioned(&self, a: usize, b: usize) -> bool {
        if a == b {
            return false;
        }
        if self.killed_nodes.contains(&a) || self.killed_nodes.contains(&b) {
            return true;
        }
        self.partitioned_pairs.contains(&canonical_pair(a, b))
    }

    /// Splits the cluster so every node in `group_a` cannot communicate with any node in `group_b`.
    pub fn apply_partition_split(&mut self, group_a: &[usize], group_b: &[usize]) {
        for &a in group_a {
            for &b in group_b {
                if a != b {
                    self.partitioned_pairs.insert(canonical_pair(a, b));
                }
            }
        }
    }

    /// Removes all network partitions (killed nodes remain killed until revived).
    pub fn heal_all_partitions(&mut self) {
        self.partitioned_pairs.clear();
    }

    /// Marks `node_idx` as abruptly killed.
    pub fn kill_node(&mut self, node_idx: usize) {
        self.killed_nodes.insert(node_idx);
    }

    /// Returns `true` if `node_idx` has been killed.
    #[must_use]
    pub fn is_killed(&self, node_idx: usize) -> bool {
        self.killed_nodes.contains(&node_idx)
    }

    /// Clears the killed state of `node_idx`.
    pub fn revive_node(&mut self, node_idx: usize) {
        self.killed_nodes.remove(&node_idx);
    }
}

/// Stateful deterministic packet impairment engine applying [`FaultConfig`] with burst drops.
#[derive(Debug, Clone)]
pub struct PacketImpairmentEngine {
    pub config: FaultConfig,
    pub rng: DeterministicRng,
    active_burst_drops: BTreeMap<(usize, usize), u32>,
}

impl PacketImpairmentEngine {
    /// Creates a new impairment engine seeded from `config.seed`.
    #[must_use]
    pub fn new(config: FaultConfig) -> Self {
        let seed = config.seed;
        Self {
            config,
            rng: DeterministicRng::new(seed),
            active_burst_drops: BTreeMap::new(),
        }
    }

    /// Returns `true` when a packet from `from` to `to` must be dropped due to kill, partition,
    /// independent loss, or an active Gilbert-Elliott burst loss episode.
    pub fn should_drop_packet(&mut self, from: usize, to: usize) -> bool {
        if self.config.is_partitioned(from, to) {
            return true;
        }
        let pair = (from, to);
        if let Some(rem) = self.active_burst_drops.get_mut(&pair)
            && *rem > 0
        {
            *rem -= 1;
            return true;
        }

        let loss_pct = self
            .config
            .profile(to)
            .map(|p| p.packet_loss_pct)
            .unwrap_or(0.0)
            .max(
                self.config
                    .profile(from)
                    .map(|p| p.packet_loss_pct)
                    .unwrap_or(0.0),
            );
        let burst_prob = self
            .config
            .profile(to)
            .map(|p| p.burst_loss_prob_pct)
            .unwrap_or(0.0);
        let burst_len = self
            .config
            .profile(to)
            .map(|p| p.burst_loss_len)
            .unwrap_or(0);

        if burst_len > 0 && self.rng.next_bool_pct(burst_prob) {
            self.active_burst_drops
                .insert(pair, burst_len.saturating_sub(1));
            return true;
        }

        self.rng.next_bool_pct(loss_pct)
    }

    /// Computes deterministic injected RTT (in ms) for a packet traversing `from -> to`.
    pub fn injected_rtt_ms(&mut self, from: usize, to: usize) -> u32 {
        let a = self.config.profile(from).cloned().unwrap_or_default();
        let b = self.config.profile(to).cloned().unwrap_or_default();
        let base = a.rtt_ms.max(b.rtt_ms);
        let jitter = a.jitter_ms.max(b.jitter_ms);
        if jitter == 0 {
            return base;
        }
        let delta = self.rng.next_range_u32(0, jitter * 2);
        base.saturating_add(delta).saturating_sub(jitter)
    }

    /// Simulates `packet_count` packets traversing `from -> to`, returning `(delivered, dropped)`.
    pub fn simulate_burst(
        &mut self,
        from: usize,
        to: usize,
        packet_count: usize,
    ) -> (usize, usize) {
        let mut delivered = 0usize;
        let mut dropped = 0usize;
        for _ in 0..packet_count {
            if self.should_drop_packet(from, to) {
                dropped += 1;
            } else {
                delivered += 1;
            }
        }
        (delivered, dropped)
    }
}

const fn canonical_pair(a: usize, b: usize) -> (usize, usize) {
    if a < b { (a, b) } else { (b, a) }
}
