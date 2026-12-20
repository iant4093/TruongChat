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
