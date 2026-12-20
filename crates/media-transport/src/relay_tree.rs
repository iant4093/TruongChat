//! 2-branch (`k = 2`) P2P relay tree controller with strict leaf pinning,
//! pre-warmed cycle-free failover, and per-branch adaptive bitrate (ABR).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use truongchat_protocol::{
    ChannelId, GroupId, PeerId, RelayTelemetry, RelayTreeNode, RelayTreeSnapshot, StreamQualityRung,
};

/// Maximum number of downstream child peers any relay node may serve (`k = 2`).
pub const MAX_BRANCH_FACTOR: usize = 2;

/// Minimum upstream bandwidth (in Mbps) required for a peer to act as an interior relay.
pub const MIN_RELAY_UPLOAD_MBPS: f32 = 35.0;

/// Stall duration (in milliseconds) after which a child promotes its backup parent immediately.
pub const FAILOVER_STALL_THRESHOLD_MS: u64 = 400;

/// Packet-loss ratio (`0.0..=1.0`) triggering local branch downgrade to `Fallback1080p60`.
pub const ABR_LOSS_DOWNGRADE_THRESHOLD: f32 = 0.05;

/// Recent GoP TTL expiry count triggering local branch downgrade to `Fallback1080p60`.
pub const ABR_DROPPED_GOP_DOWNGRADE_THRESHOLD: u64 = 2;

/// Healthy packet-loss ratio ceiling required to count toward upgrading back to `Primary4k60`.
pub const ABR_LOSS_UPGRADE_THRESHOLD: f32 = 0.01;

/// Consecutive healthy ABR evaluations needed to restore a branch to `Primary4k60`.
pub const ABR_HEALTHY_TICKS_FOR_UPGRADE: u32 = 8;

/// Computes the deterministic relay placement score for a peer:
///
/// `score = upload_mbps.min(100.0) * (1.0 - loss_pct.clamp(0.0, 1.0)) - 0.5 * rtt_to_streamer_ms`
#[must_use]
pub fn relay_score(telemetry: &RelayTelemetry) -> f32 {
    let upload = if telemetry.upload_mbps.is_finite() {
        telemetry.upload_mbps.clamp(0.0, 100.0)
    } else {
        0.0
    };
    let loss = if telemetry.loss_pct.is_finite() {
        telemetry.loss_pct.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let rtt = telemetry.rtt_to_streamer_ms as f32;
    upload * (1.0 - loss) - 0.5 * rtt
}

/// Returns `true` if a peer is ineligible to relay and must be pinned strictly as a leaf node.
#[must_use]
pub fn is_leaf_pinned(telemetry: &RelayTelemetry) -> bool {
    telemetry.is_relayed
        || !telemetry.upload_mbps.is_finite()
        || telemetry.upload_mbps < MIN_RELAY_UPLOAD_MBPS
}

/// Action emitted when a child detects a parent stall (`> 400 ms`) or disconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverAction {
    pub child_peer_id: PeerId,
    pub failed_parent_id: PeerId,
    pub new_parent: PeerId,
    pub send_pli_to_streamer: bool,
    pub generation: u64,
}

/// Local branch quality-rung adjustment emitted by [`RelayTreeController::evaluate_branch_abr`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbrDecision {
    pub peer_id: PeerId,
    pub previous_rung: StreamQualityRung,
    pub new_rung: StreamQualityRung,
    pub affected_peers: Vec<PeerId>,
    pub reason: &'static str,
}

#[derive(Debug, Clone)]
struct ViewerState {
    telemetry: RelayTelemetry,
    active_rung: StreamQualityRung,
    healthy_ticks: u32,
}

/// Stateful controller managing on-demand viewers in a `k = 2` P2P relay tree.
#[derive(Debug)]
pub struct RelayTreeController {
    streamer_peer_id: PeerId,
    group_id: GroupId,
    channel_id: ChannelId,
    viewers: BTreeMap<PeerId, ViewerState>,
    demoted_parents: BTreeSet<PeerId>,
    nodes: BTreeMap<PeerId, RelayTreeNode>,
    generation: u64,
}

impl RelayTreeController {
    /// Creates a new empty relay tree rooted at `streamer_peer_id`.
    #[must_use]
    pub fn new(streamer_peer_id: PeerId, group_id: GroupId, channel_id: ChannelId) -> Self {
        Self {
            streamer_peer_id,
            group_id,
            channel_id,
            viewers: BTreeMap::new(),
            demoted_parents: BTreeSet::new(),
            nodes: BTreeMap::new(),
            generation: 0,
        }
    }

