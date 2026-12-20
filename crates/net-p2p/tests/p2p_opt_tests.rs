//! Tests for `/truongchat/sync/1` transparent gzip compression, backward compatibility,
//! zip-bomb frame cap enforcement, and automatic periodic LRU blob quota GC.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use truongchat_net_p2p::{
    BlobStoreConfig, MaintenanceConfig, NetP2pError, P2pConfig, SYNC_COMPRESS_THRESHOLD_BYTES,
    TruongP2pService, decode_sync_payload, encode_sync_payload,
};
use truongchat_protocol::{DeviceId, MAX_IPC_FRAME_BYTES, UserProfile};
use truongchat_state_crdt::{LocalIdentity, StateStore, now_ms};

#[test]
fn sync_payload_compression_roundtrip_and_compat() {
    // Small payload stays uncompressed.
    let small = vec![0x42u8; 256];
    let wire_small = encode_sync_payload(&small).expect("encode small");
    assert_eq!(wire_small, small);
    assert_eq!(decode_sync_payload(&wire_small).unwrap(), small);

    // Large compressible payload (> 4 KiB) is gzip-compressed with TCGZ magic header.
    let large = b"TruongChat monthly CRDT snapshot payload repeated ".repeat(500);
    assert!(large.len() > SYNC_COMPRESS_THRESHOLD_BYTES);
    let wire_large = encode_sync_payload(&large).expect("encode large");
    assert!(wire_large.starts_with(b"TCGZ"));
    assert!(
        wire_large.len() < large.len() / 5,
        "expected strong compression: wire={} vs raw={}",
        wire_large.len(),
        large.len()
    );
    assert_eq!(decode_sync_payload(&wire_large).unwrap(), large);

    // Backward compatibility: raw uncompressed large frame still decodes directly.
    assert_eq!(decode_sync_payload(&large).unwrap(), large);
}

#[test]
fn sync_payload_rejects_zip_bomb_exceeding_frame_cap() {
    // Construct a tiny gzip stream that expands past MAX_IPC_FRAME_BYTES.
    let oversz = vec![b'A'; MAX_IPC_FRAME_BYTES + 1024];
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&oversz).unwrap();
    let gz = enc.finish().unwrap();
    assert!(
        gz.len() < 200_000,
        "sanity check zip-bomb stays tiny on wire"
    );

    let mut frame = Vec::with_capacity(4 + gz.len());
    frame.extend_from_slice(b"TCGZ");
    frame.extend_from_slice(&gz);

    let err = decode_sync_payload(&frame).expect_err("must reject zip-bomb");
    assert!(
        matches!(err, NetP2pError::FrameTooLarge { .. }),
        "got {err:?}"
    );
}

#[tokio::test]
async fn service_maintenance_cycle_evicts_lru_blobs_and_shuts_down_cleanly() {
    let id = LocalIdentity::generate(DeviceId::generate());
    let state = Arc::new(StateStore::open_in_memory(id.peer_id()).unwrap());
    let cfg = P2pConfig {
        use_relays: false,
        blob_store: BlobStoreConfig::Memory,
        app_version: "test".into(),
    };
    let maint = MaintenanceConfig {
        enabled: true,
        gc_interval: Duration::from_secs(60),
        max_blob_bytes_per_group: 1_000,
        max_blob_age_ms: None,
    };

    let svc = TruongP2pService::start_with_maintenance(
        id.clone(),
        UserProfile {
            display_name: "MaintTester".into(),
            ..Default::default()
        },
        Arc::clone(&state),
        cfg,
        maint,
    )
    .await
    .expect("start service");

    let group = svc.create_group("GC Group".into(), None).await.unwrap();
    let db = state.db();
    let ts = now_ms();

    let (old_hash, _) = svc
        .node()
        .blobs()
        .add_bytes(
            vec![0x11u8; 700],
            &group.id,
            "application/octet-stream",
            false,
            &id.peer_id(),
            db,
        )
        .await
        .unwrap();
    // Backdate old_hash so it is strictly LRU.
    db.record_blob_access(&old_hash, &group.id, 700, ts.saturating_sub(10_000), false)
        .unwrap();
    // Override timestamp directly? record_blob_access uses MAX, so insert a newer blob instead.
    let (new_hash, _) = svc
        .node()
        .blobs()
        .add_bytes(
            vec![0x22u8; 700],
            &group.id,
            "application/octet-stream",
            false,
            &id.peer_id(),
            db,
        )
        .await
        .unwrap();
    db.record_blob_access(&new_hash, &group.id, 700, ts.saturating_add(10_000), false)
        .unwrap();

    let evicted = svc
        .run_maintenance_cycle()
        .await
        .expect("run maintenance cycle");
    assert_eq!(evicted, 1);
    assert!(db.get_blob_cache_entry(&old_hash).unwrap().is_none());
    assert!(db.get_blob_cache_entry(&new_hash).unwrap().is_some());

    svc.shutdown().await.expect("clean shutdown");
}

