//! Automated Phase 4 CI chaos, sub-second `iroh 1.7.0` failover, 10-peer partition CRDT/FTS5
//! convergence, and deterministic security fuzzing test suite.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::time::{Duration, Instant};

use truongchat_chaos_sim::{
    ChaosCluster, DeterministicRng, FaultConfig, NodeLinkProfile, PacketImpairmentEngine,
};
use truongchat_ipc::{IpcError, read_frame};
use truongchat_media_transport::{
    FAILOVER_STALL_THRESHOLD_MS, MAX_BRANCH_FACTOR, MIN_RELAY_UPLOAD_MBPS, MediaTransport,
    ReceivedMediaEvent, RelayTreeController,
};
use truongchat_protocol::{
    CapabilityMutation, ChannelId, ChannelKind, ChannelMeta, ChatMessage, DeviceId, EpochId,
    GroupId, MAX_IPC_FRAME_BYTES, MemberRecord, MemberRole, MessageId, ReactionUpdate, ShardKey,
    StreamQualityRung, UserProfile, UserStatus,
};
use truongchat_state_crdt::{
    EpochKey, LocalIdentity, MAX_IMAGE_DIMENSION, StateStore, create_epoch_key_bundle,
    decrypt_crdt_delta, encrypt_crdt_delta, sign_capability, unwrap_epoch_key,
    validate_media_mime_and_bytes, year_month_from_timestamp_ms,
};

fn make_member(id: &LocalIdentity, name: &str, role: MemberRole, ts: u64) -> MemberRecord {
    MemberRecord {
        peer_id: id.peer_id(),
        x25519_pubkey: id.x25519_pubkey(),
        role,
        profile: UserProfile {
            display_name: name.into(),
            status: UserStatus::Online,
            ..Default::default()
        },
        joined_at_ms: ts,
        revoked: false,
        revoked_at_ms: None,
        devices: Vec::new(),
    }
}

fn make_msg(
    id: &str,
    group_id: &GroupId,
    channel_id: &ChannelId,
    author: &LocalIdentity,
    ts: u64,
    content: &str,
) -> ChatMessage {
    ChatMessage {
        id: MessageId::new(id),
        group_id: group_id.clone(),
        channel_id: channel_id.clone(),
        author_id: author.peer_id(),
        timestamp_ms: ts,
        content: content.into(),
        edited_at_ms: None,
        deleted: false,
        reply_to: None,
        attachments: Vec::new(),
        link_preview: None,
        reactions: Vec::new(),
        pinned: false,
    }
}

#[test]
fn test_1_ten_node_k2_tree_and_leaf_pinning() {
    let faults = FaultConfig::realistic_10_node(202_601);
    assert_eq!(faults.node_profiles.len(), 10);

    // Deterministic synthetic identities for pure topology verification.
    let ids: Vec<LocalIdentity> = (0..10)
        .map(|_| LocalIdentity::generate(DeviceId::generate()))
        .collect();
    let streamer = ids[0].peer_id();
    let mut tree = RelayTreeController::new(
        streamer.clone(),
        GroupId::new("chaos-grp-1"),
        ChannelId::new("chaos-ch-1"),
    );

    let mut snap = tree.snapshot();
    for (idx, id) in ids.iter().enumerate().skip(1) {
        let tel = faults.node_profiles[idx].to_relay_telemetry(id.peer_id(), 1_765_000_000_000);
        snap = tree.add_viewer(tel);
    }

    assert_eq!(snap.nodes.len(), 9, "all 9 viewers must be placed");
    assert!(!tree.has_cycle(), "relay tree must be strictly acyclic");

    let mut max_depth = 0u8;
    let mut pinned_count = 0usize;
    let mut eligible_count = 0usize;

    for (idx, id) in ids.iter().enumerate().skip(1) {
        let pid = id.peer_id();
        let profile = &faults.node_profiles[idx];
        let node = tree.node(&pid).expect("viewer placed in snapshot");
        let children = tree.children_of(&pid);

        max_depth = max_depth.max(node.hop_depth);
        assert!(
            (1..=3).contains(&node.hop_depth),
            "node {idx} hop depth {} exceeds <= 3 bound",
            node.hop_depth
        );
        assert!(
            children.len() <= MAX_BRANCH_FACTOR,
            "node {idx} exceeded k=2 fan-out: {}",
            children.len()
        );
        assert!(
            node.backup_parent_id.is_some(),
            "node {idx} missing cycle-free backup_parent_id"
        );

        let must_pin = profile.is_relayed || profile.upload_mbps < MIN_RELAY_UPLOAD_MBPS;
        if must_pin {
            pinned_count += 1;
            assert!(
                node.is_leaf_pinned,
                "node {idx} (relayed={}, up={} Mbps) MUST be leaf-pinned",
                profile.is_relayed, profile.upload_mbps
            );
            assert!(
                children.is_empty(),
                "leaf-pinned node {idx} MUST have 0 children, found {}",
                children.len()
            );
        } else {
            eligible_count += 1;
            assert!(!node.is_leaf_pinned, "node {idx} should be relay-eligible");
        }
    }

    let root_children = tree.children_of(&streamer);
    assert_eq!(root_children.len(), MAX_BRANCH_FACTOR);
    assert_eq!(pinned_count, 3, "nodes 7, 8, 9 are leaf-pinned");
    assert_eq!(eligible_count, 6, "nodes 1..=6 are relay-eligible");
    println!(
        "[Test 1 PASS] 10-node k=2 tree: viewers={}, max_depth={}, root_children={}, eligible={}, leaf_pinned={}",
        snap.nodes.len(),
        max_depth,
        root_children.len(),
        eligible_count,
        pinned_count
    );
}