    /// Returns the root streamer peer ID.
    #[must_use]
    pub const fn streamer_peer_id(&self) -> &PeerId {
        &self.streamer_peer_id
    }

    /// Returns the current topology generation counter.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Registers an on-demand viewer and recomputes the `k = 2` relay tree.
    pub fn add_viewer(&mut self, telemetry: RelayTelemetry) -> RelayTreeSnapshot {
        if telemetry.peer_id == self.streamer_peer_id {
            return self.snapshot();
        }
        let peer_id = telemetry.peer_id.clone();
        self.demoted_parents.remove(&peer_id);
        self.viewers.insert(
            peer_id,
            ViewerState {
                telemetry,
                active_rung: StreamQualityRung::Primary4k60,
                healthy_ticks: 0,
            },
        );
        self.recompute()
    }

    /// Updates a viewer's telemetry heartbeat and recomputes the tree topology.
    pub fn update_telemetry(&mut self, telemetry: RelayTelemetry) -> RelayTreeSnapshot {
        if telemetry.peer_id == self.streamer_peer_id {
            return self.snapshot();
        }
        let peer_id = telemetry.peer_id.clone();
        if let Some(entry) = self.viewers.get_mut(&peer_id) {
            entry.telemetry = telemetry;
        } else {
            self.viewers.insert(
                peer_id,
                ViewerState {
                    telemetry,
                    active_rung: StreamQualityRung::Primary4k60,
                    healthy_ticks: 0,
                },
            );
        }
        self.recompute()
    }

    /// Removes a viewer from the tree, emitting [`FailoverAction`]s for any displaced children
    /// before recomputing topology.
    pub fn remove_viewer(&mut self, peer_id: &PeerId) -> (Vec<FailoverAction>, RelayTreeSnapshot) {
        let mut actions = Vec::new();
        if let Some(removed_node) = self.nodes.get(peer_id).cloned() {
            let children = self.children_of(peer_id);
            for child_id in children {
                let fallback = self
                    .nodes
                    .get(&child_id)
                    .and_then(|n| n.backup_parent_id.clone())
                    .filter(|b| b != peer_id && b != &child_id)
                    .unwrap_or_else(|| self.streamer_peer_id.clone());
                actions.push(FailoverAction {
                    child_peer_id: child_id,
                    failed_parent_id: removed_node.peer_id.clone(),
                    new_parent: fallback,
                    send_pli_to_streamer: true,
                    generation: self.generation + 1,
                });
            }
        }
        self.viewers.remove(peer_id);
        self.demoted_parents.remove(peer_id);
        let snap = self.recompute();
        (actions, snap)
    }

    /// Handles a stalled or unresponsive parent reported by `child_peer_id`.
    ///
    /// When `stall_ms > 400`, immediately promotes the child's pre-warmed `backup_parent_id`,
    /// demotes the stalled parent so it is not immediately reassigned children, recomputes
    /// the topology, and returns a [`FailoverAction`] requesting a PLI keyframe.
    pub fn handle_parent_stall(
        &mut self,
        child_peer_id: &PeerId,
        stall_ms: u64,
    ) -> Option<FailoverAction> {
        if stall_ms <= FAILOVER_STALL_THRESHOLD_MS {
            return None;
        }
        let child_node = self.nodes.get(child_peer_id)?.clone();
        let failed_parent_id = child_node.parent_peer_id.clone()?;
        let new_parent = child_node
            .backup_parent_id
            .clone()
            .filter(|b| b != &failed_parent_id && b != child_peer_id)
            .unwrap_or_else(|| self.streamer_peer_id.clone());

        if failed_parent_id != self.streamer_peer_id {
            self.demoted_parents.insert(failed_parent_id.clone());
        }

        // Apply immediate promotion first before full recompute for deterministic new_parent.
        let snapshot = self.recompute();
        Some(FailoverAction {
            child_peer_id: child_peer_id.clone(),
            failed_parent_id,
            new_parent,
            send_pli_to_streamer: true,
            generation: snapshot.generation,
        })
    }

    /// Clears a previous stall demotion once a parent recovers and passes health checks.
    pub fn clear_parent_demotion(&mut self, peer_id: &PeerId) -> RelayTreeSnapshot {
        self.demoted_parents.remove(peer_id);
        self.recompute()
    }

