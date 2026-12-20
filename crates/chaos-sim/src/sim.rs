//! In-process 10-node chaos network simulator spawning real `iroh 1.7.0` media endpoints,
//! Loro CRDT / SQLite WAL+FTS5 stores, headless `VoiceEngine`s, and `DualRungEncoder`s.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::SecretKey;
use tokio::sync::mpsc;
use truongchat_audio_engine::VoiceEngine;
use truongchat_media_transport::{
    DEFAULT_GOP_TTL, IrohMediaConfig, IrohMediaTransport, MediaControlMessage, MediaTransport,
    ReceivedMediaEvent, RelayTreeController,
};
use truongchat_protocol::{
    ChannelId, DeviceId, GroupId, PeerId, RelayTreeSnapshot, ShardKey, StreamQualityRung,
    VideoCodec, VoiceConfig,
};
use truongchat_state_crdt::{LocalIdentity, StateStore};
use truongchat_video_engine::{DualRungConfig, DualRungEncoder};

use crate::ChaosSimError;
use crate::faults::{FaultConfig, NodeLinkProfile, PacketImpairmentEngine};

/// Single simulated participant holding real `iroh`, CRDT/SQLite, voice, and video engines.
pub struct SimNode {
    pub idx: usize,
    pub identity: LocalIdentity,
    pub peer_id: PeerId,
    pub media: Option<Arc<IrohMediaTransport>>,
    pub media_rx: Option<mpsc::UnboundedReceiver<ReceivedMediaEvent>>,
    pub state: Arc<StateStore>,
    pub voice: Box<VoiceEngine>,
    pub video_encoder: DualRungEncoder,
    pub link: NodeLinkProfile,
}

impl SimNode {
    /// Returns a cloned handle to the live `iroh` media transport if this node is still alive.
    #[must_use]
    pub fn media_handle(&self) -> Option<Arc<IrohMediaTransport>> {
        self.media.clone()
    }

    /// Takes ownership of this node's incoming [`ReceivedMediaEvent`] channel.
    pub fn take_media_rx(&mut self) -> Option<mpsc::UnboundedReceiver<ReceivedMediaEvent>> {
        self.media_rx.take()
    }
}

/// Metrics returned by a live relay failover measurement.
#[derive(Debug, Clone)]
pub struct FailoverReport {
    pub failed_relay_idx: usize,
    pub child_idx: usize,
    pub backup_parent_idx: usize,
    pub recovery_elapsed: Duration,
    pub pli_sent: bool,
    pub keyframe_gop_id: u32,
}

/// In-process chaos cluster owning up to 10 real `iroh 1.7.0` endpoints and fault injection state.
pub struct ChaosCluster {
    pub nodes: Vec<SimNode>,
    pub impairment: PacketImpairmentEngine,
    peer_to_idx: BTreeMap<PeerId, usize>,
}

impl ChaosCluster {
    /// Spawns a 10-node cluster using 10 real in-process `iroh 1.7.0` endpoints over loopback.
    pub async fn spawn_10_node_cluster(faults: FaultConfig) -> Result<Self, ChaosSimError> {
        if faults.node_profiles.len() != 10 {
            return Err(ChaosSimError::InvalidProfile(format!(
                "expected 10 node profiles, got {}",
                faults.node_profiles.len()
            )));
        }
        Self::spawn_cluster(faults).await
    }

