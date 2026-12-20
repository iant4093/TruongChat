//! Phase 3 4K60 screen-share session, `RelayTreeController`, hardware codec negotiation,
//! `DualRungEncoder` + `FramePacer` pipeline, authenticated loopback WebSocket `TCV1`
//! frame broadcasting, and OS wake-lock ownership.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use truongchat_media_transport::{
    IrohMediaTransport, MAX_BRANCH_FACTOR, MediaEpochCipher, PeerAccessControl, RelayTreeController,
};
use truongchat_protocol::{
    CaptureSourceInfo, ChannelId, DaemonEvent, EncodedVideoFrame, GroupId, PeerId, RelayTelemetry,
    RelayTreeSnapshot, ScreenShareConfig, StreamQualityRung, StreamStatsSnapshot, VideoCodec,
    ViewerCodecCapabilities,
};
use truongchat_state_crdt::now_ms;
use truongchat_video_engine::{
    DualRungConfig, DualRungEncoder, FramePacer, SyntheticCaptureSource, enumerate_capture_sources,
    negotiate_codec, to_loopback_ws_bytes,
};

use crate::loopback_ws::LoopbackWsHandle;
use crate::power::DaemonWakeLock;

struct ShareSharedState {
    config: ScreenShareConfig,
    sender_caps: ViewerCodecCapabilities,
    viewer_caps: BTreeMap<PeerId, ViewerCodecCapabilities>,
    negotiated_codec: VideoCodec,
    codec_reconfigure: Option<VideoCodec>,
    force_keyframe: bool,
    local_watching: bool,
    relay_tree: RelayTreeController,
    stats: StreamStatsSnapshot,
}

struct ActiveShareSession {
    shared: Arc<Mutex<ShareSharedState>>,
    stop_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
    _wake_lock: DaemonWakeLock,
}

struct ViewerWatchSession {
    local_peer_id: PeerId,
    group_id: GroupId,
    channel_id: ChannelId,
    streamer_peer_id: PeerId,
    downstream_children: BTreeMap<PeerId, ViewerCodecCapabilities>,
    relay_tree: RelayTreeController,
    stats: StreamStatsSnapshot,
}

/// Manages active screen-share broadcasting, stream-watching state, and defense-in-depth
/// `/truongchat/media/1` security (`PeerAccessControl` + `MediaEpochCipher`) for a daemon backend.
pub struct VideoSessionManager {
    active_share: Mutex<Option<ActiveShareSession>>,
    viewer_watch: Mutex<Option<ViewerWatchSession>>,
    access_control: Arc<PeerAccessControl>,
    media_cipher: Arc<MediaEpochCipher>,
    media_transport: Arc<Mutex<Option<Arc<IrohMediaTransport>>>>,
    loopback_ws_handle: Mutex<Option<LoopbackWsHandle>>,
    security_group: Mutex<Option<GroupId>>,
}