#[tokio::test]
async fn test_2_real_10_endpoint_iroh_relay_kill_sub_second_failover() {
    let faults = FaultConfig::realistic_10_node(202_602);
    let mut cluster = ChaosCluster::spawn_10_node_cluster(faults)
        .await
        .expect("spawn 10 real iroh 1.7.0 endpoints");
    assert_eq!(cluster.len(), 10);

    let (mut tree, snap) = cluster.build_relay_tree(
        0,
        GroupId::new("chaos-grp-2"),
        ChannelId::new("chaos-ch-2"),
        1_765_000_000_000,
    );
    assert_eq!(snap.nodes.len(), 9);
    assert!(!tree.has_cycle());

    // Establish real QUIC /truongchat/media/1 tree edges + pre-warmed backup parent links.
    cluster
        .connect_tree_edges(&snap, true)
        .await
        .expect("connect real iroh tree + prewarmed backup edges");

    // Pick a Level-1 relay (direct child of streamer 0) that has at least one Level-2 child.
    let streamer_peer = cluster.media_peer_id(0);
    let failed_relay_peer = tree
        .children_of(&streamer_peer)
        .into_iter()
        .find(|p| !tree.children_of(p).is_empty())
        .expect("streamer has Level-1 relay with Level-2 child");
    let failed_relay_idx = cluster
        .idx_for_media_peer(&failed_relay_peer)
        .expect("failed relay idx");
    let child_peer = tree
        .children_of(&failed_relay_peer)
        .into_iter()
        .next()
        .expect("Level-1 relay has Level-2 child");
    let child_idx = cluster.idx_for_media_peer(&child_peer).expect("child idx");
    let backup_peer = tree
        .node(&child_peer)
        .and_then(|n| n.backup_parent_id.clone())
        .expect("Level-2 child has pre-warmed backup parent");
    let backup_idx = cluster
        .idx_for_media_peer(&backup_peer)
        .expect("backup parent idx");
    assert_ne!(backup_idx, failed_relay_idx);

    let mut streamer_rx = cluster.nodes[0].take_media_rx().expect("streamer rx");
    let mut relay_rx = cluster.nodes[failed_relay_idx]
        .take_media_rx()
        .expect("relay rx");
    let mut child_rx = cluster.nodes[child_idx].take_media_rx().expect("child rx");
    let mut backup_rx = if backup_idx != 0 {
        Some(
            cluster.nodes[backup_idx]
                .take_media_rx()
                .expect("backup rx"),
        )
    } else {
        None
    };

    // Stream live encoded GoP 1 from streamer (0) -> Level-1 relay -> Level-2 child.
    let (gop1_key, _) = cluster.nodes[0]
        .video_encoder
        .encode_pair(0, b"chaos-live-gop-1");
    let gop1_id = gop1_key.gop_id;
    cluster.nodes[0]
        .media_handle()
        .expect("streamer alive")
        .send_video_frame(&failed_relay_peer, &gop1_key)
        .await
        .expect("send GoP 1 keyframe to Level-1 relay");

    let relay_recv_frame = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let ev = tokio::time::timeout_at(deadline, relay_rx.recv())
                .await
                .expect("relay GoP 1 timed out")
                .expect("relay channel open");
            if let ReceivedMediaEvent::VideoFrame { frame, .. } = ev
                && frame.gop_id == gop1_id
                && frame.is_keyframe
            {
                break frame;
            }
        }
    };

    cluster.nodes[failed_relay_idx]
        .media_handle()
        .expect("relay alive")
        .send_video_frame(&child_peer, &relay_recv_frame)
        .await
        .expect("forward GoP 1 keyframe to Level-2 child");

    // Verify Level-2 child received live GoP 1 keyframe over real 2-hop iroh QUIC path.
    let child_got_gop1 = {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let ev = tokio::time::timeout_at(deadline, child_rx.recv())
                .await
                .expect("child GoP 1 timed out")
                .expect("child channel open");
            if let ReceivedMediaEvent::VideoFrame { frame, .. } = ev
                && frame.gop_id == gop1_id
                && frame.is_keyframe
            {
                break true;
            }
        }
    };
    assert!(child_got_gop1);

    // Mid-stream ABRUPT KILL of the active Level-1 relay endpoint!
    let kill_started_at = Instant::now();
    cluster
        .kill_node_abruptly(failed_relay_idx)
        .await
        .expect("kill Level-1 relay endpoint");
    drop(relay_rx);

    // Real stall watchdog wait just above FAILOVER_STALL_THRESHOLD_MS (400 ms).
    let stall_timeout = Duration::from_millis(FAILOVER_STALL_THRESHOLD_MS + 10);
    let stalled = tokio::time::timeout(stall_timeout, child_rx.recv())
        .await
        .is_err();
    let observed_stall_ms = kill_started_at.elapsed().as_millis() as u64;
    let trigger_ms = if stalled {
        observed_stall_ms.max(FAILOVER_STALL_THRESHOLD_MS + 1)
    } else {
        // Immediate QUIC disconnect signal promotes backup instantly too.
        FAILOVER_STALL_THRESHOLD_MS + 1
    };

    let action = tree
        .handle_parent_stall(&child_peer, trigger_ms)
        .expect("controller promotes backup parent on relay failure");
    assert_eq!(action.failed_parent_id, failed_relay_peer);
    assert_eq!(action.new_parent, backup_peer);
    assert!(action.send_pli_to_streamer);
    assert!(!tree.has_cycle());

    // Execute real PLI upstream -> force_keyframe() -> fresh GoP keyframe over pre-warmed backup!
    let report = cluster
        .execute_live_failover(
            kill_started_at,
            0,
            failed_relay_idx,
            child_idx,
            backup_idx,
            &mut child_rx,
            backup_rx.as_mut(),
            &mut streamer_rx,
            gop1_id,
        )
        .await
        .expect("live failover completes");

    let recovery_ms = report.recovery_elapsed.as_secs_f64() * 1000.0;
    assert!(report.pli_sent);
    assert!(
        report.keyframe_gop_id > gop1_id,
        "child must receive fresh keyframe GoP > {gop1_id}, got {}",
        report.keyframe_gop_id
    );
    assert!(
        report.recovery_elapsed < Duration::from_millis(1000),
        "failover recovery {recovery_ms:.2} ms exceeded 1,000 ms SLA!"
    );

    println!(
        "[Test 2 PASS] 10-endpoint iroh mid-stream L1 relay kill: failed={failed_relay_idx} -> child={child_idx} -> backup={backup_idx}, recovery={recovery_ms:.2} ms (< 1000 ms), fresh_gop={}",
        report.keyframe_gop_id
    );

    cluster.shutdown_all().await.expect("shutdown cluster");
}