    /// Spawns `faults.node_profiles.len()` real in-process `iroh 1.7.0` endpoints with local
    /// CRDT/SQLite WAL+FTS5 stores, headless `VoiceEngine`, and `DualRungEncoder`.
    pub async fn spawn_cluster(faults: FaultConfig) -> Result<Self, ChaosSimError> {
        let count = faults.node_profiles.len();
        if count == 0 {
            return Err(ChaosSimError::InvalidProfile(
                "cluster must contain at least one node".into(),
            ));
        }

        let mut nodes = Vec::with_capacity(count);
        let mut peer_to_idx = BTreeMap::new();

        for idx in 0..count {
            let mut key_bytes = [0u8; 32];
            key_bytes[0] = (idx as u8).wrapping_add(1);
            key_bytes[1..9].copy_from_slice(&faults.seed.to_le_bytes());
            let secret_key = SecretKey::from_bytes(&key_bytes);

            let media = IrohMediaTransport::start(
                secret_key,
                IrohMediaConfig {
                    use_relays: false,
                    gop_ttl: DEFAULT_GOP_TTL,
                },
            )
            .await?;
            let media_rx = media.take_event_rx();
            let peer_id = media.peer_id();

            let identity = LocalIdentity::generate(DeviceId::generate());
            let state = Arc::new(StateStore::open_in_memory(identity.peer_id())?);

            let voice = create_headless_voice_boxed((idx as u32) + 1)?;

            let video_encoder = DualRungEncoder::with_gop_frames(
                DualRungConfig {
                    primary_width: 3840,
                    primary_height: 2160,
                    primary_bitrate_kbps: 24_000,
                    fallback_width: 1920,
                    fallback_height: 1080,
                    fallback_bitrate_kbps: 6_000,
                    target_fps: 60,
                    codec: VideoCodec::Hevc,
                },
                60,
            );

            peer_to_idx.insert(peer_id.clone(), idx);
            nodes.push(SimNode {
                idx,
                identity,
                peer_id,
                media: Some(Arc::new(media)),
                media_rx,
                state,
                voice,
                video_encoder,
                link: faults.node_profiles[idx].clone(),
            });
        }

        Ok(Self {
            nodes,
            impairment: PacketImpairmentEngine::new(faults),
            peer_to_idx,
        })
    }

    /// Returns the number of nodes in the cluster.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Returns `true` if the cluster has no nodes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Returns the `iroh` media [`PeerId`] for node `idx`.
    #[must_use]
    pub fn media_peer_id(&self, idx: usize) -> PeerId {
        self.nodes[idx].peer_id.clone()
    }

    /// Looks up a node index by its `iroh` media [`PeerId`].
    #[must_use]
    pub fn idx_for_media_peer(&self, peer_id: &PeerId) -> Option<usize> {
        self.peer_to_idx.get(peer_id).copied()
    }

    /// Builds a `k = 2` [`RelayTreeController`] rooted at `streamer_idx` from the cluster's
    /// fault-injected [`NodeLinkProfile`] telemetry.
    #[must_use]
    pub fn build_relay_tree(
        &self,
        streamer_idx: usize,
        group_id: GroupId,
        channel_id: ChannelId,
        timestamp_ms: u64,
    ) -> (RelayTreeController, RelayTreeSnapshot) {
        let streamer = self.nodes[streamer_idx].peer_id.clone();
        let mut tree = RelayTreeController::new(streamer, group_id, channel_id);
        let mut snap = tree.snapshot();
        for node in &self.nodes {
            if node.idx == streamer_idx || self.impairment.config.is_killed(node.idx) {
                continue;
            }
            snap = tree.add_viewer(
                node.link
                    .to_relay_telemetry(node.peer_id.clone(), timestamp_ms),
            );
        }
        (tree, snap)
    }

    /// Opens a real bidirectional `/truongchat/media/1` QUIC connection from `from_idx` to `to_idx`.
    pub async fn connect_edge(&self, from_idx: usize, to_idx: usize) -> Result<(), ChaosSimError> {
        if self.impairment.config.is_partitioned(from_idx, to_idx) {
            return Err(ChaosSimError::AssertionFailed(format!(
                "refusing to connect partitioned/killed edge {from_idx} -> {to_idx}"
            )));
        }
        let from = self.nodes[from_idx]
            .media
            .as_ref()
            .ok_or_else(|| ChaosSimError::AssertionFailed(format!("node {from_idx} is dead")))?;
        let to = self.nodes[to_idx]
            .media
            .as_ref()
            .ok_or_else(|| ChaosSimError::AssertionFailed(format!("node {to_idx} is dead")))?;
        from.connect_peer(to.endpoint_addr()).await?;
        Ok(())
    }