    /// Evaluates per-branch Adaptive Bitrate (ABR) locally for `peer_id` without downgrading
    /// healthy sibling branches.
    ///
    /// Congested peers (and their downstream subtree) step down to `Fallback1080p60` when
    /// `loss_pct >= 0.05` or `dropped_gops_delta >= 2`. Sustained low loss promotes them back
    /// to `Primary4k60`.
    pub fn evaluate_branch_abr(
        &mut self,
        peer_id: &PeerId,
        loss_pct: f32,
        dropped_gops_delta: u64,
    ) -> Option<AbrDecision> {
        let current_rung = self.viewers.get(peer_id)?.active_rung;

        if loss_pct >= ABR_LOSS_DOWNGRADE_THRESHOLD
            || dropped_gops_delta >= ABR_DROPPED_GOP_DOWNGRADE_THRESHOLD
        {
            let mut affected = vec![peer_id.clone()];
            affected.extend(self.descendants_of(peer_id));
            if let Some(state) = self.viewers.get_mut(peer_id) {
                state.healthy_ticks = 0;
            }
            if current_rung == StreamQualityRung::Primary4k60 {
                for p in &affected {
                    if let Some(state) = self.viewers.get_mut(p) {
                        state.active_rung = StreamQualityRung::Fallback1080p60;
                        state.healthy_ticks = 0;
                    }
                    if let Some(node) = self.nodes.get_mut(p) {
                        node.active_rung = StreamQualityRung::Fallback1080p60;
                    }
                }
                self.generation += 1;
                return Some(AbrDecision {
                    peer_id: peer_id.clone(),
                    previous_rung: StreamQualityRung::Primary4k60,
                    new_rung: StreamQualityRung::Fallback1080p60,
                    affected_peers: affected,
                    reason: if dropped_gops_delta >= ABR_DROPPED_GOP_DOWNGRADE_THRESHOLD {
                        "repeated GoP TTL expiry"
                    } else {
                        "elevated branch packet loss"
                    },
                });
            }
            return None;
        }

        if loss_pct < ABR_LOSS_UPGRADE_THRESHOLD && dropped_gops_delta == 0 {
            let should_upgrade = if let Some(state) = self.viewers.get_mut(peer_id) {
                state.healthy_ticks = state.healthy_ticks.saturating_add(1);
                current_rung == StreamQualityRung::Fallback1080p60
                    && state.healthy_ticks >= ABR_HEALTHY_TICKS_FOR_UPGRADE
            } else {
                false
            };

            if should_upgrade {
                let mut affected = vec![peer_id.clone()];
                affected.extend(self.descendants_of(peer_id));
                for p in &affected {
                    if let Some(state) = self.viewers.get_mut(p) {
                        state.active_rung = StreamQualityRung::Primary4k60;
                        state.healthy_ticks = 0;
                    }
                    if let Some(node) = self.nodes.get_mut(p) {
                        node.active_rung = StreamQualityRung::Primary4k60;
                    }
                }
                self.generation += 1;
                return Some(AbrDecision {
                    peer_id: peer_id.clone(),
                    previous_rung: StreamQualityRung::Fallback1080p60,
                    new_rung: StreamQualityRung::Primary4k60,
                    affected_peers: affected,
                    reason: "sustained healthy branch telemetry",
                });
            }
        }

        None
    }