struct TempDirGuard(std::path::PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "truongchat_net_opt_{label}_{}",
            uuid::Uuid::now_v7()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leave_group_purges_all_files_blobs_and_shrinks_db() {
    let dir = TempDirGuard::new("purge_group");
    let id = LocalIdentity::generate(DeviceId::generate());
    let state = Arc::new(StateStore::open(&dir.0, id.peer_id()).unwrap());
    let cfg = P2pConfig {
        use_relays: false,
        blob_store: BlobStoreConfig::Disk(dir.0.join("blobs")),
        app_version: "test".into(),
    };
    let svc = TruongP2pService::start(
        id.clone(),
        UserProfile {
            display_name: "Purger".into(),
            ..Default::default()
        },
        Arc::clone(&state),
        cfg,
    )
    .await
    .expect("start service");

    let group = svc.create_group("Temp Group".into(), None).await.unwrap();
    let ch = svc.list_channels(&group.id).unwrap()[0].clone();

    // Record a prior-month message and freeze it into .archive.gz.
    let old_msg = truongchat_protocol::ChatMessage {
        id: truongchat_protocol::MessageId::generate(),
        group_id: group.id.clone(),
        channel_id: ch.id.clone(),
        author_id: id.peer_id(),
        timestamp_ms: 1_735_689_600_000, // 2025-01-01
        content: "ancient archived payload to be purged cleanly".into(),
        edited_at_ms: None,
        deleted: false,
        reply_to: None,
        attachments: Vec::new(),
        link_preview: None,
        reactions: Vec::new(),
        pinned: false,
    };
    state.record_message(&old_msg).unwrap();
    state.freeze_cold_shards("2026-01").unwrap();

    // Send 200 current messages so active .snap and SQLite DB grow noticeably.
    for i in 0..200 {
        svc.send_message(
            group.id.clone(),
            ch.id.clone(),
            format!("purgeable message #{i} with enough repeated text to allocate real pages"),
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    }
    state.flush_all_shards().unwrap();

    // Upload an encrypted attachment blob for the group.
    let (blob_hash, _) = svc
        .upload_blob_bytes(&group.id, vec![0xABu8; 8192], "application/octet-stream")
        .await
        .unwrap();
    assert!(
        state
            .db()
            .get_blob_cache_entry(&blob_hash)
            .unwrap()
            .is_some()
    );

    // Ensure shard files exist on disk before leaving.
    let shards_dir = state.shards_dir().unwrap();
    let prefix = format!("{}_", group.id);
    let before_files: Vec<_> = std::fs::read_dir(shards_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .collect();
    assert!(
        before_files.len() >= 2,
        "expected archive + active shard files before purge, got {before_files:?}"
    );

    let db_path = dir.0.join("truongchat.db");
    state.maintenance_checkpoint_with_truncate(true).unwrap();
    let db_before = std::fs::metadata(&db_path).unwrap().len();

    // Leave group -> zero orphaned files, blobs, SQLite rows, or FTS hits.
    svc.leave_group(&group.id).await.expect("leave_group");

    let after_files: Vec<_> = std::fs::read_dir(shards_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .collect();
    assert!(
        after_files.is_empty(),
        "expected ZERO orphaned shard files after leave_group, got {after_files:?}"
    );
    assert!(state.list_groups().unwrap().is_empty());
    assert!(
        state
            .search_messages(&group.id, None, "purgeable", 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        state
            .db()
            .get_blob_cache_entry(&blob_hash)
            .unwrap()
            .is_none()
    );
    assert!(state.db().list_known_peers(&group.id).unwrap().is_empty());

    let db_after = std::fs::metadata(&db_path).unwrap().len();
    println!("PURGE_DB_SHRINK before_b={db_before} after_b={db_after}");
    assert!(
        db_after < db_before,
        "DB should shrink after purge_group ({db_after} vs {db_before})"
    );

    // Blob tag should have been deleted.
    let tag_name = format!("truongchat:{}", blob_hash.as_str());
    let tags_after = svc.node().blobs().store().tags().list().await.unwrap();
    use futures_lite::StreamExt;
    let mut tags = tags_after;
    while let Some(Ok(info)) = tags.next().await {
        assert_ne!(
            info.name.as_ref(),
            tag_name.as_bytes(),
            "blob tag for purged group must be removed"
        );
    }

    svc.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_node_offline_restart_auto_catchup_and_blob_seeder_fallback() {
    let dir_a = TempDirGuard::new("node_a");
    let dir_b = TempDirGuard::new("node_b");

    let id_a = LocalIdentity::generate(DeviceId::generate());
    let id_b = LocalIdentity::generate(DeviceId::generate());

    let state_a = Arc::new(StateStore::open(&dir_a.0, id_a.peer_id()).unwrap());
    let alice = TruongP2pService::start(
        id_a.clone(),
        UserProfile {
            display_name: "Alice".into(),
            ..Default::default()
        },
        Arc::clone(&state_a),
        P2pConfig {
            use_relays: false,
            blob_store: BlobStoreConfig::Disk(dir_a.0.join("blobs")),
            app_version: "test".into(),
        },
    )
    .await
    .unwrap();

    let state_b1 = Arc::new(StateStore::open(&dir_b.0, id_b.peer_id()).unwrap());
    let bob1 = TruongP2pService::start(
        id_b.clone(),
        UserProfile {
            display_name: "Bob".into(),
            ..Default::default()
        },
        Arc::clone(&state_b1),
        P2pConfig {
            use_relays: false,
            blob_store: BlobStoreConfig::Disk(dir_b.0.join("blobs")),
            app_version: "test".into(),
        },
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(150)).await;

    let group = alice
        .create_group("Restart Squad".into(), None)
        .await
        .unwrap();
    let ch = alice.list_channels(&group.id).unwrap()[0].clone();
    let (ticket, _) = alice.create_invite_ticket(&group.id, 300).unwrap();

    let joined = tokio::time::timeout(Duration::from_secs(10), bob1.join_group_by_ticket(&ticket))
        .await
        .expect("join timeout")
        .expect("join failed");
    assert_eq!(joined.id, group.id);

    // Bob should have persisted Alice's endpoint address in SQLite known_peers.
    let known = bob1.state().db().list_known_peers(&group.id).unwrap();
    assert!(
        known.iter().any(|r| r.peer_id == id_a.peer_id()),
        "expected Alice persisted in known_peers"
    );

    // Shut Bob down completely (simulating app close / reboot).
    bob1.shutdown().await.unwrap();
    drop(bob1);
    drop(state_b1);

    // While Bob is offline, Alice sends 5 messages and uploads an encrypted blob.
    let mut sent_contents = Vec::new();
    for i in 1..=5 {
        let text = format!("offline catch-up message #{i} unique_token_{i}");
        alice
            .send_message(
                group.id.clone(),
                ch.id.clone(),
                text.clone(),
                None,
                Vec::new(),
                None,
            )
            .await
            .unwrap();
        sent_contents.push(text);
    }
    let secret_payload = b"encrypted attachment downloaded via known_peers fallback!".to_vec();
    let (blob_hash, blob_size) = alice
        .upload_blob_bytes(
            &group.id,
            secret_payload.clone(),
            "application/octet-stream",
        )
        .await
        .unwrap();

    // Restart Bob from disk with ZERO manual add_peer_addr calls.
    let state_b2 = Arc::new(StateStore::open(&dir_b.0, id_b.peer_id()).unwrap());
    let bob2 = TruongP2pService::start(
        id_b.clone(),
        UserProfile {
            display_name: "Bob".into(),
            ..Default::default()
        },
        Arc::clone(&state_b2),
        P2pConfig {
            use_relays: false,
            blob_store: BlobStoreConfig::Disk(dir_b.0.join("blobs")),
            app_version: "test".into(),
        },
    )
    .await
    .unwrap();

    // Explicitly await reconnect_persisted_groups (startup also spawns background catch-up).
    let _ = tokio::time::timeout(Duration::from_secs(10), bob2.reconnect_persisted_groups())
        .await
        .expect("reconnect timeout")
        .expect("reconnect failed");

    let (bob_msgs, _) = bob2.get_messages(&group.id, &ch.id, None, 20).unwrap();
    assert_eq!(
        bob_msgs.len(),
        5,
        "expected all 5 offline messages synced after restart, got {}",
        bob_msgs.len()
    );
    for text in &sent_contents {
        assert!(
            bob_msgs.iter().any(|m| &m.content == text),
            "missing caught-up message: {text}"
        );
    }
    // Verify FTS5 indexed the caught-up messages.
    assert_eq!(
        bob2.search_messages(&group.id, Some(&ch.id), "unique_token_5", 5)
            .unwrap()
            .len(),
        1
    );

    // Download encrypted blob with EMPTY explicit seeders -> resolves Alice via known_peers!
    let dest_path = dir_b.0.join("downloaded.bin");
    let dl_len = tokio::time::timeout(
        Duration::from_secs(10),
        bob2.download_blob(
            &group.id,
            &blob_hash,
            "secret.bin",
            &[],
            blob_size,
            Some(&dest_path),
            None,
        ),
    )
    .await
    .expect("blob fallback download timeout")
    .expect("blob fallback download failed");
    assert_eq!(dl_len, secret_payload.len() as u64);
    assert_eq!(std::fs::read(&dest_path).unwrap(), secret_payload);

    bob2.shutdown().await.unwrap();
    alice.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_endpoint_serves_media_protocol_alongside_p2p_router() {
    use truongchat_media_transport::{
        IrohMediaConfig, MediaEpochCipher, MediaTransport, PeerAccessControl, ReceivedMediaEvent,
    };
    use truongchat_net_p2p::P2pNode;
    use truongchat_protocol::VoiceDatagramPacket;

    let id_a = LocalIdentity::generate(DeviceId::generate());
    let id_b = LocalIdentity::generate(DeviceId::generate());
    let state_a = Arc::new(StateStore::open_in_memory(id_a.peer_id()).unwrap());
    let state_b = Arc::new(StateStore::open_in_memory(id_b.peer_id()).unwrap());
    let (ev_a, _) = tokio::sync::broadcast::channel(16);
    let (ev_b, _) = tokio::sync::broadcast::channel(16);

    let cfg = P2pConfig {
        use_relays: false,
        blob_store: BlobStoreConfig::Memory,
        app_version: "test".into(),
    };

    let (node_a, media_a) = P2pNode::start_with_shared_media(
        &id_a,
        cfg.clone(),
        state_a,
        ev_a,
        IrohMediaConfig {
            use_relays: false,
            ..Default::default()
        },
        Arc::new(PeerAccessControl::open()),
        Arc::new(MediaEpochCipher::default()),
    )
    .await
    .expect("node_a shared media");

    let (node_b, media_b) = P2pNode::start_with_shared_media(
        &id_b,
        cfg,
        state_b,
        ev_b,
        IrohMediaConfig {
            use_relays: false,
            ..Default::default()
        },
        Arc::new(PeerAccessControl::open()),
        Arc::new(MediaEpochCipher::default()),
    )
    .await
    .expect("node_b shared media");

    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut rx_b = media_b.take_event_rx().expect("media rx_b");

    // Verify media transport shares the exact same EndpointId as P2pNode.
    assert_eq!(media_a.endpoint().id(), node_a.endpoint_id());
    assert_eq!(media_b.endpoint().id(), node_b.endpoint_id());

    let peer_b = media_a
        .connect_peer(node_b.endpoint_addr())
        .await
        .expect("connect over /truongchat/media/1 on shared endpoint");

    // Also verify /truongchat/sync/1 works simultaneously on the exact same endpoint.
    let synced_peer = truongchat_net_p2p::perform_version_handshake(
        node_a.endpoint(),
        node_b.endpoint_addr(),
        &id_a,
        "test",
    )
    .await
    .expect("sync handshake on shared endpoint");
    assert_eq!(synced_peer.0, id_b.peer_id());

    let pkt = VoiceDatagramPacket {
        version: 1,
        flags: 0,
        epoch_id: 1,
        sequence: 7,
        timestamp_samples: 960 * 7,
        sender_ssrc: 0x1234_5678,
        opus_payload: vec![1, 2, 3, 4],
    };
    media_a
        .send_voice_datagram(&peer_b, &pkt)
        .await
        .expect("send voice datagram");

    let received = tokio::time::timeout(Duration::from_secs(5), rx_b.recv())
        .await
        .expect("voice datagram timeout")
        .expect("voice channel closed");
    match received {
        ReceivedMediaEvent::VoiceDatagram { from, packet } => {
            assert_eq!(from, id_a.peer_id());
            assert_eq!(packet.sequence, 7);
            assert_eq!(packet.opus_payload, vec![1, 2, 3, 4]);
        }
        other => panic!("unexpected media event: {other:?}"),
    }

    media_a.shutdown().await.unwrap();
    media_b.shutdown().await.unwrap();
    node_a.shutdown().await.unwrap();
    node_b.shutdown().await.unwrap();
}