    /// Connects all primary parent->child edges and optionally pre-warms every node's
    /// `backup_parent_id` edge over real `iroh 1.7.0` endpoints.
    pub async fn connect_tree_edges(
        &self,
        snapshot: &RelayTreeSnapshot,
        prewarm_backups: bool,
    ) -> Result<(), ChaosSimError> {
        for node in &snapshot.nodes {
            let Some(child_idx) = self.idx_for_media_peer(&node.peer_id) else {
                continue;
            };
            if let Some(parent_id) = &node.parent_peer_id
                && let Some(parent_idx) = self.idx_for_media_peer(parent_id)
            {
                self.connect_edge(parent_idx, child_idx).await?;
            }
            if prewarm_backups
                && let Some(backup_id) = &node.backup_parent_id
                && let Some(backup_idx) = self.idx_for_media_peer(backup_id)
            {
                self.connect_edge(child_idx, backup_idx).await?;
                self.connect_edge(backup_idx, child_idx).await?;
            }
        }
        Ok(())
    }

    /// Abruptly kills node `idx`'s live `iroh` endpoint and marks it killed in `FaultConfig`.
    pub async fn kill_node_abruptly(&mut self, idx: usize) -> Result<(), ChaosSimError> {
        self.impairment.config.kill_node(idx);
        let node = self
            .nodes
            .get_mut(idx)
            .ok_or_else(|| ChaosSimError::InvalidProfile(format!("invalid node idx {idx}")))?;
        node.voice.stop();
        if let Some(media) = node.media.take() {
            let _ = media.shutdown().await;
        }
        node.media_rx = None;
        Ok(())
    }

    /// Performs a bidirectional 1-RTT Loro `VersionVector` anti-entropy sync of `group_id`
    /// between `a_idx` and `b_idx` (no-op if partitioned or either node is killed).
    pub fn sync_group_1rtt(
        &self,
        a_idx: usize,
        b_idx: usize,
        group_id: &GroupId,
    ) -> Result<bool, ChaosSimError> {
        if self.impairment.config.is_partitioned(a_idx, b_idx) {
            return Ok(false);
        }
        let store_a = &self.nodes[a_idx].state;
        let store_b = &self.nodes[b_idx].state;

        let vv_a = store_a
            .group_doc(group_id)?
            .map(|d| d.export_version_vector())
            .unwrap_or_default();
        let vv_b = store_b
            .group_doc(group_id)?
            .map(|d| d.export_version_vector())
            .unwrap_or_default();

        if let Some(doc_a) = store_a.group_doc(group_id)? {
            let delta_for_b = doc_a.export_delta_since(&vv_b)?;
            if !delta_for_b.is_empty() {
                store_b.import_group_delta(group_id, &delta_for_b)?;
            }
        }
        if let Some(doc_b) = store_b.group_doc(group_id)? {
            let delta_for_a = doc_b.export_delta_since(&vv_a)?;
            if !delta_for_a.is_empty() {
                store_a.import_group_delta(group_id, &delta_for_a)?;
            }
        }
        Ok(true)
    }

    /// Performs a bidirectional 1-RTT Loro `VersionVector` anti-entropy sync of `shard_key`
    /// between `a_idx` and `b_idx` (no-op if partitioned or either node is killed).
    pub fn sync_shard_1rtt(
        &self,
        a_idx: usize,
        b_idx: usize,
        shard_key: &ShardKey,
    ) -> Result<bool, ChaosSimError> {
        if self.impairment.config.is_partitioned(a_idx, b_idx) {
            return Ok(false);
        }
        let store_a = &self.nodes[a_idx].state;
        let store_b = &self.nodes[b_idx].state;

        let vv_a = store_a.export_shard_vv(shard_key)?;
        let vv_b = store_b.export_shard_vv(shard_key)?;

        let delta_for_b = store_a.export_shard_delta_since(shard_key, &vv_b)?;
        let delta_for_a = store_b.export_shard_delta_since(shard_key, &vv_a)?;

        if !delta_for_b.is_empty() {
            store_b.apply_remote_shard_delta(shard_key, &delta_for_b)?;
        }
        if !delta_for_a.is_empty() {
            store_a.apply_remote_shard_delta(shard_key, &delta_for_a)?;
        }
        Ok(true)
    }