impl Default for VideoSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoSessionManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_share: Mutex::new(None),
            viewer_watch: Mutex::new(None),
            // Fail-closed: strict allowlist and mandatory AEAD media encryption by default.
            access_control: Arc::new(PeerAccessControl::strict()),
            media_cipher: Arc::new(MediaEpochCipher::new(true)),
            media_transport: Arc::new(Mutex::new(None)),
            loopback_ws_handle: Mutex::new(None),
            security_group: Mutex::new(None),
        }
    }

    /// Registers the local authenticated [`LoopbackWsHandle`] so decrypted remote video frames
    /// arriving on `/truongchat/media/1` can be pushed straight to WebCodecs as `TCV1` packets.
    pub fn set_loopback_ws_handle(&self, handle: LoopbackWsHandle) {
        *self.loopback_ws_handle.lock() = Some(handle);
    }

    /// Returns the shared fail-closed [`PeerAccessControl`] gating `/truongchat/media/1`.
    #[must_use]
    pub fn access_control(&self) -> Arc<PeerAccessControl> {
        Arc::clone(&self.access_control)
    }

    /// Returns the shared [`MediaEpochCipher`] enforcing ChaCha20-Poly1305 AEAD on media frames.
    #[must_use]
    pub fn media_cipher(&self) -> Arc<MediaEpochCipher> {
        Arc::clone(&self.media_cipher)
    }

    /// Attaches a live [`IrohMediaTransport`] so peer revocations immediately terminate its
    /// cached QUIC connection and reset any active outbound GoP streams.
    pub fn attach_media_transport(&self, transport: Arc<IrohMediaTransport>) {
        transport.enable_strict_allowlist();
        transport.set_require_encryption(true);
        *self.media_transport.lock() = Some(transport);
    }

    /// Returns a cloned handle to the attached [`IrohMediaTransport`], if wired.
    #[must_use]
    pub fn media_transport(&self) -> Option<Arc<IrohMediaTransport>> {
        self.media_transport.lock().clone()
    }

    /// Detaches and returns the attached [`IrohMediaTransport`], if any.
    pub fn detach_media_transport(&self) -> Option<Arc<IrohMediaTransport>> {
        self.media_transport.lock().take()
    }

    /// Atomically syncs the media allowlist and epoch AEAD cipher with `group_id`'s active
    /// non-revoked members and current epoch key.
    pub fn sync_group_media_security<I>(
        &self,
        group_id: &GroupId,
        epoch_id: u32,
        epoch_key: [u8; 32],
        allowed_peers: I,
    ) where
        I: IntoIterator<Item = PeerId>,
    {
        self.access_control.set_enforced(true);
        self.access_control.replace_allowed(allowed_peers);
        self.media_cipher.set_require_encryption(true);
        self.media_cipher.rotate_to_epoch(epoch_id, epoch_key);
        *self.security_group.lock() = Some(group_id.clone());
    }

    /// Rotates the media AEAD cipher strictly to `new_epoch_id`, zeroizing all prior epoch keys
    /// so kicked/revoked members lose media decrypt/inject capability immediately.
    pub fn rotate_media_epoch(&self, new_epoch_id: u32, new_key: [u8; 32]) {
        self.media_cipher.rotate_to_epoch(new_epoch_id, new_key);
    }

    /// Immediately revokes `peer_id` from the media allowlist, drops them from any active share's
    /// relay tree / viewer map (clearing local watch if they were the streamer), and closes any
    /// active QUIC media connection / GoP stream on an attached [`IrohMediaTransport`].
    pub async fn revoke_media_peer(&self, peer_id: &PeerId) {
        self.access_control.revoke_peer(peer_id);
        if let Some(share) = self.active_share.lock().as_ref() {
            let mut st = share.shared.lock();
            st.viewer_caps.remove(peer_id);
            let (_actions, _snap) = st.relay_tree.remove_viewer(peer_id);
        }
        if let Some(watch) = self.viewer_watch.lock().as_mut()
            && watch.downstream_children.remove(peer_id).is_some()
        {
            let (_actions, _snap) = watch.relay_tree.remove_viewer(peer_id);
        }
        self.clear_viewer_watch_for_streamer(peer_id);
        let transport = self.media_transport.lock().clone();
        if let Some(t) = transport {
            t.revoke_peer(peer_id).await;
        }
    }

    /// Immediately revokes `peer_id` from the media allowlist, emits an updated
    /// [`DaemonEvent::RelayTreeUpdated`] if they were watching the active share or relaying
    /// underneath this node, clears local watch if they were the streamer, and closes their QUIC
    /// media connection.
    pub async fn revoke_media_peer_with_events(
        &self,
        peer_id: &PeerId,
        events: &broadcast::Sender<DaemonEvent>,
    ) {
        self.access_control.revoke_peer(peer_id);
        let mut updated_tree = self.active_share.lock().as_ref().and_then(|share| {
            let mut st = share.shared.lock();
            let had_viewer =
                st.viewer_caps.remove(peer_id).is_some() || st.relay_tree.node(peer_id).is_some();
            if had_viewer {
                let (_actions, snap) = st.relay_tree.remove_viewer(peer_id);
                Some(snap)
            } else {
                None
            }
        });
        if updated_tree.is_none()
            && let Some(watch) = self.viewer_watch.lock().as_mut()
            && watch.downstream_children.remove(peer_id).is_some()
        {
            let (_actions, snap) = watch.relay_tree.remove_viewer(peer_id);
            updated_tree = Some(snap);
        }
        if let Some(tree) = updated_tree {
            let _ = events.send(DaemonEvent::RelayTreeUpdated(tree));
        }
        self.clear_viewer_watch_for_streamer(peer_id);
        let transport = self.media_transport.lock().clone();
        if let Some(t) = transport {
            t.revoke_peer(peer_id).await;
        }
    }

    /// Clears any active remote viewer watch session.
    pub fn clear_viewer_watch(&self) {
        let _ = self.viewer_watch.lock().take();
    }

    /// Clears the local remote viewer watch session if it targets `streamer_peer_id`.
    pub fn clear_viewer_watch_for_streamer(&self, streamer_peer_id: &PeerId) {
        let mut guard = self.viewer_watch.lock();
        if guard
            .as_ref()
            .is_some_and(|w| &w.streamer_peer_id == streamer_peer_id)
        {
            guard.take();
        }
    }

    /// Clears the local remote viewer watch session if it belongs to `group_id`.
    pub fn clear_viewer_watch_for_group(&self, group_id: &GroupId) {
        let mut guard = self.viewer_watch.lock();
        if guard.as_ref().is_some_and(|w| &w.group_id == group_id) {
            guard.take();
        }
    }

    /// Clears the local remote viewer watch session if it belongs to `(group_id, channel_id)`.
    pub fn clear_viewer_watch_for_channel(&self, group_id: &GroupId, channel_id: &ChannelId) {
        let mut guard = self.viewer_watch.lock();
        if guard
            .as_ref()
            .is_some_and(|w| &w.group_id == group_id && &w.channel_id == channel_id)
        {
            guard.take();
        }
    }

    /// Returns `true` if `peer_id` is currently registered as a remote viewer on the active share
    /// OR as a subscribed downstream relay child of this node's active watch session.
    #[must_use]
    pub fn is_active_remote_viewer(&self, peer_id: &PeerId) -> bool {
        if self
            .active_share
            .lock()
            .as_ref()
            .is_some_and(|share| share.shared.lock().viewer_caps.contains_key(peer_id))
        {
            return true;
        }
        self.viewer_watch
            .lock()
            .as_ref()
            .is_some_and(|watch| watch.downstream_children.contains_key(peer_id))
    }

    /// Returns the `GroupId` currently bound to the media security handles, if any.
    #[must_use]
    pub fn security_group(&self) -> Option<GroupId> {
        self.security_group.lock().clone()
    }

    /// Clears the media allowlist and zeroizes all installed epoch keys (e.g. on leaving voice).
    pub fn clear_media_security(&self) {
        self.access_control.replace_allowed(std::iter::empty());
        self.media_cipher.clear_all_keys();
        *self.security_group.lock() = None;
    }

    /// Safely enumerates OS displays, windows, and apps without panicking when Screen Recording
    /// permission has not yet been granted (e.g. macOS TCC preflight).
    #[must_use]
    pub fn list_capture_sources() -> Vec<CaptureSourceInfo> {
        match std::panic::catch_unwind(enumerate_capture_sources) {
            Ok(sources) => sources,
            Err(_) => {
                tracing::warn!("capture source enumeration panicked; returning empty list");
                Vec::new()
            }
        }
    }

    /// Returns `true` when this node is actively sharing its screen.
    #[must_use]
    pub fn is_sharing(&self) -> bool {
        self.active_share.lock().is_some()
    }

    /// Starts a Phase 3 dual-rung screen share session with `RelayTreeController`,
    /// `DualRungEncoder`, `FramePacer`, `LoopbackWsHandle` (`TCV1`), and `DaemonWakeLock`.
    pub fn start_share(
        &self,
        streamer_peer_id: PeerId,
        group_id: GroupId,
        channel_id: ChannelId,
        config: ScreenShareConfig,
        ws_handle: Option<LoopbackWsHandle>,
        events: broadcast::Sender<DaemonEvent>,
    ) -> (RelayTreeSnapshot, StreamStatsSnapshot) {
        // Tear down any existing share or watch session cleanly first.
        self.stop_share();

        let sender_caps = default_sender_caps();
        let negotiated = negotiate_codec(config.preferred_codec, &sender_caps, &[]);
        let mut dual_cfg = DualRungConfig::from_share_config(&config);
        dual_cfg.codec = negotiated;

        let relay_tree = RelayTreeController::new(streamer_peer_id, group_id, channel_id);
        let initial_tree = relay_tree.snapshot();

        let initial_stats = StreamStatsSnapshot {
            codec: negotiated,
            width: dual_cfg.primary_width,
            height: dual_cfg.primary_height,
            fps: f32::from(dual_cfg.target_fps),
            bitrate_kbps: dual_cfg.primary_bitrate_kbps,
            hop_depth: 0,
            rtt_ms: 0,
            packet_loss_pct: 0.0,
            jitter_ms: 0.0,
            dropped_gops: 0,
            active_rung: StreamQualityRung::Primary4k60,
            decoder_backend: "hardware-encoder".to_owned(),
        };

        let shared = Arc::new(Mutex::new(ShareSharedState {
            config,
            sender_caps,
            viewer_caps: BTreeMap::new(),
            negotiated_codec: negotiated,
            codec_reconfigure: None,
            force_keyframe: true,
            local_watching: false,
            relay_tree,
            stats: initial_stats.clone(),
        }));

        let (stop_tx, stop_rx) = watch::channel(false);
        let task_shared = Arc::clone(&shared);
        let task_events = events.clone();
        let task_transport = Arc::clone(&self.media_transport);
        let task = tokio::spawn(run_encode_and_pace_loop(
            dual_cfg,
            task_shared,
            ws_handle,
            task_transport,
            task_events,
            stop_rx,
        ));

        let wake_lock = DaemonWakeLock::acquire("Screen sharing is active");
        *self.active_share.lock() = Some(ActiveShareSession {
            shared,
            stop_tx,
            task,
            _wake_lock: wake_lock,
        });

        let _ = events.send(DaemonEvent::RelayTreeUpdated(initial_tree.clone()));
        let _ = events.send(DaemonEvent::StreamStatsUpdated(initial_stats.clone()));
        (initial_tree, initial_stats)
    }

    /// Stops any active screen share session, halting the pacer/encoder task and releasing
    /// the OS wake lock.
    pub fn stop_share(&self) {
        if let Some(session) = self.active_share.lock().take() {
            let _ = session.stop_tx.send(true);
            session.task.abort();
            drop(session._wake_lock);
        }
    }

    /// Registers the local peer as watching `streamer_peer_id`'s stream with `capabilities`,
    /// recomputes negotiated codec & `RelayTreeSnapshot`, enables loopback WS `TCV1` frame
    /// delivery when watching a local stream, and emits `RelayTreeUpdated` + `StreamStatsUpdated`.
    pub fn watch_stream(
        &self,
        local_peer_id: PeerId,
        group_id: GroupId,
        channel_id: ChannelId,
        streamer_peer_id: PeerId,
        capabilities: ViewerCodecCapabilities,
        events: &broadcast::Sender<DaemonEvent>,
    ) -> (RelayTreeSnapshot, StreamStatsSnapshot) {
        if let Some(share) = self.active_share.lock().as_ref() {
            let (tree_snap, stats_snap) = {
                let mut st = share.shared.lock();
                st.local_watching = true;
                st.force_keyframe = true;
                st.viewer_caps
                    .insert(local_peer_id.clone(), capabilities.clone());

                let caps_list: Vec<ViewerCodecCapabilities> =
                    st.viewer_caps.values().cloned().collect();
                let next_codec =
                    negotiate_codec(st.config.preferred_codec, &st.sender_caps, &caps_list);
                if next_codec != st.negotiated_codec {
                    st.negotiated_codec = next_codec;
                    st.codec_reconfigure = Some(next_codec);
                    st.stats.codec = next_codec;
                }

                // Register viewer in the k=2 relay tree if distinct from root streamer;
                // otherwise recompute/snapshot root topology.
                let tree_snap = if local_peer_id != *st.relay_tree.streamer_peer_id() {
                    st.relay_tree.add_viewer(RelayTelemetry {
                        peer_id: local_peer_id.clone(),
                        upload_mbps: 60.0,
                        rtt_to_streamer_ms: 12,
                        loss_pct: 0.0,
                        is_relayed: false,
                        timestamp_ms: now_ms(),
                    })
                } else {
                    st.relay_tree.snapshot()
                };

                if let Some((hop_depth, active_rung)) = st
                    .relay_tree
                    .node(&local_peer_id)
                    .map(|n| (n.hop_depth, n.active_rung))
                {
                    st.stats.hop_depth = hop_depth;
                    st.stats.active_rung = active_rung;
                }
                (tree_snap, st.stats.clone())
            };

            let _ = events.send(DaemonEvent::RelayTreeUpdated(tree_snap.clone()));
            let _ = events.send(DaemonEvent::StreamStatsUpdated(stats_snap.clone()));
            return (tree_snap, stats_snap);
        }

        // Viewer-only watch session targeting a remote streamer.
        let sender_caps = default_sender_caps();
        let preferred = if capabilities.supports_av1_hw {
            VideoCodec::Av1
        } else if capabilities.supports_hevc_hw {
            VideoCodec::Hevc
        } else {
            VideoCodec::H264
        };
        let negotiated =
            negotiate_codec(preferred, &sender_caps, std::slice::from_ref(&capabilities));

        let mut relay_tree = RelayTreeController::new(
            streamer_peer_id.clone(),
            group_id.clone(),
            channel_id.clone(),
        );
        let tree_snap = relay_tree.add_viewer(RelayTelemetry {
            peer_id: local_peer_id.clone(),
            upload_mbps: 60.0,
            rtt_to_streamer_ms: 15,
            loss_pct: 0.0,
            is_relayed: false,
            timestamp_ms: now_ms(),
        });
        let hop_depth = relay_tree
            .node(&local_peer_id)
            .map(|n| n.hop_depth)
            .unwrap_or(1);
        let active_rung = relay_tree
            .node(&local_peer_id)
            .map(|n| n.active_rung)
            .unwrap_or(StreamQualityRung::Primary4k60);

        let stats = StreamStatsSnapshot {
            codec: negotiated,
            width: capabilities.max_width.min(3840) as u16,
            height: capabilities.max_height.min(2160) as u16,
            fps: 60.0,
            bitrate_kbps: 18_000,
            hop_depth,
            rtt_ms: 15,
            packet_loss_pct: 0.0,
            jitter_ms: 1.5,
            dropped_gops: 0,
            active_rung,
            decoder_backend: "webcodecs-pending".to_owned(),
        };

        *self.viewer_watch.lock() = Some(ViewerWatchSession {
            local_peer_id,
            group_id,
            channel_id,
            streamer_peer_id,
            downstream_children: BTreeMap::new(),
            relay_tree,
            stats: stats.clone(),
        });

        let _ = events.send(DaemonEvent::RelayTreeUpdated(tree_snap.clone()));
        let _ = events.send(DaemonEvent::StreamStatsUpdated(stats.clone()));
        (tree_snap, stats)
    }

    /// Unregisters the local viewer from the active stream without stopping an active outbound
    /// screen share.
    pub fn stop_watching(&self, local_peer_id: &PeerId, events: &broadcast::Sender<DaemonEvent>) {
        if let Some(share) = self.active_share.lock().as_ref() {
            let (tree_snap, stats_snap) = {
                let mut st = share.shared.lock();
                st.local_watching = false;
                st.viewer_caps.remove(local_peer_id);

                let caps_list: Vec<ViewerCodecCapabilities> =
                    st.viewer_caps.values().cloned().collect();
                let next_codec =
                    negotiate_codec(st.config.preferred_codec, &st.sender_caps, &caps_list);
                if next_codec != st.negotiated_codec {
                    st.negotiated_codec = next_codec;
                    st.codec_reconfigure = Some(next_codec);
                    st.stats.codec = next_codec;
                }

                let tree_snap = if local_peer_id != st.relay_tree.streamer_peer_id() {
                    let (_actions, snap) = st.relay_tree.remove_viewer(local_peer_id);
                    snap
                } else {
                    st.relay_tree.snapshot()
                };
                (tree_snap, st.stats.clone())
            };
            let _ = events.send(DaemonEvent::RelayTreeUpdated(tree_snap));
            let _ = events.send(DaemonEvent::StreamStatsUpdated(stats_snap));
        }

        let _ = self.viewer_watch.lock().take();
    }

    /// Returns the live [`StreamStatsSnapshot`] if sharing or watching a stream.
    #[must_use]
    pub fn current_stats(&self) -> Option<StreamStatsSnapshot> {
        if let Some(share) = self.active_share.lock().as_ref() {
            return Some(share.shared.lock().stats.clone());
        }
        self.viewer_watch.lock().as_ref().map(|w| w.stats.clone())
    }

    /// Returns `true` if this node is actively watching a remote stream from `streamer`.
    #[must_use]
    pub fn is_watching_streamer(&self, streamer: &PeerId) -> bool {
        self.viewer_watch
            .lock()
            .as_ref()
            .is_some_and(|w| &w.streamer_peer_id == streamer)
    }

    /// Registers a remote viewer subscribed over `/truongchat/media/1` into the active share's
    /// `RelayTreeController`, or (when this node is acting as a Level-1 relay watching an upstream
    /// streamer) registers them as a downstream child bounded by `k = MAX_BRANCH_FACTOR`.
    pub fn register_remote_viewer(
        &self,
        viewer_peer_id: PeerId,
        capabilities: ViewerCodecCapabilities,
        events: &broadcast::Sender<DaemonEvent>,
    ) -> Option<RelayTreeSnapshot> {
        self.register_remote_viewer_with_relay_pli(viewer_peer_id, capabilities, events)
            .0
    }

    /// Same as [`Self::register_remote_viewer`], also returning `Some(upstream_streamer_peer_id)`
    /// when a downstream Level-2 child attached to a Level-1 relay watch session so the caller
    /// can immediately send a `PliKeyframeRequest` upstream for fast start.
    pub fn register_remote_viewer_with_relay_pli(
        &self,
        viewer_peer_id: PeerId,
        capabilities: ViewerCodecCapabilities,
        events: &broadcast::Sender<DaemonEvent>,
    ) -> (Option<RelayTreeSnapshot>, Option<PeerId>) {
        let share_res = {
            let share_guard = self.active_share.lock();
            share_guard.as_ref().map(|share| {
                let mut st = share.shared.lock();
                if viewer_peer_id == *st.relay_tree.streamer_peer_id() {
                    return (st.relay_tree.snapshot(), None);
                }
                st.force_keyframe = true;
                st.viewer_caps
                    .insert(viewer_peer_id.clone(), capabilities.clone());

                let caps_list: Vec<ViewerCodecCapabilities> =
                    st.viewer_caps.values().cloned().collect();
                let next_codec =
                    negotiate_codec(st.config.preferred_codec, &st.sender_caps, &caps_list);
                if next_codec != st.negotiated_codec {
                    st.negotiated_codec = next_codec;
                    st.codec_reconfigure = Some(next_codec);
                    st.stats.codec = next_codec;
                }
                let tree_snap = st.relay_tree.add_viewer(RelayTelemetry {
                    peer_id: viewer_peer_id.clone(),
                    upload_mbps: 60.0,
                    rtt_to_streamer_ms: 12,
                    loss_pct: 0.0,
                    is_relayed: false,
                    timestamp_ms: now_ms(),
                });
                (tree_snap, Some(st.stats.clone()))
            })
        };
        if let Some((tree_snap, maybe_stats)) = share_res {
            let _ = events.send(DaemonEvent::RelayTreeUpdated(tree_snap.clone()));
            if let Some(stats_snap) = maybe_stats {
                let _ = events.send(DaemonEvent::StreamStatsUpdated(stats_snap));
            }
            return (Some(tree_snap), None);
        }

        // Level-1 relay path: accept downstream Level-2 child up to `k = MAX_BRANCH_FACTOR`.
        let relay_res = {
            let mut guard = self.viewer_watch.lock();
            let Some(watch) = guard.as_mut() else {
                return (None, None);
            };
            if viewer_peer_id == watch.streamer_peer_id || viewer_peer_id == watch.local_peer_id {
                tracing::warn!(peer = %viewer_peer_id, "refusing relay subscription cycle to upstream parent or self");
                return (None, None);
            }
            let already_child = watch.downstream_children.contains_key(&viewer_peer_id);
            if !already_child && watch.downstream_children.len() >= MAX_BRANCH_FACTOR {
                tracing::warn!(
                    peer = %viewer_peer_id,
                    max_branch = MAX_BRANCH_FACTOR,
                    "k=2 relay fanout limit reached; rejecting extra downstream child"
                );
                return (None, None);
            }
            watch
                .downstream_children
                .insert(viewer_peer_id.clone(), capabilities);
            let snap = watch.relay_tree.add_viewer(RelayTelemetry {
                peer_id: viewer_peer_id,
                upload_mbps: 40.0,
                rtt_to_streamer_ms: 25,
                loss_pct: 0.0,
                is_relayed: true,
                timestamp_ms: now_ms(),
            });
            (snap, watch.streamer_peer_id.clone())
        };
        let (tree_snap, upstream_parent) = relay_res;
        let _ = events.send(DaemonEvent::RelayTreeUpdated(tree_snap.clone()));
        (Some(tree_snap), Some(upstream_parent))
    }

    /// Removes a remote viewer from the active share's `RelayTreeController` or from this node's
    /// downstream relay children when acting as a Level-1 relay.
    pub fn unregister_remote_viewer(
        &self,
        viewer_peer_id: &PeerId,
        events: &broadcast::Sender<DaemonEvent>,
    ) -> Option<RelayTreeSnapshot> {
        let share_res = {
            let share_guard = self.active_share.lock();
            share_guard.as_ref().map(|share| {
                let mut st = share.shared.lock();
                st.viewer_caps.remove(viewer_peer_id);
                let caps_list: Vec<ViewerCodecCapabilities> =
                    st.viewer_caps.values().cloned().collect();
                let next_codec =
                    negotiate_codec(st.config.preferred_codec, &st.sender_caps, &caps_list);
                if next_codec != st.negotiated_codec {
                    st.negotiated_codec = next_codec;
                    st.codec_reconfigure = Some(next_codec);
                    st.stats.codec = next_codec;
                }
                let (_actions, snap) = st.relay_tree.remove_viewer(viewer_peer_id);
                (snap, st.stats.clone())
            })
        };
        if let Some((tree_snap, stats_snap)) = share_res {
            let _ = events.send(DaemonEvent::RelayTreeUpdated(tree_snap.clone()));
            let _ = events.send(DaemonEvent::StreamStatsUpdated(stats_snap));
            return Some(tree_snap);
        }

        let relay_snap = {
            let mut guard = self.viewer_watch.lock();
            let watch = guard.as_mut()?;
            watch.downstream_children.remove(viewer_peer_id)?;
            let (_actions, snap) = watch.relay_tree.remove_viewer(viewer_peer_id);
            snap
        };
        let _ = events.send(DaemonEvent::RelayTreeUpdated(relay_snap.clone()));
        Some(relay_snap)
    }

    /// Updates a remote viewer's telemetry heartbeat in the active share's `RelayTreeController`
    /// or in this node's relay subtree when forwarding downstream.
    pub fn update_viewer_telemetry(
        &self,
        telemetry: RelayTelemetry,
        events: &broadcast::Sender<DaemonEvent>,
    ) {
        let tree_snap = {
            let guard = self.active_share.lock();
            if let Some(share) = guard.as_ref() {
                let mut st = share.shared.lock();
                if &telemetry.peer_id == st.relay_tree.streamer_peer_id() {
                    return;
                }
                Some(st.relay_tree.update_telemetry(telemetry))
            } else {
                drop(guard);
                let mut w_guard = self.viewer_watch.lock();
                w_guard.as_mut().and_then(|watch| {
                    if watch.downstream_children.contains_key(&telemetry.peer_id) {
                        Some(watch.relay_tree.update_telemetry(telemetry))
                    } else {
                        None
                    }
                })
            }
        };
        if let Some(snap) = tree_snap {
            let _ = events.send(DaemonEvent::RelayTreeUpdated(snap));
        }
    }

    /// Requests an immediate IDR/keyframe on the active outbound screen-share encoder.
    pub fn request_keyframe(&self) {
        let _ = self.request_keyframe_or_upstream();
    }

    /// Requests an immediate IDR/keyframe locally if this node is the root streamer; otherwise
    /// returns `Some(upstream_streamer_peer_id)` so a Level-1 relay forwards `PliKeyframeRequest`
    /// upstream toward the root streamer.
    #[must_use]
    pub fn request_keyframe_or_upstream(&self) -> Option<PeerId> {
        if let Some(share) = self.active_share.lock().as_ref() {
            share.shared.lock().force_keyframe = true;
            return None;
        }
        self.viewer_watch
            .lock()
            .as_ref()
            .map(|w| w.streamer_peer_id.clone())
    }

    /// Updates the local viewer's stats and forwards a decrypted remote [`EncodedVideoFrame`]
    /// from `/truongchat/media/1` straight onto the authenticated loopback WebSocket as `TCV1`.
    pub fn forward_remote_video_frame(&self, from: &PeerId, frame: &EncodedVideoFrame) {
        let _ = self.forward_remote_video_frame_with_relay(from, frame);
    }

    /// Updates local viewer stats, pushes the decrypted remote [`EncodedVideoFrame`] onto the
    /// authenticated loopback WebSocket as `TCV1`, and returns any subscribed downstream Level-2
    /// relay children that should receive this frame over `/truongchat/media/1`.
    #[must_use]
    pub fn forward_remote_video_frame_with_relay(
        &self,
        from: &PeerId,
        frame: &EncodedVideoFrame,
    ) -> Vec<PeerId> {
        let children = {
            let mut guard = self.viewer_watch.lock();
            let Some(w) = guard.as_mut() else {
                return Vec::new();
            };
            if &w.streamer_peer_id != from {
                return Vec::new();
            }
            w.stats.codec = frame.codec;
            w.stats.width = frame.width;
            w.stats.height = frame.height;
            w.stats.active_rung = frame.track_rung;
            w.stats.decoder_backend = "webcodecs-remote".to_owned();
            w.downstream_children
                .keys()
                .filter(|child| *child != &w.streamer_peer_id && *child != &w.local_peer_id)
                .cloned()
                .collect::<Vec<_>>()
        };
        if let Some(ws) = self.loopback_ws_handle.lock().clone() {
            let tcv1_packet = to_loopback_ws_bytes(frame, 0);
            let _ = ws.broadcast_binary(tcv1_packet);
        }
        children
    }

    /// Returns metadata about the current viewer watch session (for diagnostics/cleanup).
    #[must_use]
    pub fn watching_target(&self) -> Option<(GroupId, ChannelId, PeerId)> {
        self.viewer_watch.lock().as_ref().map(|w| {
            (
                w.group_id.clone(),
                w.channel_id.clone(),
                w.streamer_peer_id.clone(),
            )
        })
    }

    /// Returns the current [`RelayTreeSnapshot`] if sharing or watching a stream.
    #[must_use]
    pub fn current_relay_tree(&self) -> Option<RelayTreeSnapshot> {
        if let Some(share) = self.active_share.lock().as_ref() {
            return Some(share.shared.lock().relay_tree.snapshot());
        }
        self.viewer_watch
            .lock()
            .as_ref()
            .map(|w| w.relay_tree.snapshot())
    }

    /// Stops all active sharing and watching sessions cleanly and zeroizes media keys.
    pub fn shutdown(&self) {
        self.stop_share();
        let _ = self.viewer_watch.lock().take();
        self.clear_media_security();
    }
}

