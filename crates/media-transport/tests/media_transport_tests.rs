//! Comprehensive relay-tree and live 2-node `iroh 1.7` / `noq 1.7` transport tests.

use std::time::Duration;

use iroh::SecretKey;
use truongchat_media_transport::{
    DEFAULT_GOP_TTL, IrohMediaConfig, IrohMediaTransport, MAX_BRANCH_FACTOR, MediaControlMessage,
    MediaTransport, MediaTransportError, RESET_CODE_GOP_TTL_EXPIRED, ReceivedMediaEvent,
    RelayTreeController, relay_score,
};
use truongchat_protocol::{
    ChannelId, EncodedVideoFrame, GroupId, PeerId, RelayTelemetry, StreamQualityRung, VideoCodec,
    VoiceDatagramPacket,
};

fn peer(tag: u8) -> PeerId {
    PeerId::from_bytes([tag; 32])
}

fn telemetry(
    tag: u8,
    upload_mbps: f32,
    rtt_ms: u32,
    loss_pct: f32,
    is_relayed: bool,
) -> RelayTelemetry {
    RelayTelemetry {
        peer_id: peer(tag),
        upload_mbps,
        rtt_to_streamer_ms: rtt_ms,
        loss_pct,
        is_relayed,
        timestamp_ms: 1_000,
    }
}

#[test]
fn nine_viewer_k2_tree_enforces_max_3_hops_max_2_children_and_leaf_pinning() {
    let streamer = peer(0);
    let mut tree = RelayTreeController::new(
        streamer.clone(),
        GroupId::new("grp-1"),
        ChannelId::new("chan-1"),
    );

    // Exact scoring formula sanity check.
    let t_best = telemetry(1, 150.0, 10, 0.0, false);
    // upload capped at 100 * (1 - 0) - 0.5 * 10 = 95.0
    assert!((relay_score(&t_best) - 95.0).abs() < 1e-4);

    // 6 eligible viewers + 3 leaf-pinned viewers (2 symmetric-NAT relayed, 1 < 35 Mbps).
    let viewers = [
        telemetry(1, 120.0, 10, 0.00, false), // eligible, score 95.0
        telemetry(2, 95.0, 12, 0.01, false),  // eligible, score 88.05
        telemetry(3, 80.0, 15, 0.00, false),  // eligible, score 72.5
        telemetry(4, 70.0, 20, 0.02, false),  // eligible, score 58.6
        telemetry(5, 60.0, 25, 0.00, false),  // eligible, score 47.5
        telemetry(6, 50.0, 30, 0.00, false),  // eligible, score 35.0
        telemetry(7, 200.0, 5, 0.00, true),   // symmetric NAT -> LEAF PINNED!
        telemetry(8, 34.9, 5, 0.00, false),   // < 35 Mbps -> LEAF PINNED!
        telemetry(9, 100.0, 8, 0.00, true),   // symmetric NAT -> LEAF PINNED!
    ];

    let mut snap = tree.snapshot();
    for v in viewers {
        snap = tree.add_viewer(v);
    }

    assert_eq!(snap.nodes.len(), 9);
    assert!(!tree.has_cycle());

    // Streamer has exactly 2 direct children (peers 1 and 2).
    let root_children = tree.children_of(&streamer);
    assert_eq!(root_children.len(), MAX_BRANCH_FACTOR);
    assert!(root_children.contains(&peer(1)));
    assert!(root_children.contains(&peer(2)));

    for node in &snap.nodes {
        assert!(
            node.hop_depth >= 1 && node.hop_depth <= 3,
            "peer {} hop depth {} outside 1..=3",
            node.peer_id,
            node.hop_depth
        );
        let children = tree.children_of(&node.peer_id);
        assert!(
            children.len() <= MAX_BRANCH_FACTOR,
            "peer {} exceeded k=2 fan-out: {}",
            node.peer_id,
            children.len()
        );
        if node.is_leaf_pinned {
            assert!(
                children.is_empty(),
                "leaf-pinned peer {} must NEVER have children!",
                node.peer_id
            );
        }
        assert!(
            node.backup_parent_id.is_some(),
            "peer {} missing pre-warmed backup_parent_id",
            node.peer_id
        );
    }

    // Explicitly assert leaf-pinned peers 7, 8, 9 are marked pinned with 0 children.
    for tag in [7u8, 8, 9] {
        let node = tree.node(&peer(tag)).expect("leaf node present");
        assert!(node.is_leaf_pinned);
        assert!(tree.children_of(&peer(tag)).is_empty());
    }
}