    /// Heals all partitions and runs 1-RTT anti-entropy ring gossip passes across alive nodes
    /// until group metadata and every shard in `shard_keys` converge cleanly.
    pub fn heal_and_converge(
        &mut self,
        group_id: &GroupId,
        shard_keys: &[ShardKey],
    ) -> Result<usize, ChaosSimError> {
        self.impairment.config.heal_all_partitions();
        let alive: Vec<usize> = (0..self.nodes.len())
            .filter(|&i| !self.impairment.config.is_killed(i))
            .collect();
        if alive.len() < 2 {
            return Ok(0);
        }

        let mut rounds = 0usize;
        for _ in 0..2 {
            rounds += 1;
            for pair_idx in 0..alive.len() {
                let a = alive[pair_idx];
                let b = alive[(pair_idx + 1) % alive.len()];
                self.sync_group_1rtt(a, b, group_id)?;
                for shard_key in shard_keys {
                    self.sync_shard_1rtt(a, b, shard_key)?;
                }
            }
        }
        Ok(rounds)
    }

    /// Runs a real sub-second failover sequence: sends a PLI request from `child_idx` to
    /// `backup_parent_idx`, forwards upstream to `streamer_idx` if needed, triggers
    /// `force_keyframe()`, transmits the fresh keyframe down over live `iroh` streams, and
    /// measures total wall-clock recovery time from `kill_started_at`.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_live_failover(
        &mut self,
        kill_started_at: Instant,
        streamer_idx: usize,
        failed_relay_idx: usize,
        child_idx: usize,
        backup_parent_idx: usize,
        child_rx: &mut mpsc::UnboundedReceiver<ReceivedMediaEvent>,
        backup_rx: Option<&mut mpsc::UnboundedReceiver<ReceivedMediaEvent>>,
        streamer_rx: &mut mpsc::UnboundedReceiver<ReceivedMediaEvent>,
        last_seen_gop: u32,
    ) -> Result<FailoverReport, ChaosSimError> {
        let child_media = self.nodes[child_idx]
            .media
            .clone()
            .ok_or_else(|| ChaosSimError::AssertionFailed("child node is dead".into()))?;
        let backup_peer = self.media_peer_id(backup_parent_idx);
        let streamer_peer = self.media_peer_id(streamer_idx);

        // Step 1: Child sends Priority 1 PLI request upstream to promoted backup parent.
        let pli = MediaControlMessage::PliKeyframeRequest {
            gop_id: last_seen_gop,
            rung: StreamQualityRung::Primary4k60,
            requester: child_media.peer_id(),
        };
        child_media.send_control_message(&backup_peer, &pli).await?;

        // Step 2: If backup is an intermediate Level-1 relay, wait for PLI and forward to streamer.
        let mut backup_rx_slot = backup_rx;
        if backup_parent_idx != streamer_idx {
            let brx = backup_rx_slot.as_deref_mut().ok_or_else(|| {
                ChaosSimError::AssertionFailed("backup relay receiver required".into())
            })?;
            let backup_media = self.nodes[backup_parent_idx]
                .media
                .clone()
                .ok_or_else(|| ChaosSimError::AssertionFailed("backup relay is dead".into()))?;

            let pli_msg = wait_for_pli(brx, Duration::from_millis(400)).await?;
            backup_media
                .send_control_message(&streamer_peer, &pli_msg)
                .await?;
        }

        // Step 3: Streamer receives PLI, forces a fresh keyframe, and transmits it down the tree.
        let _ = wait_for_pli(streamer_rx, Duration::from_millis(400)).await?;
        self.nodes[streamer_idx].video_encoder.force_keyframe();
        let (fresh_key, _) = self.nodes[streamer_idx]
            .video_encoder
            .encode_pair(33_333, b"failover-pli");
        let fresh_gop_id = fresh_key.gop_id;

        let streamer_media = self.nodes[streamer_idx]
            .media
            .clone()
            .ok_or_else(|| ChaosSimError::AssertionFailed("streamer node is dead".into()))?;
        if backup_parent_idx == streamer_idx {
            let child_peer = self.media_peer_id(child_idx);
            streamer_media
                .send_video_frame(&child_peer, &fresh_key)
                .await?;
        } else {
            streamer_media
                .send_video_frame(&backup_peer, &fresh_key)
                .await?;
            // Actually receive the fresh keyframe on the backup relay over QUIC and forward to child.
            let brx = backup_rx_slot.ok_or_else(|| {
                ChaosSimError::AssertionFailed("backup relay receiver required".into())
            })?;
            let received_at_backup =
                wait_for_keyframe(brx, fresh_gop_id, Duration::from_millis(400)).await?;
            let backup_media = self.nodes[backup_parent_idx]
                .media
                .clone()
                .ok_or_else(|| ChaosSimError::AssertionFailed("backup relay is dead".into()))?;
            let child_peer = self.media_peer_id(child_idx);
            backup_media
                .send_video_frame(&child_peer, &received_at_backup)
                .await?;
        }

        // Step 4: Child receives the fresh keyframe and records real wall-clock recovery time.
        let received_key =
            wait_for_keyframe(child_rx, fresh_gop_id, Duration::from_millis(600)).await?;

        Ok(FailoverReport {
            failed_relay_idx,
            child_idx,
            backup_parent_idx,
            recovery_elapsed: kill_started_at.elapsed(),
            pli_sent: true,
            keyframe_gop_id: received_key.gop_id,
        })
    }

    /// Gracefully shuts down all live `iroh 1.7.0` endpoints and voice engines.
    pub async fn shutdown_all(&mut self) -> Result<(), ChaosSimError> {
        for node in &mut self.nodes {
            node.voice.stop();
            if let Some(media) = node.media.take() {
                let _ = media.shutdown().await;
            }
            node.media_rx = None;
        }
        Ok(())
    }
}