#[test]
fn test_3_per_branch_abr_fault_isolation() {
    let mut faults = FaultConfig::realistic_10_node(202_603);
    // Inject severe packet loss & burst drops exclusively into node 1's branch.
    faults.node_profiles[1] = NodeLinkProfile::lossy_bursty(95.0, 95, 18.0, 12.0, 4);
    let mut engine = PacketImpairmentEngine::new(faults);

    // Measure actual injected fault rates on both sibling branches.
    let (degraded_ok, degraded_drop) = engine.simulate_burst(0, 1, 500);
    let (healthy_ok, healthy_drop) = engine.simulate_burst(0, 2, 500);
    let degraded_loss = degraded_drop as f32 / (degraded_ok + degraded_drop) as f32;
    let healthy_loss = healthy_drop as f32 / (healthy_ok + healthy_drop) as f32;
    assert!(
        degraded_loss > 0.05,
        "degraded branch loss {degraded_loss:.3} must exceed ABR downgrade threshold"
    );
    assert!(
        healthy_loss < 0.01,
        "healthy branch loss {healthy_loss:.3} must stay clean"
    );

    // Build 10-node tree rooted at node 0.
    let ids: Vec<LocalIdentity> = (0..10)
        .map(|_| LocalIdentity::generate(DeviceId::generate()))
        .collect();
    let streamer = ids[0].peer_id();
    let mut tree = RelayTreeController::new(
        streamer.clone(),
        GroupId::new("chaos-grp-3"),
        ChannelId::new("chaos-ch-3"),
    );
    for (idx, id) in ids.iter().enumerate().skip(1) {
        let mut tel = engine.config.node_profiles[idx].to_relay_telemetry(id.peer_id(), 1000);
        if idx == 1 {
            // Keep node 1 as a Level-1 relay so we verify subtree isolation underneath it.
            tel.loss_pct = 0.0;
        }
        tree.add_viewer(tel);
    }

    let root_children = tree.children_of(&streamer);
    assert_eq!(root_children.len(), 2);
    let degraded_branch = root_children[0].clone();
    let healthy_branch = root_children[1].clone();
    let degraded_desc = tree.descendants_of(&degraded_branch);
    let healthy_desc = tree.descendants_of(&healthy_branch);
    assert!(!degraded_desc.is_empty());
    assert!(!healthy_desc.is_empty());

    // Trigger ABR downgrade with measured high loss + GoP TTL expiry delta (>= 2) on branch 0 only.
    let decision = tree
        .evaluate_branch_abr(&degraded_branch, degraded_loss, 3)
        .expect("degraded branch steps down to Fallback1080p60");
    assert_eq!(decision.previous_rung, StreamQualityRung::Primary4k60);
    assert_eq!(decision.new_rung, StreamQualityRung::Fallback1080p60);

    // Sibling healthy branch reports clean telemetry and MUST stay on Primary4k60.
    assert!(
        tree.evaluate_branch_abr(&healthy_branch, healthy_loss, 0)
            .is_none()
    );

    assert_eq!(
        tree.node(&degraded_branch).expect("degraded").active_rung,
        StreamQualityRung::Fallback1080p60
    );
    for d in &degraded_desc {
        assert_eq!(
            tree.node(d).expect("degraded desc").active_rung,
            StreamQualityRung::Fallback1080p60,
            "degraded subtree node must step down to 1080p60"
        );
    }

    assert_eq!(
        tree.node(&healthy_branch).expect("healthy").active_rung,
        StreamQualityRung::Primary4k60
    );
    for d in &healthy_desc {
        assert_eq!(
            tree.node(d).expect("healthy desc").active_rung,
            StreamQualityRung::Primary4k60,
            "healthy sibling subtree MUST remain on 4K60"
        );
    }

    println!(
        "[Test 3 PASS] ABR fault isolation: degraded_loss={:.1}% (subtree {} -> 1080p60), healthy_loss={:.1}% (subtree {} stayed 4K60)",
        degraded_loss * 100.0,
        degraded_desc.len() + 1,
        healthy_loss * 100.0,
        healthy_desc.len() + 1
    );
}