#[test]
fn parent_stall_triggers_instant_backup_promotion_and_pli_without_cycles() {
    let streamer = peer(0);
    let mut tree = RelayTreeController::new(
        streamer.clone(),
        GroupId::new("grp-failover"),
        ChannelId::new("chan-failover"),
    );

    for (tag, up, rtt) in [(1, 100.0, 8), (2, 95.0, 10), (3, 80.0, 12), (4, 75.0, 14)] {
        tree.add_viewer(telemetry(tag, up, rtt, 0.0, false));
    }

    // Find a depth-2 child attached to Level-1 parent peer(1).
    let child_id = tree
        .children_of(&peer(1))
        .into_iter()
        .next()
        .expect("peer(1) has a depth-2 child");
    let expected_backup = tree
        .node(&child_id)
        .and_then(|n| n.backup_parent_id.clone())
        .expect("child has backup parent");
    assert_ne!(expected_backup, peer(1));

    // Stall <= 400 ms does NOT fail over yet.
    assert!(tree.handle_parent_stall(&child_id, 400).is_none());

    // Stall > 400 ms immediately promotes backup parent & emits PLI request.
    let action = tree
        .handle_parent_stall(&child_id, 415)
        .expect("stall > 400 ms triggers failover");
    assert_eq!(action.child_peer_id, child_id);
    assert_eq!(action.failed_parent_id, peer(1));
    assert_eq!(action.new_parent, expected_backup);
    assert!(action.send_pli_to_streamer);

    // Failed Level-1 parent is demoted and holds zero children; tree remains acyclic.
    assert!(tree.children_of(&peer(1)).is_empty());
    assert!(!tree.has_cycle());
}

#[test]
fn per_branch_abr_downgrades_only_congested_branch() {
    let streamer = peer(0);
    let mut tree = RelayTreeController::new(
        streamer,
        GroupId::new("grp-abr"),
        ChannelId::new("chan-abr"),
    );

    for (tag, up, rtt) in [
        (1, 100.0, 8),
        (2, 95.0, 10),
        (3, 80.0, 12),
        (4, 78.0, 14),
        (5, 70.0, 15),
        (6, 68.0, 16),
    ] {
        tree.add_viewer(telemetry(tag, up, rtt, 0.0, false));
    }

    let unhealthy_branch = peer(1);
    let healthy_branch = peer(2);
    let unhealthy_desc = tree.descendants_of(&unhealthy_branch);
    let healthy_desc = tree.descendants_of(&healthy_branch);

    // High packet loss on branch 1 steps ONLY branch 1 (and its descendants) to 1080p60.
    let decision = tree
        .evaluate_branch_abr(&unhealthy_branch, 0.08, 0)
        .expect("branch 1 downgrades");
    assert_eq!(decision.previous_rung, StreamQualityRung::Primary4k60);
    assert_eq!(decision.new_rung, StreamQualityRung::Fallback1080p60);

    assert_eq!(
        tree.node(&unhealthy_branch).expect("node 1").active_rung,
        StreamQualityRung::Fallback1080p60
    );
    for d in &unhealthy_desc {
        assert_eq!(
            tree.node(d).expect("descendant").active_rung,
            StreamQualityRung::Fallback1080p60
        );
    }

    // Healthy branch 2 and its children remain on Primary4k60!
    assert_eq!(
        tree.node(&healthy_branch).expect("node 2").active_rung,
        StreamQualityRung::Primary4k60
    );
    for d in &healthy_desc {
        assert_eq!(
            tree.node(d).expect("healthy desc").active_rung,
            StreamQualityRung::Primary4k60
        );
    }

    // Sustained healthy ticks eventually upgrade branch 1 back to Primary4k60.
    let mut upgraded = None;
    for _ in 0..10 {
        if let Some(d) = tree.evaluate_branch_abr(&unhealthy_branch, 0.002, 0) {
            upgraded = Some(d);
            break;
        }
    }
    let upgraded = upgraded.expect("branch 1 recovers to 4K60");
    assert_eq!(upgraded.new_rung, StreamQualityRung::Primary4k60);
    assert_eq!(
        tree.node(&unhealthy_branch).expect("node 1").active_rung,
        StreamQualityRung::Primary4k60
    );
}

