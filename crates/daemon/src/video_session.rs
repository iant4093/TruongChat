//! Phase 3 4K60 screen-share session, `RelayTreeController`, hardware codec negotiation,
//! `DualRungEncoder` + `FramePacer` pipeline, authenticated loopback WebSocket `TCV1`
//! frame broadcasting, and OS wake-lock ownership.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use truongchat_media_transport::RelayTreeController;
use truongchat_protocol::{
    CaptureSourceInfo, ChannelId, DaemonEvent, GroupId, PeerId, RelayTelemetry, RelayTreeSnapshot,
    ScreenShareConfig, StreamQualityRung, StreamStatsSnapshot, VideoCodec, ViewerCodecCapabilities,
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
    group_id: GroupId,
    channel_id: ChannelId,
    streamer_peer_id: PeerId,
    relay_tree: RelayTreeController,
    stats: StreamStatsSnapshot,
}

/// Manages active screen-share broadcasting and stream-watching state for a daemon backend.
pub struct VideoSessionManager {
    active_share: Mutex<Option<ActiveShareSession>>,
    viewer_watch: Mutex<Option<ViewerWatchSession>>,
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
        }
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
        let task = tokio::spawn(run_encode_and_pace_loop(
            dual_cfg,
            task_shared,
            ws_handle,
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
            group_id,
            channel_id,
            streamer_peer_id,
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

    /// Stops all active sharing and watching sessions cleanly.
    pub fn shutdown(&self) {
        self.stop_share();
        let _ = self.viewer_watch.lock().take();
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

                let (reconfig_codec, need_keyframe, local_watching, active_rung) = {
                    let mut st = shared.lock();
                    let reconfig = st.codec_reconfigure.take();
                    let fk = st.force_keyframe;
                    st.force_keyframe = false;
                    (reconfig, fk, st.local_watching, st.stats.active_rung)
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