impl Drop for VideoSessionManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn default_sender_caps() -> ViewerCodecCapabilities {
    ViewerCodecCapabilities {
        supports_av1_hw: true,
        supports_hevc_hw: true,
        supports_h264_hw: true,
        max_width: 3840,
        max_height: 2160,
    }
}

async fn run_encode_and_pace_loop(
    mut dual_cfg: DualRungConfig,
    shared: Arc<Mutex<ShareSharedState>>,
    ws_handle: Option<LoopbackWsHandle>,
    media_transport: Arc<Mutex<Option<Arc<IrohMediaTransport>>>>,
    events: broadcast::Sender<DaemonEvent>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut encoder = DualRungEncoder::new(dual_cfg.clone());
    let mut pacer = FramePacer::new(dual_cfg.target_fps);
    let mut source = SyntheticCaptureSource::new(
        u32::from(dual_cfg.primary_width),
        u32::from(dual_cfg.primary_height),
        dual_cfg.target_fps,
        false,
    );

    let tick_duration = Duration::from_micros(pacer.frame_interval_us().max(8_000));
    let mut interval = tokio::time::interval(tick_duration);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let started = Instant::now();
    let mut last_stats_emit = Instant::now();
    let mut frames_in_window: u64 = 0;

    loop {
        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                if *stop_rx.borrow() {
                    break;
                }

                let (reconfig_codec, need_keyframe, local_watching, active_rung, remote_viewers) = {
                    let mut st = shared.lock();
                    let reconfig = st.codec_reconfigure.take();
                    let fk = st.force_keyframe;
                    st.force_keyframe = false;
                    let streamer = st.relay_tree.streamer_peer_id().clone();
                    let viewers: Vec<PeerId> = st
                        .relay_tree
                        .snapshot()
                        .nodes
                        .into_iter()
                        .filter(|n| n.peer_id != streamer)
                        .map(|n| n.peer_id)
                        .collect();
                    (reconfig, fk, st.local_watching, st.stats.active_rung, viewers)
                };

                if let Some(new_codec) = reconfig_codec {
                    dual_cfg.codec = new_codec;
                    encoder = DualRungEncoder::new(dual_cfg.clone());
                } else if need_keyframe {
                    encoder.force_keyframe();
                }

                let now_us = started.elapsed().as_micros() as u64;
                let captured = source.next_frame();
                pacer.submit_source_frame(
                    now_us,
                    captured.width.min(u32::from(u16::MAX)) as u16,
                    captured.height.min(u32::from(u16::MAX)) as u16,
                    captured.data,
                );

                if let Some(paced) = pacer.tick(now_us) {
                    let (primary, fallback) = encoder.encode_pair(paced.pts_us, &paced.data);
                    let chosen = match active_rung {
                        StreamQualityRung::Primary4k60 => &primary,
                        StreamQualityRung::Fallback1080p60 => &fallback,
                    };

                    if let Some(ref ws) = ws_handle
                        && (local_watching || ws.subscriber_count() > 0)
                    {
                        let tcv1_packet = to_loopback_ws_bytes(chosen, 0);
                        let _ = ws.broadcast_binary(tcv1_packet);
                    }

                    // Relay TCMV-encrypted GoP frames over `/truongchat/media/1` to all remote
                    // watchers subscribed in `RelayTreeController`.
                    if !remote_viewers.is_empty() {
                        let maybe_transport = media_transport.lock().clone();
                        if let Some(transport) = maybe_transport {
                            let ttl = transport.gop_ttl();
                            for viewer in &remote_viewers {
                                let _ = transport
                                    .send_video_frame_with_ttl(viewer, chosen, ttl, None)
                                    .await;
                            }
                        }
                    }

                    frames_in_window += 1;
                    let elapsed = last_stats_emit.elapsed();
                    if elapsed >= Duration::from_millis(500) {
                        let measured_fps =
                            (frames_in_window as f32) / elapsed.as_secs_f32().max(0.001);
                        let stats_snap = {
                            let mut st = shared.lock();
                            st.stats.codec = dual_cfg.codec;
                            st.stats.width = chosen.width;
                            st.stats.height = chosen.height;
                            st.stats.fps = (measured_fps * 10.0).round() / 10.0;
                            st.stats.bitrate_kbps = match active_rung {
                                StreamQualityRung::Primary4k60 => dual_cfg.primary_bitrate_kbps,
                                StreamQualityRung::Fallback1080p60 => dual_cfg.fallback_bitrate_kbps,
                            };
                            st.stats.clone()
                        };
                        let _ = events.send(DaemonEvent::StreamStatsUpdated(stats_snap));
                        frames_in_window = 0;
                        last_stats_emit = Instant::now();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn revoke_media_peer_removes_viewer_and_clears_watch() {
        let mgr = VideoSessionManager::new();
        let (tx, _rx) = broadcast::channel(16);
        let streamer = PeerId("peer-streamer".into());
        let viewer = PeerId("peer-viewer".into());
        let gid = GroupId::new("grp-sec");
        let cid = ChannelId::new("ch-voice");
        let caps = ViewerCodecCapabilities {
            supports_av1_hw: true,
            supports_hevc_hw: true,
            supports_h264_hw: true,
            max_width: 1920,
            max_height: 1080,
        };

        mgr.start_share(
            streamer.clone(),
            gid.clone(),
            cid.clone(),
            ScreenShareConfig {
                source_id: "display-1".into(),
                include_app_audio: false,
                target_fps: 30,
                max_bitrate_kbps: 8_000,
                preferred_codec: VideoCodec::H264,
                hdr_to_sdr: false,
            },
            None,
            tx.clone(),
        );
        mgr.register_remote_viewer(viewer.clone(), caps.clone(), &tx);
        assert!(mgr.is_active_remote_viewer(&viewer));
        mgr.revoke_media_peer_with_events(&viewer, &tx).await;
        assert!(!mgr.is_active_remote_viewer(&viewer));
        assert!(
            !mgr.current_relay_tree()
                .unwrap()
                .nodes
                .iter()
                .any(|n| n.peer_id == viewer)
        );
        mgr.stop_share();

        mgr.watch_stream(viewer, gid, cid, streamer.clone(), caps, &tx);
        assert!(mgr.is_watching_streamer(&streamer));
        mgr.revoke_media_peer(&streamer).await;
        assert!(!mgr.is_watching_streamer(&streamer));
    }

    #[tokio::test]
    async fn relay_watch_accepts_k2_children_forwards_frames_and_revokes_cleanly() {
        let mgr = VideoSessionManager::new();
        let (tx, _rx) = broadcast::channel(16);
        let alice = PeerId("peer-alice-root".into());
        let bob = PeerId("peer-bob-relay".into());
        let charlie = PeerId("peer-charlie-l2".into());
        let dave = PeerId("peer-dave-l2".into());
        let eve = PeerId("peer-eve-overflow".into());
        let gid = GroupId::new("grp-relay");
        let cid = ChannelId::new("ch-voice");
        let caps = ViewerCodecCapabilities {
            supports_av1_hw: true,
            supports_hevc_hw: true,
            supports_h264_hw: true,
            max_width: 1920,
            max_height: 1080,
        };

        // Bob watches Alice directly.
        mgr.watch_stream(bob.clone(), gid, cid, alice.clone(), caps.clone(), &tx);
        assert_eq!(mgr.request_keyframe_or_upstream(), Some(alice.clone()));

        // Refuse cycles: neither upstream parent nor local node itself can subscribe as a child.
        assert_eq!(
            mgr.register_remote_viewer_with_relay_pli(alice.clone(), caps.clone(), &tx),
            (None, None)
        );
        assert_eq!(
            mgr.register_remote_viewer_with_relay_pli(bob, caps.clone(), &tx),
            (None, None)
        );

        // Up to k=2 downstream children attach and request upstream PLI.
        let (snap_c, pli_c) =
            mgr.register_remote_viewer_with_relay_pli(charlie.clone(), caps.clone(), &tx);
        assert!(snap_c.is_some());
        assert_eq!(pli_c, Some(alice.clone()));
        assert!(mgr.is_active_remote_viewer(&charlie));

        let (snap_d, pli_d) =
            mgr.register_remote_viewer_with_relay_pli(dave.clone(), caps.clone(), &tx);
        assert!(snap_d.is_some());
        assert_eq!(pli_d, Some(alice.clone()));
        assert!(mgr.is_active_remote_viewer(&dave));

        // 3rd child exceeds k=2 branch factor and is rejected cleanly.
        assert_eq!(
            mgr.register_remote_viewer_with_relay_pli(eve.clone(), caps, &tx),
            (None, None)
        );
        assert!(!mgr.is_active_remote_viewer(&eve));

        // Forwarding a frame from Alice returns [charlie, dave]; wrong sender returns empty.
        let frame = EncodedVideoFrame {
            track_rung: StreamQualityRung::Primary4k60,
            gop_id: 1,
            frame_index: 0,
            is_keyframe: true,
            codec: VideoCodec::Hevc,
            width: 1920,
            height: 1080,
            pts_us: 1000,
            data: vec![0, 0, 0, 1, 0x26],
        };
        assert!(
            mgr.forward_remote_video_frame_with_relay(&eve, &frame)
                .is_empty()
        );
        let targets = mgr.forward_remote_video_frame_with_relay(&alice, &frame);
        assert_eq!(targets.len(), 2);
        assert!(targets.contains(&charlie));
        assert!(targets.contains(&dave));

        // Revoking Charlie drops Charlie from downstream relay children.
        mgr.revoke_media_peer_with_events(&charlie, &tx).await;
        assert!(!mgr.is_active_remote_viewer(&charlie));
        let targets_after = mgr.forward_remote_video_frame_with_relay(&alice, &frame);
        assert_eq!(targets_after, vec![dave]);
    }
}