async fn wait_for_keyframe(
    rx: &mut mpsc::UnboundedReceiver<ReceivedMediaEvent>,
    min_gop_id: u32,
    timeout: Duration,
) -> Result<truongchat_protocol::EncodedVideoFrame, ChaosSimError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let ev = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .map_err(|_| {
                ChaosSimError::AssertionFailed(format!(
                    "timed out waiting for keyframe >= GoP {min_gop_id}"
                ))
            })?
            .ok_or_else(|| {
                ChaosSimError::AssertionFailed(
                    "media event channel closed waiting for keyframe".into(),
                )
            })?;
        if let ReceivedMediaEvent::VideoFrame { frame, .. } = ev
            && frame.is_keyframe
            && frame.gop_id >= min_gop_id
        {
            return Ok(frame);
        }
    }
}

async fn wait_for_pli(
    rx: &mut mpsc::UnboundedReceiver<ReceivedMediaEvent>,
    timeout: Duration,
) -> Result<MediaControlMessage, ChaosSimError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let ev = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .map_err(|_| {
                ChaosSimError::AssertionFailed("timed out waiting for PLI message".into())
            })?
            .ok_or_else(|| {
                ChaosSimError::AssertionFailed("media event channel closed waiting for PLI".into())
            })?;
        if let ReceivedMediaEvent::ControlMessage { message, .. } = ev
            && matches!(message, MediaControlMessage::PliKeyframeRequest { .. })
        {
            return Ok(message);
        }
    }
}

/// Allocates a headless `VoiceEngine` on an 8 MiB worker thread stack and returns it boxed,
/// keeping async `#[tokio::test]` futures well below the default 2 MiB debug stack limit.
fn create_headless_voice_boxed(local_ssrc: u32) -> Result<Box<VoiceEngine>, ChaosSimError> {
    std::thread::Builder::new()
        .name(format!("chaos-voice-init-{local_ssrc}"))
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let mut voice = Box::new(VoiceEngine::new(VoiceConfig::default(), local_ssrc, 1)?);
            voice.start_headless();
            Ok::<Box<VoiceEngine>, ChaosSimError>(voice)
        })?
        .join()
        .map_err(|_| ChaosSimError::AssertionFailed("voice engine init thread panicked".into()))?
}