    /// Recomputes the full `k = 2` relay topology, preserving leaf-pinning invariants and
    /// cycle-free pre-warmed backup parents.
    pub fn recompute(&mut self) -> RelayTreeSnapshot {
        self.generation += 1;

        let mut eligible: Vec<(f32, PeerId)> = Vec::new();
        let mut pinned_leaves: Vec<(f32, PeerId)> = Vec::new();

        for (peer_id, state) in &self.viewers {
            let score = relay_score(&state.telemetry);
            let pinned = is_leaf_pinned(&state.telemetry) || self.demoted_parents.contains(peer_id);
            if pinned {
                pinned_leaves.push((score, peer_id.clone()));
            } else {
                eligible.push((score, peer_id.clone()));
            }
        }

        // Deterministic sort: highest score first, tie-broken lexicographically by PeerId.
        let cmp =
            |a: &(f32, PeerId), b: &(f32, PeerId)| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1));
        eligible.sort_by(cmp);
        pinned_leaves.sort_by(cmp);

        // Placement order: eligible interior candidates first, then strictly pinned leaves.
        let mut placement_order: Vec<(PeerId, f32, bool)> = Vec::with_capacity(self.viewers.len());
        for (score, id) in &eligible {
            placement_order.push((id.clone(), *score, false));
        }
        for (score, id) in &pinned_leaves {
            placement_order.push((id.clone(), *score, true));
        }

        let mut nodes: BTreeMap<PeerId, RelayTreeNode> = BTreeMap::new();
        let mut child_counts: BTreeMap<PeerId, usize> = BTreeMap::new();
        child_counts.insert(self.streamer_peer_id.clone(), 0);

        // Queue of open parent slots: `(hop_depth, score, peer_id)` where only streamer
        // or non-pinned eligible nodes are ever enqueued.
        let mut open_parents: Vec<(u8, f32, PeerId)> =
            vec![(0, f32::INFINITY, self.streamer_peer_id.clone())];

        for (peer_id, score, is_pinned) in placement_order {
            // Pick shallowest open slot first (keeps 9 viewers within <= 3 hops),
            // breaking ties by highest parent score, then PeerId.
            open_parents.sort_by(|a, b| {
                a.0.cmp(&b.0)
                    .then_with(|| b.1.total_cmp(&a.1))
                    .then_with(|| a.2.cmp(&b.2))
            });

            let chosen = open_parents
                .iter()
                .find(|(_, _, cand)| {
                    child_counts.get(cand).copied().unwrap_or(0) < MAX_BRANCH_FACTOR
                })
                .cloned();

            let (parent_id, hop_depth) = match chosen {
                Some((parent_depth, _, cand)) => {
                    *child_counts.entry(cand.clone()).or_insert(0) += 1;
                    (cand, parent_depth.saturating_add(1))
                }
                None => {
                    // Only reachable if every viewer is leaf-pinned (no eligible relays available).
                    // Attach directly to streamer so no viewer is ever orphaned, while leaf-pinned
                    // peers strictly remain childless.
                    *child_counts
                        .entry(self.streamer_peer_id.clone())
                        .or_insert(0) += 1;
                    (self.streamer_peer_id.clone(), 1)
                }
            };

            let active_rung = self
                .viewers
                .get(&peer_id)
                .map(|v| v.active_rung)
                .unwrap_or(StreamQualityRung::Primary4k60);
            let true_leaf_pinned = self
                .viewers
                .get(&peer_id)
                .is_some_and(|v| is_leaf_pinned(&v.telemetry));

            nodes.insert(
                peer_id.clone(),
                RelayTreeNode {
                    peer_id: peer_id.clone(),
                    parent_peer_id: Some(parent_id),
                    backup_parent_id: None,
                    hop_depth,
                    is_leaf_pinned: true_leaf_pinned,
                    active_rung,
                },
            );

            // Strictly forbid leaf-pinned or stall-demoted peers from accepting children.
            if !is_pinned {
                child_counts.entry(peer_id.clone()).or_insert(0);
                open_parents.push((hop_depth, score, peer_id));
            }
        }

        // Pre-warm deterministic cycle-free `backup_parent_id` for every node.
        let mut children_map: BTreeMap<PeerId, Vec<PeerId>> = BTreeMap::new();
        for node in nodes.values() {
            if let Some(parent) = &node.parent_peer_id {
                children_map
                    .entry(parent.clone())
                    .or_default()
                    .push(node.peer_id.clone());
            }
        }

        let all_ids: Vec<PeerId> = nodes.keys().cloned().collect();
        for peer_id in all_ids {
            let mut excluded = BTreeSet::new();
            excluded.insert(peer_id.clone());
            collect_descendants(&peer_id, &children_map, &mut excluded);

            let current_parent = nodes.get(&peer_id).and_then(|n| n.parent_peer_id.clone());
            let my_depth = nodes.get(&peer_id).map(|n| n.hop_depth).unwrap_or(1);

            // First prefer an eligible non-descendant parent different from current_parent
            // at shallower or equal hop depth (keeps backup failover low-latency & cycle-free).
            let mut backup = eligible
                .iter()
                .map(|(_, cand)| cand)
                .find(|cand| {
                    !excluded.contains(*cand)
                        && current_parent.as_ref() != Some(*cand)
                        && nodes.get(*cand).is_some_and(|n| n.hop_depth <= my_depth)
                })
                .cloned();

            // Second, allow streamer directly as backup if not already primary parent.
            if backup.is_none() && current_parent.as_ref() != Some(&self.streamer_peer_id) {
                backup = Some(self.streamer_peer_id.clone());
            }

            // Third, allow any eligible non-descendant peer different from primary parent.
            if backup.is_none() {
                backup = eligible
                    .iter()
                    .map(|(_, cand)| cand)
                    .find(|cand| {
                        !excluded.contains(*cand) && current_parent.as_ref() != Some(*cand)
                    })
                    .cloned();
            }

            // Final guaranteed cycle-free fallback: streamer root itself.
            let chosen_backup = backup.unwrap_or_else(|| self.streamer_peer_id.clone());
            if let Some(node) = nodes.get_mut(&peer_id) {
                node.backup_parent_id = Some(chosen_backup);
            }
        }

        self.nodes = nodes;
        self.snapshot()
    }

    /// Returns a versioned snapshot of the current relay tree topology.
    #[must_use]
    pub fn snapshot(&self) -> RelayTreeSnapshot {
        RelayTreeSnapshot {
            streamer_peer_id: self.streamer_peer_id.clone(),
            group_id: self.group_id.clone(),
            channel_id: self.channel_id.clone(),
            nodes: self.nodes.values().cloned().collect(),
            generation: self.generation,
        }
    }

    /// Looks up a single peer's computed [`RelayTreeNode`].
    #[must_use]
    pub fn node(&self, peer_id: &PeerId) -> Option<&RelayTreeNode> {
        self.nodes.get(peer_id)
    }

    /// Returns all direct children currently attached to `parent_id`.
    #[must_use]
    pub fn children_of(&self, parent_id: &PeerId) -> Vec<PeerId> {
        self.nodes
            .values()
            .filter(|n| n.parent_peer_id.as_ref() == Some(parent_id))
            .map(|n| n.peer_id.clone())
            .collect()
    }

    /// Returns all transitive descendants underneath `peer_id`.
    #[must_use]
    pub fn descendants_of(&self, peer_id: &PeerId) -> Vec<PeerId> {
        let mut children_map: BTreeMap<PeerId, Vec<PeerId>> = BTreeMap::new();
        for node in self.nodes.values() {
            if let Some(parent) = &node.parent_peer_id {
                children_map
                    .entry(parent.clone())
                    .or_default()
                    .push(node.peer_id.clone());
            }
        }
        let mut set = BTreeSet::new();
        collect_descendants(peer_id, &children_map, &mut set);
        set.into_iter().collect()
    }

    /// Verifies that neither `parent_peer_id` nor `backup_parent_id` links form a cycle.
    #[must_use]
    pub fn has_cycle(&self) -> bool {
        for start in self.nodes.keys() {
            let mut visited = BTreeSet::new();
            let mut cur = start.clone();
            while let Some(node) = self.nodes.get(&cur) {
                if !visited.insert(cur.clone()) {
                    return true;
                }
                match &node.parent_peer_id {
                    Some(p) if p != &self.streamer_peer_id => cur = p.clone(),
                    _ => break,
                }
            }

            // Also verify no node's backup parent lies inside its own subtree.
            if let Some(node) = self.nodes.get(start)
                && let Some(backup) = &node.backup_parent_id
                && (backup == start || self.descendants_of(start).contains(backup))
            {
                return true;
            }
        }
        false
    }
}

fn collect_descendants(
    root: &PeerId,
    children_map: &BTreeMap<PeerId, Vec<PeerId>>,
    out: &mut BTreeSet<PeerId>,
) {
    let mut queue = VecDeque::new();
    queue.push_back(root.clone());
    while let Some(cur) = queue.pop_front() {
        if let Some(children) = children_map.get(&cur) {
            for child in children {
                if out.insert(child.clone()) {
                    queue.push_back(child.clone());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_finite_telemetry_is_sanitized_and_leaf_pinned() {
        let nan_peer = RelayTelemetry {
            peer_id: PeerId("peer-nan".into()),
            upload_mbps: f32::NAN,
            rtt_to_streamer_ms: 10,
            loss_pct: f32::NAN,
            is_relayed: false,
            timestamp_ms: 0,
        };
        assert!(relay_score(&nan_peer).is_finite());
        assert!(is_leaf_pinned(&nan_peer));

        let inf_peer = RelayTelemetry {
            upload_mbps: f32::INFINITY,
            loss_pct: f32::NEG_INFINITY,
            ..nan_peer
        };
        assert!(relay_score(&inf_peer).is_finite());
        assert!(is_leaf_pinned(&inf_peer));
    }
}