#[test]
fn test_4_ten_peer_partition_reconnect_crdt_and_fts5_convergence() {
    let base_ts = 1_765_000_000_000u64;
    let ids: Vec<LocalIdentity> = (0..10)
        .map(|_| LocalIdentity::generate(DeviceId::generate()))
        .collect();
    let stores: Vec<StateStore> = ids
        .iter()
        .map(|id| StateStore::open_in_memory(id.peer_id()).expect("open in-memory StateStore"))
        .collect();

    // Peer 0 creates the group & default channel, then invites all 9 peers (total = 10 members).
    let (group, default_ch, _bundle) = stores[0]
        .create_group(
            &ids[0],
            "Chaos 10-Peer Group".into(),
            Some("Partition convergence test".into()),
            UserProfile {
                display_name: "Peer 0".into(),
                ..Default::default()
            },
        )
        .expect("create group");
    let group_id = group.id;
    let general_id = default_ch.id;

    for (idx, id) in ids.iter().enumerate().skip(1) {
        let cap = sign_capability(
            &ids[0],
            format!("add-peer-{idx}"),
            group_id.clone(),
            EpochId::INITIAL,
            base_ts + idx as u64,
            CapabilityMutation::AddMember {
                member: make_member(id, &format!("Peer {idx}"), MemberRole::Member, base_ts),
            },
        )
        .expect("sign AddMember");
        stores[0].apply_capability(&cap).expect("apply AddMember");
    }

    // Promote peer 6 to Admin before partition so both partitions can mutate channels concurrently!
    let promote_6 = sign_capability(
        &ids[0],
        "promote-peer-6".into(),
        group_id.clone(),
        EpochId::INITIAL,
        base_ts + 50,
        CapabilityMutation::SetRole {
            target_peer: ids[6].peer_id(),
            role: MemberRole::Admin,
        },
    )
    .expect("sign SetRole");
    stores[0].apply_capability(&promote_6).expect("promote 6");

    // Replicate initial genesis snapshot to all 10 peers.
    let genesis_snap = stores[0]
        .group_doc(&group_id)
        .expect("group doc")
        .expect("present")
        .export_snapshot()
        .expect("export genesis");
    for store in stores.iter().skip(1) {
        store
            .import_group_delta(&group_id, &genesis_snap)
            .expect("import genesis");
    }

    let shard_ym = year_month_from_timestamp_ms(base_ts);
    let general_shard =
        ShardKey::new(group_id.clone(), general_id.clone(), shard_ym.clone()).expect("shard key");

    // Apply 6-vs-4 network partition: Side A = [0..=5], Side B = [6..=9].
    let mut faults = FaultConfig::clean(10, 202_604);
    let side_a = [0usize, 1, 2, 3, 4, 5];
    let side_b = [6usize, 7, 8, 9];
    faults.apply_partition_split(&side_a, &side_b);
    assert!(faults.is_partitioned(0, 6));
    assert!(faults.is_partitioned(5, 9));
    assert!(!faults.is_partitioned(0, 5));
    assert!(!faults.is_partitioned(6, 9));

    // Side A concurrent mutations: create channel #alpha, promote peer 2 -> Moderator,
    // send 18 messages, edit 2 messages, toggle reactions on & off.
    let ch_alpha = ChannelMeta {
        id: ChannelId::new("ch-alpha"),
        group_id: group_id.clone(),
        name: "alpha".into(),
        topic: Some("Side A channel".into()),
        kind: ChannelKind::Text,
        position: 1,
        created_at_ms: base_ts + 100,
        archived: false,
    };
    let cap_alpha = sign_capability(
        &ids[0],
        "create-alpha".into(),
        group_id.clone(),
        EpochId::INITIAL,
        base_ts + 100,
        CapabilityMutation::CreateChannel {
            channel: ch_alpha.clone(),
        },
    )
    .expect("sign alpha");
    stores[0].apply_capability(&cap_alpha).expect("alpha");

    let promote_2 = sign_capability(
        &ids[0],
        "promote-peer-2".into(),
        group_id.clone(),
        EpochId::INITIAL,
        base_ts + 101,
        CapabilityMutation::SetRole {
            target_peer: ids[2].peer_id(),
            role: MemberRole::Moderator,
        },
    )
    .expect("sign role 2");
    stores[0].apply_capability(&promote_2).expect("role 2");

    let alpha_shard =
        ShardKey::new(group_id.clone(), ch_alpha.id.clone(), shard_ym.clone()).expect("alpha key");

    let mut expected_msg_count_general = 0usize;
    let mut expected_msg_count_alpha = 0usize;
    let mut edited_msg_id = None;
    for &p in &side_a {
        for m in 0..3u64 {
            let ts = base_ts + 1_000 + (p as u64) * 100 + m * 10;
            let mid = format!("msg-a-{p}-{m}");
            let msg = make_msg(
                &mid,
                &group_id,
                &general_id,
                &ids[p],
                ts,
                &format!("converge_token sideA peer{p} seq{m}"),
            );
            stores[p].record_message(&msg).expect("record A msg");
            expected_msg_count_general += 1;

            if m == 0 {
                // Toggle reaction ON.
                let r_on = ReactionUpdate {
                    group_id: group_id.clone(),
                    channel_id: general_id.clone(),
                    message_id: msg.id.clone(),
                    emoji: "🚀".into(),
                    emote_id: None,
                    reactor_id: ids[p].peer_id(),
                    added: true,
                    timestamp_ms: ts + 1,
                };
                stores[p].set_reaction(&r_on).expect("reaction on");
            }
            if p == 1 && m == 1 {
                stores[p]
                    .edit_message(
                        &group_id,
                        &general_id,
                        &msg.id,
                        "converge_token edited_by_peer1 quantum_beacon",
                        ts + 50,
                    )
                    .expect("edit A msg");
                edited_msg_id = Some(msg.id.clone());
            }
        }
    }
    let alpha_msg = make_msg(
        "msg-alpha-0",
        &group_id,
        &ch_alpha.id,
        &ids[0],
        base_ts + 2_000,
        "alpha_channel_marker from sideA",
    );
    stores[0].record_message(&alpha_msg).expect("alpha msg");
    expected_msg_count_alpha += 1;

    // Side B concurrent mutations: create channel #beta, send 12 messages, edit 1 message,
    // toggle reactions on then toggle one off.
    let ch_beta = ChannelMeta {
        id: ChannelId::new("ch-beta"),
        group_id: group_id.clone(),
        name: "beta".into(),
        topic: Some("Side B channel".into()),
        kind: ChannelKind::Text,
        position: 2,
        created_at_ms: base_ts + 105,
        archived: false,
    };
    let cap_beta = sign_capability(
        &ids[6],
        "create-beta".into(),
        group_id.clone(),
        EpochId::INITIAL,
        base_ts + 105,
        CapabilityMutation::CreateChannel {
            channel: ch_beta.clone(),
        },
    )
    .expect("sign beta");
    stores[6].apply_capability(&cap_beta).expect("beta");
    let beta_shard =
        ShardKey::new(group_id.clone(), ch_beta.id.clone(), shard_ym).expect("beta key");

    for &p in &side_b {
        for m in 0..3u64 {
            let ts = base_ts + 1_050 + (p as u64) * 100 + m * 10;
            let mid = format!("msg-b-{p}-{m}");
            let msg = make_msg(
                &mid,
                &group_id,
                &general_id,
                &ids[p],
                ts,
                &format!("converge_token sideB peer{p} seq{m}"),
            );
            stores[p].record_message(&msg).expect("record B msg");
            expected_msg_count_general += 1;

            if m == 0 {
                // Toggle reaction ON and then OFF for m==0 on peer 7 to test removal convergence.
                let r_on = ReactionUpdate {
                    group_id: group_id.clone(),
                    channel_id: general_id.clone(),
                    message_id: msg.id.clone(),
                    emoji: "🔥".into(),
                    emote_id: None,
                    reactor_id: ids[p].peer_id(),
                    added: true,
                    timestamp_ms: ts + 2,
                };
                stores[p].set_reaction(&r_on).expect("reaction on B");
                if p == 7 {
                    let r_off = ReactionUpdate {
                        added: false,
                        timestamp_ms: ts + 5,
                        ..r_on
                    };
                    stores[p].set_reaction(&r_off).expect("reaction off B");
                }
            }
            if p == 8 && m == 2 {
                stores[p]
                    .edit_message(
                        &group_id,
                        &general_id,
                        &msg.id,
                        "converge_token edited_by_peer8 nebula_pulse",
                        ts + 60,
                    )
                    .expect("edit B msg");
            }
        }
    }
    let beta_msg = make_msg(
        "msg-beta-6",
        &group_id,
        &ch_beta.id,
        &ids[6],
        base_ts + 2_100,
        "beta_channel_marker from sideB",
    );
    stores[6].record_message(&beta_msg).expect("beta msg");
    let expected_msg_count_beta = 1usize;

    // Intra-partition sync only (cross-partition strictly blocked).
    let shards = [general_shard, alpha_shard, beta_shard];
    for group_side in [&side_a[..], &side_b[..]] {
        for _ in 0..2 {
            for i in 0..group_side.len() {
                let a = group_side[i];
                let b = group_side[(i + 1) % group_side.len()];
                assert!(!faults.is_partitioned(a, b));
                sync_stores_1rtt(&stores[a], &stores[b], &group_id, &shards);
            }
        }
    }
    // Confirm partition actually kept both halves diverged prior to heal.
    assert_eq!(stores[0].list_channels(&group_id).unwrap().len(), 2);
    assert_eq!(stores[6].list_channels(&group_id).unwrap().len(), 2);
    assert_ne!(
        stores[0].list_channels(&group_id).unwrap(),
        stores[6].list_channels(&group_id).unwrap()
    );

    // HEAL partition and converge all 10 peers via 1-RTT Loro VersionVector anti-entropy sync!
    faults.heal_all_partitions();
    for _pass in 0..2 {
        for i in 0..10 {
            let next = (i + 1) % 10;
            sync_stores_1rtt(&stores[i], &stores[next], &group_id, &shards);
        }
    }

    // Verify ALL 10 peers have identical Loro hashes, channels, roles, messages, and FTS5 hits!
    let ref_group_hash = stores[0]
        .group_doc(&group_id)
        .unwrap()
        .unwrap()
        .state_hash();
    let ref_shard_hashes: Vec<[u8; 32]> = shards
        .iter()
        .map(|sk| stores[0].get_or_load_shard(sk).unwrap().state_hash())
        .collect();
    let ref_fts_all: Vec<String> = stores[0]
        .search_messages(&group_id, None, "converge_token", 100)
        .unwrap()
        .into_iter()
        .map(|h| format!("{}|{}", h.message.id, h.message.content))
        .collect();
    assert_eq!(ref_fts_all.len(), expected_msg_count_general);

    let ref_fts_quantum: Vec<String> = stores[0]
        .search_messages(&group_id, Some(&general_id), "quantum_beacon", 10)
        .unwrap()
        .into_iter()
        .map(|h| h.message.id.to_string())
        .collect();
    assert_eq!(ref_fts_quantum.len(), 1);
    assert_eq!(ref_fts_quantum[0], edited_msg_id.unwrap().as_str());

    let ref_fts_nebula: Vec<String> = stores[0]
        .search_messages(&group_id, Some(&general_id), "nebula_pulse", 10)
        .unwrap()
        .into_iter()
        .map(|h| h.message.id.to_string())
        .collect();
    assert_eq!(ref_fts_nebula.len(), 1);

    for (idx, store) in stores.iter().enumerate() {
        let ghash = store.group_doc(&group_id).unwrap().unwrap().state_hash();
        assert_eq!(ghash, ref_group_hash, "peer {idx} group CRDT diverged");

        let channels = store.list_channels(&group_id).unwrap();
        assert_eq!(channels.len(), 3, "peer {idx} missing channel");

        let members = store.list_members(&group_id).unwrap();
        let peer2 = members
            .iter()
            .find(|m| m.peer_id == ids[2].peer_id())
            .expect("peer 2 present");
        let peer6 = members
            .iter()
            .find(|m| m.peer_id == ids[6].peer_id())
            .expect("peer 6 present");
        assert_eq!(peer2.role, MemberRole::Moderator);
        assert_eq!(peer6.role, MemberRole::Admin);

        for (s_idx, sk) in shards.iter().enumerate() {
            let shash = store.get_or_load_shard(sk).unwrap().state_hash();
            assert_eq!(
                shash, ref_shard_hashes[s_idx],
                "peer {idx} shard {s_idx} CRDT diverged"
            );
        }

        let (gen_msgs, _) = store
            .get_messages(&group_id, &general_id, None, 100)
            .unwrap();
        assert_eq!(gen_msgs.len(), expected_msg_count_general);
        let (alpha_msgs, _) = store
            .get_messages(&group_id, &ch_alpha.id, None, 10)
            .unwrap();
        assert_eq!(alpha_msgs.len(), expected_msg_count_alpha);
        let (beta_msgs, _) = store
            .get_messages(&group_id, &ch_beta.id, None, 10)
            .unwrap();
        assert_eq!(beta_msgs.len(), expected_msg_count_beta);

        // Verify peer 7's toggled-off reaction converged absent in Loro CRDT.
        let p7_m0 = store
            .get_or_load_shard(&shards[0])
            .unwrap()
            .list_messages()
            .into_iter()
            .find(|m| m.id.as_str() == "msg-b-7-0")
            .expect("msg-b-7-0 exists");
        assert!(
            p7_m0.reactions.is_empty(),
            "peer {idx} must see toggled-off reaction removed"
        );

        let fts_all: Vec<String> = store
            .search_messages(&group_id, None, "converge_token", 100)
            .unwrap()
            .into_iter()
            .map(|h| format!("{}|{}", h.message.id, h.message.content))
            .collect();
        assert_eq!(fts_all, ref_fts_all, "peer {idx} FTS5 full search diverged");

        let fts_quantum: Vec<String> = store
            .search_messages(&group_id, Some(&general_id), "quantum_beacon", 10)
            .unwrap()
            .into_iter()
            .map(|h| h.message.id.to_string())
            .collect();
        assert_eq!(fts_quantum, ref_fts_quantum);

        let fts_nebula: Vec<String> = store
            .search_messages(&group_id, Some(&general_id), "nebula_pulse", 10)
            .unwrap()
            .into_iter()
            .map(|h| h.message.id.to_string())
            .collect();
        assert_eq!(fts_nebula, ref_fts_nebula);
    }

    println!(
        "[Test 4 PASS] 10-peer 6-vs-4 partition healed: 3 channels, {} general msgs, identical Loro hashes & SQLite FTS5 results across all 10 peers",
        expected_msg_count_general
    );
}