#[tokio::test]
async fn iroh_two_node_voice_control_gop_and_ttl_reset_stream() {
    let sender = IrohMediaTransport::start(
        SecretKey::from_bytes(&[1u8; 32]),
        IrohMediaConfig {
            use_relays: false,
            gop_ttl: DEFAULT_GOP_TTL,
        },
    )
    .await
    .expect("start sender");

    let receiver = IrohMediaTransport::start(
        SecretKey::from_bytes(&[2u8; 32]),
        IrohMediaConfig {
            use_relays: false,
            gop_ttl: DEFAULT_GOP_TTL,
        },
    )
    .await
    .expect("start receiver");

    let mut rx = receiver.take_event_rx().expect("take receiver events");
    let recv_peer = sender
        .connect_peer(receiver.endpoint_addr())
        .await
        .expect("connect peer over /truongchat/media/1");

    // 1. Priority 0 — unreliable QUIC voice datagram.
    let voice = VoiceDatagramPacket {
        version: 1,
        flags: 0,
        sequence: 42,
        timestamp_samples: 960 * 42,
        epoch_id: 7,
        sender_ssrc: 0x1234_5678,
        opus_payload: vec![0xDE, 0xAD, 0xBE, 0xEF],
    };
    sender
        .send_voice_datagram(&recv_peer, &voice)
        .await
        .expect("send voice datagram");

    // 2. Priority 1 — reliable PLI control message.
    let pli = MediaControlMessage::PliKeyframeRequest {
        gop_id: 9,
        rung: StreamQualityRung::Primary4k60,
        requester: sender.peer_id(),
    };
    sender
        .send_control_message(&recv_peer, &pli)
        .await
        .expect("send PLI control message");

    // 3. Priority 3 — unidirectional Primary4k60 GoP stream delivery.
    let gop1_key = EncodedVideoFrame {
        track_rung: StreamQualityRung::Primary4k60,
        gop_id: 1,
        frame_index: 0,
        is_keyframe: true,
        codec: VideoCodec::Hevc,
        width: 3840,
        height: 2160,
        pts_us: 16_666,
        data: vec![0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x99],
    };
    sender
        .send_video_frame(&recv_peer, &gop1_key)
        .await
        .expect("send GoP 1 keyframe");

    // Wait for all three deliveries on the receiver.
    let mut got_voice = false;
    let mut got_pli = false;
    let mut got_gop1 = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(got_voice && got_pli && got_gop1) {
        let ev = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("receiver event timed out")
            .expect("receiver channel open");
        match ev {
            ReceivedMediaEvent::VoiceDatagram { packet, .. } => {
                assert_eq!(packet, voice);
                got_voice = true;
            }
            ReceivedMediaEvent::ControlMessage { message, .. } => {
                assert_eq!(message, pli);
                got_pli = true;
            }
            ReceivedMediaEvent::VideoFrame { frame, .. } => {
                if frame.gop_id == 1 {
                    assert_eq!(frame, gop1_key);
                    got_gop1 = true;
                }
            }
            _ => {}
        }
    }

    // 4. GoP TTL expiry triggers QUIC RESET_STREAM (0x10) and increments dropped_gops!
    // First send GoP 2 keyframe so the stream header is flushed and acknowledged on the receiver,
    // then expire the GoP 2 delta frame past its 350 ms TTL.
    assert_eq!(sender.dropped_gops(), 0);
    let gop2_key = EncodedVideoFrame {
        track_rung: StreamQualityRung::Primary4k60,
        gop_id: 2,
        frame_index: 0,
        is_keyframe: true,
        codec: VideoCodec::Hevc,
        width: 3840,
        height: 2160,
        pts_us: 33_333,
        data: vec![0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x55],
    };
    sender
        .send_video_frame(&recv_peer, &gop2_key)
        .await
        .expect("send GoP 2 keyframe");

    // Wait until receiver observes GoP 2 keyframe before cancelling the stream.
    let gop2_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let ev = tokio::time::timeout_at(gop2_deadline, rx.recv())
            .await
            .expect("receiver GoP 2 keyframe timed out")
            .expect("receiver channel open");
        if let ReceivedMediaEvent::VideoFrame { frame, .. } = ev
            && frame.gop_id == 2
        {
            break;
        }
    }

    let gop2_delta = EncodedVideoFrame {
        track_rung: StreamQualityRung::Primary4k60,
        gop_id: 2,
        frame_index: 1,
        is_keyframe: false,
        codec: VideoCodec::Hevc,
        width: 3840,
        height: 2160,
        pts_us: 50_000,
        data: vec![0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0x55],
    };
    let err = sender
        .send_video_frame_with_ttl(
            &recv_peer,
            &gop2_delta,
            Duration::from_millis(350),
            Some(Duration::from_millis(420)),
        )
        .await
        .expect_err("expired GoP must fail with GopTtlExpired");
    match err {
        MediaTransportError::GopTtlExpired { gop_id, elapsed_ms } => {
            assert_eq!(gop_id, 2);
            assert!(elapsed_ms >= 350);
        }
        other => panic!("unexpected error variant: {other:?}"),
    }
    assert_eq!(sender.dropped_gops(), 1);
    assert_eq!(sender.stats_snapshot().dropped_gops, 1);

    // Receiver observes the GoP stream cancellation (RESET_STREAM error code 0x10).
    let mut got_reset = false;
    let reset_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !got_reset {
        let ev = tokio::time::timeout_at(reset_deadline, rx.recv())
            .await
            .expect("receiver reset event timed out")
            .expect("receiver channel open");
        if let ReceivedMediaEvent::VideoGopReset {
            gop_id, error_code, ..
        } = ev
        {
            assert_eq!(gop_id, 2);
            assert_eq!(error_code, u64::from(RESET_CODE_GOP_TTL_EXPIRED));
            got_reset = true;
        }
    }

    sender.shutdown().await.expect("shutdown sender");
    receiver.shutdown().await.expect("shutdown receiver");
}