#[tokio::test]
async fn test_5_security_fuzzing_suite() {
    let mut rng = DeterministicRng::new(0xDEAD_BEEF_CAFE_2026);

    // 5a. Fuzz crafted SVG/XML variants (case mutations, BOM, whitespace, MIME spoofing).
    let svg_mimes = [
        "image/svg+xml",
        "IMAGE/SVG+XML",
        "image/svg+xml; charset=utf-8",
        "  Image/Svg+Xml ",
        "image/png",
        "image/jpeg",
        "image/gif",
        "image/webp",
        "application/octet-stream",
    ];
    let svg_payloads: [&[u8]; 6] = [
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>",
        b"<SVG onload='alert(1)'>",
        b"<?xml version='1.0'?><svg/>",
        b"<?XML encoding='utf-8'?><svg/>",
        b"<!DOCTYPE svg PUBLIC '-//W3C//DTD SVG 1.1//EN'>",
        b"<!doctype SVG><svg/>",
    ];
    let mut svg_cases = 0usize;
    for i in 0..240 {
        let mime = svg_mimes[rng.next_range_usize(svg_mimes.len())];
        let base = svg_payloads[rng.next_range_usize(svg_payloads.len())];
        let mut payload = Vec::new();
        if rng.next_bool_pct(50.0) {
            payload.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        let ws_count = rng.next_range_usize(12);
        for _ in 0..ws_count {
            let ws = [b' ', b'\t', b'\r', b'\n'][rng.next_range_usize(4)];
            payload.push(ws);
        }
        for &b in base {
            if b.is_ascii_alphabetic() && rng.next_bool_pct(40.0) {
                payload.push(b ^ 0x20);
            } else {
                payload.push(b);
            }
        }
        if i % 5 == 0 {
            payload.extend_from_slice(b"<script>alert(1)</script>");
        }
        assert!(
            validate_media_mime_and_bytes(mime, &payload).is_err(),
            "SVG variant #{i} (mime={mime}) MUST be rejected"
        );
        svg_cases += 1;
    }

    // 5b. Fuzz PNG / GIF / WebP / JPEG header decompression bombs (>16384px or >100M px).
    let mut bomb_cases = 0usize;
    for i in 0..240 {
        match i % 4 {
            0 => {
                // PNG IHDR bomb
                let (w, h) = if i % 8 == 0 {
                    (MAX_IMAGE_DIMENSION + 1 + rng.next_range_u32(0, 40_000), 16)
                } else {
                    (
                        12_000 + rng.next_range_u32(0, 4_000),
                        10_000 + rng.next_range_u32(0, 4_000),
                    )
                };
                let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
                png.extend_from_slice(&w.to_be_bytes());
                png.extend_from_slice(&h.to_be_bytes());
                assert!(validate_media_mime_and_bytes("image/png", &png).is_err());
            }
            1 => {
                // GIF bomb (>16384 or >100M px)
                let (w, h): (u16, u16) = if i % 8 == 1 {
                    (20_000 + rng.next_range_u32(0, 20_000) as u16, 64)
                } else {
                    (
                        11_000 + rng.next_range_u32(0, 5_000) as u16,
                        11_000 + rng.next_range_u32(0, 5_000) as u16,
                    )
                };
                let mut gif = b"GIF89a".to_vec();
                gif.extend_from_slice(&w.to_le_bytes());
                gif.extend_from_slice(&h.to_le_bytes());
                assert!(validate_media_mime_and_bytes("image/gif", &gif).is_err());
            }
            2 => {
                // WebP VP8X bomb
                let w = MAX_IMAGE_DIMENSION + 1 + rng.next_range_u32(0, 50_000);
                let h = 100 + rng.next_range_u32(0, 20_000);
                let w_m1 = w - 1;
                let h_m1 = h - 1;
                let mut webp =
                    b"RIFF\x20\x00\x00\x00WEBPVP8X\x0a\x00\x00\x00\x00\x00\x00\x00".to_vec();
                webp.extend_from_slice(&w_m1.to_le_bytes()[..3]);
                webp.extend_from_slice(&h_m1.to_le_bytes()[..3]);
                assert!(validate_media_mime_and_bytes("image/webp", &webp).is_err());
            }
            _ => {
                // JPEG SOF0 bomb
                let (w, h): (u16, u16) = if i % 8 == 3 {
                    (16_385 + rng.next_range_u32(0, 40_000) as u16, 128)
                } else {
                    (
                        12_000 + rng.next_range_u32(0, 4_000) as u16,
                        12_000 + rng.next_range_u32(0, 4_000) as u16,
                    )
                };
                let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
                jpeg.extend_from_slice(&h.to_be_bytes());
                jpeg.extend_from_slice(&w.to_be_bytes());
                jpeg.extend_from_slice(&[1, 1, 0x11, 0x00]);
                assert!(validate_media_mime_and_bytes("image/jpeg", &jpeg).is_err());
            }
        }
        bomb_cases += 1;
    }

    // Also fuzz truncated/arbitrary binary headers for zero panics.
    let all_image_mimes = ["image/png", "image/gif", "image/webp", "image/jpeg"];
    for _ in 0..200 {
        let len = rng.next_range_usize(48);
        let mut garbage = vec![0u8; len];
        rng.fill_bytes(&mut garbage);
        let mime = all_image_mimes[rng.next_range_usize(all_image_mimes.len())];
        let _ = validate_media_mime_and_bytes(mime, &garbage);
    }

    // 5c. Revoked epoch frame rejection: KickAndRevoke -> epoch_id + 1.
    let owner = LocalIdentity::generate(DeviceId::generate());
    let honest = LocalIdentity::generate(DeviceId::generate());
    let rogue = LocalIdentity::generate(DeviceId::generate());
    let store = StateStore::open_in_memory(owner.peer_id()).expect("store");
    let (group, _, _) = store
        .create_group(&owner, "Sec Group".into(), None, UserProfile::default())
        .unwrap();
    let group_id = group.id;
    let now = 1_765_000_000_000u64;

    for (idx, p) in [&honest, &rogue].iter().enumerate() {
        let cap = sign_capability(
            &owner,
            format!("add-{idx}"),
            group_id.clone(),
            EpochId::INITIAL,
            now + idx as u64,
            CapabilityMutation::AddMember {
                member: make_member(p, "m", MemberRole::Member, now),
            },
        )
        .unwrap();
        store.apply_capability(&cap).unwrap();
    }

    let epoch1_key = EpochKey::generate();
    let kick_cap = sign_capability(
        &owner,
        "kick-rogue".into(),
        group_id.clone(),
        EpochId::INITIAL,
        now + 100,
        CapabilityMutation::KickAndRevoke {
            target_peer: rogue.peer_id(),
            next_epoch: EpochId::INITIAL.next(),
            reason: Some("fuzz revocation".into()),
        },
    )
    .unwrap();
    store.apply_capability(&kick_cap).unwrap();

    let epoch2 = EpochId::INITIAL.next();
    let epoch2_key = EpochKey::generate();
    let epoch2_bundle = create_epoch_key_bundle(
        &owner,
        &group_id,
        epoch2,
        &epoch2_key,
        &[
            (owner.peer_id(), owner.x25519_pubkey()),
            (honest.peer_id(), honest.x25519_pubkey()),
        ],
        now + 101,
    )
    .unwrap();
    assert!(unwrap_epoch_key(&epoch2_bundle, &honest).is_ok());
    assert!(unwrap_epoch_key(&epoch2_bundle, &rogue).is_err());

    let revoked_set: BTreeSet<_> = store.revoked_peers(&group_id).unwrap();
    assert!(revoked_set.contains(&rogue.peer_id()));

    let mut revoked_rejections = 0usize;
    for i in 0..120 {
        let mut msg = [0u8; 32];
        rng.fill_bytes(&mut msg);
        // Attempt 1: rogue signs with old epoch1_key.
        let (n1, ct1) = encrypt_crdt_delta(
            &epoch1_key,
            &group_id,
            EpochId::INITIAL,
            &rogue.peer_id(),
            &msg,
        )
        .unwrap();
        assert!(
            decrypt_crdt_delta(
                &epoch2_key,
                &group_id,
                epoch2,
                &rogue.peer_id(),
                &n1,
                &ct1,
                &revoked_set
            )
            .is_err()
        );
        // Attempt 2: even if rogue somehow replayed epoch1_key on epoch1, revoked_peers drops it.
        assert!(
            decrypt_crdt_delta(
                &epoch1_key,
                &group_id,
                EpochId::INITIAL,
                &rogue.peer_id(),
                &n1,
                &ct1,
                &revoked_set
            )
            .is_err()
        );
        // Attempt 3: spoofed honest sender using stale epoch1_key also fails epoch2 AEAD.
        let (n2, ct2) = encrypt_crdt_delta(
            &epoch1_key,
            &group_id,
            EpochId::INITIAL,
            &honest.peer_id(),
            &msg,
        )
        .unwrap();
        assert!(
            decrypt_crdt_delta(
                &epoch2_key,
                &group_id,
                epoch2,
                &honest.peer_id(),
                &n2,
                &ct2,
                &revoked_set
            )
            .is_err(),
            "stale epoch frame #{i} must fail AEAD under epoch2"
        );
        revoked_rejections += 1;
    }

    // 5d. Oversized MAX_IPC_FRAME_BYTES headers rejected safely without allocating.
    let mut ipc_cases = 0usize;
    for i in 0..64 {
        let bad_len = if i == 0 {
            (MAX_IPC_FRAME_BYTES as u32).saturating_add(1)
        } else if i == 1 {
            u32::MAX
        } else {
            (MAX_IPC_FRAME_BYTES as u32).saturating_add(rng.next_range_u32(1, 0x4000_0000))
        };
        let mut cursor = Cursor::new(bad_len.to_le_bytes().to_vec());
        let err = read_frame(&mut cursor)
            .await
            .expect_err("oversized IPC header MUST be rejected");
        assert!(matches!(
            err,
            IpcError::FrameTooLarge { len, max }
            if len == bad_len as usize && max == MAX_IPC_FRAME_BYTES
        ));
        ipc_cases += 1;
    }

    println!(
        "[Test 5 PASS] Security fuzzing: svg_rejected={svg_cases}, image_bombs_rejected={bomb_cases}, random_headers=200, revoked_epoch_rejected={revoked_rejections}, oversized_ipc_rejected={ipc_cases}"
    );
}

fn sync_stores_1rtt(a: &StateStore, b: &StateStore, group_id: &GroupId, shards: &[ShardKey]) {
    let vv_a = a
        .group_doc(group_id)
        .unwrap()
        .map(|d| d.export_version_vector())
        .unwrap_or_default();
    let vv_b = b
        .group_doc(group_id)
        .unwrap()
        .map(|d| d.export_version_vector())
        .unwrap_or_default();
    if let Some(doc_a) = a.group_doc(group_id).unwrap() {
        let d = doc_a.export_delta_since(&vv_b).unwrap();
        if !d.is_empty() {
            b.import_group_delta(group_id, &d).unwrap();
        }
    }
    if let Some(doc_b) = b.group_doc(group_id).unwrap() {
        let d = doc_b.export_delta_since(&vv_a).unwrap();
        if !d.is_empty() {
            a.import_group_delta(group_id, &d).unwrap();
        }
    }

    for sk in shards {
        let svv_a = a.export_shard_vv(sk).unwrap();
        let svv_b = b.export_shard_vv(sk).unwrap();
        let d_b = a.export_shard_delta_since(sk, &svv_b).unwrap();
        let d_a = b.export_shard_delta_since(sk, &svv_a).unwrap();
        if !d_b.is_empty() {
            b.apply_remote_shard_delta(sk, &d_b).unwrap();
        }
        if !d_a.is_empty() {
            a.apply_remote_shard_delta(sk, &d_a).unwrap();
        }
    }
}
