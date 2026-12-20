//! Scale, delta-journaling, LRU shard cache, prior-month archive compression, and SQLite
//! cursor/FTS5 performance verification tests.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use truongchat_protocol::{
    CapabilityMutation, ChannelId, ChannelKind, ChannelMeta, ChatMessage, DeviceId, EpochId,
    MessageId, ReactionUpdate, ShardKey, UserProfile,
};
use truongchat_state_crdt::{
    ChannelShardDoc, LocalIdentity, StateStore, StateStoreConfig, sign_capability,
    year_month_from_timestamp_ms,
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "truongchat_scale_opt_{label}_{}",
            uuid::Uuid::now_v7()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn scale_lru_compaction_freeze_and_query_latency() {
    let tmp = TempDirGuard::new("full");
    let owner = LocalIdentity::generate(DeviceId::generate());
    let cfg = StateStoreConfig {
        max_cached_shards: 4,
        compact_delta_count: 200,
        compact_delta_bytes: 256 * 1024,
        auto_freeze_prior_months: false,
    };

    let store = StateStore::open_with_config(&tmp.0, owner.peer_id(), cfg.clone())
        .expect("open state store");

    let (group, ch0, _bundle) = store
        .create_group(
            &owner,
            "Scale Test".into(),
            Some("5k+ messages across 4 months & 12 shards".into()),
            UserProfile {
                display_name: "Alice".into(),
                ..Default::default()
            },
        )
        .expect("create group");

    let mut channels = vec![ch0.id.clone()];
    for i in 1..3u32 {
        let ch = ChannelMeta {
            id: ChannelId::generate(),
            group_id: group.id.clone(),
            name: format!("room-{i}"),
            topic: None,
            kind: ChannelKind::Text,
            position: i,
            created_at_ms: 1_767_225_600_000,
            archived: false,
        };
        let cap = sign_capability(
            &owner,
            uuid::Uuid::now_v7().to_string(),
            group.id.clone(),
            EpochId::INITIAL,
            1_767_225_600_000,
            CapabilityMutation::CreateChannel {
                channel: ch.clone(),
            },
        )
        .expect("sign channel cap");
        store.apply_capability(&cap).expect("apply channel cap");
        channels.push(ch.id);
    }

    // 2026-01-01, 2026-02-01, 2026-03-01, 2026-04-01 UTC
    let month_bases: [u64; 4] = [
        1_767_225_600_000, // 2026-01
        1_769_904_000_000, // 2026-02
        1_772_323_200_000, // 2026-03
        1_775_001_600_000, // 2026-04
    ];
    let expected_yms = ["2026-01", "2026-02", "2026-03", "2026-04"];
    for (base, ym) in month_bases.iter().zip(expected_yms.iter()) {
        assert_eq!(year_month_from_timestamp_ms(*base), *ym);
    }

    // Insert 5,400 messages (450 per shard across 12 shards = 3 channels x 4 months).
    let msgs_per_shard = 450usize;
    let total_msgs = msgs_per_shard * channels.len() * month_bases.len();
    assert!(total_msgs >= 5_000);

    let mut last_msg_id_per_shard: Vec<(ShardKey, MessageId)> = Vec::new();
    let mut seq = 0usize;
    let mut target_reaction_ids = Vec::new();

    for (m_idx, &base_ts) in month_bases.iter().enumerate() {
        for (c_idx, ch_id) in channels.iter().enumerate() {
            let shard_key =
                ShardKey::new(group.id.clone(), ch_id.clone(), expected_yms[m_idx]).unwrap();
            let mut last_id = None;
            for i in 0..msgs_per_shard {
                let ts = base_ts + (i as u64) * 1_000;
                let id = MessageId::generate();
                let keyword = if i % 25 == 0 {
                    "needlequark"
                } else {
                    "conversation"
                };
                let msg = ChatMessage {
                    id: id.clone(),
                    group_id: group.id.clone(),
                    channel_id: ch_id.clone(),
                    author_id: owner.peer_id(),
                    timestamp_ms: ts,
                    content: format!(
                        "msg #{seq} room-{c_idx} {ym} {keyword}: verifying incremental delta journal compaction and monthly shallow snapshot compression",
                        ym = expected_yms[m_idx]
                    ),
                    edited_at_ms: None,
                    deleted: false,
                    reply_to: None,
                    attachments: Vec::new(),
                    link_preview: None,
                    reactions: Vec::new(),
                    pinned: false,
                };
                store.record_message(&msg).expect("record message");
                assert!(
                    store.cached_shard_count() <= cfg.max_cached_shards,
                    "LRU cache exceeded cap: {} > {}",
                    store.cached_shard_count(),
                    cfg.max_cached_shards
                );
                if m_idx == 3 && c_idx == 0 && i >= msgs_per_shard - 10 {
                    target_reaction_ids.push((ch_id.clone(), id.clone()));
                }
                last_id = Some(id);
                seq += 1;
            }
            last_msg_id_per_shard.push((shard_key, last_id.unwrap()));
        }
    }

    // Add reactions to recent messages so batched IN (...) reaction loading is exercised.
    for (ch_id, mid) in &target_reaction_ids {
        store
            .set_reaction(&ReactionUpdate {
                group_id: group.id.clone(),
                channel_id: ch_id.clone(),
                message_id: mid.clone(),
                emoji: "🔥".into(),
                emote_id: None,
                reactor_id: owner.peer_id(),
                added: true,
                timestamp_ms: month_bases[3] + 999_000,
            })
            .expect("set reaction");
    }

    let metrics = store.write_metrics();
    assert_eq!(
        metrics.delta_appends,
        (total_msgs + target_reaction_ids.len()) as u64
    );
    assert!(
        metrics.shard_evictions > 0,
        "expected LRU evictions across 12 shards with cap=4"
    );
    assert!(
        metrics.snapshot_compactions > 0,
        "expected automatic delta journal compactions"
    );
    assert!(
        metrics.snapshot_compactions < (total_msgs as u64) / 100,
        "compactions should be amortized, got {}",
        metrics.snapshot_compactions
    );

    // Measure raw snapshot size for a prior-month shard before freezing.
    let jan_shard =
        ShardKey::new(group.id.clone(), channels[0].clone(), "2026-01").expect("jan shard");
    let raw_jan_snap = store
        .get_or_load_shard(&jan_shard)
        .expect("load jan shard")
        .export_snapshot()
        .expect("export raw jan snap");
    let jan_expected_count = store
        .get_or_load_shard(&jan_shard)
        .unwrap()
        .list_messages()
        .len();
    assert_eq!(jan_expected_count, msgs_per_shard);

    // Freeze all prior months (< 2026-04) into gzip-compressed ShallowSnapshots.
    let frozen_count = store
        .freeze_cold_shards("2026-04")
        .expect("freeze cold shards");
    assert_eq!(
        frozen_count, 9,
        "expected 3 channels x 3 prior months frozen"
    );

    let shards_dir = store.shards_dir().expect("shards dir");
    let jan_archive_path = shards_dir.join(format!("{}.archive.gz", jan_shard.storage_key()));
    let jan_snap_path = shards_dir.join(format!("{}.snap", jan_shard.storage_key()));
    let jan_delta_path = shards_dir.join(format!("{}.delta.log", jan_shard.storage_key()));
    assert!(jan_archive_path.exists(), "archive.gz must exist");
    assert!(!jan_snap_path.exists(), "redundant .snap must be removed");
    assert!(
        !jan_delta_path.exists(),
        "redundant .delta.log must be removed"
    );

    let archive_bytes = fs::read(&jan_archive_path).expect("read archive.gz");
    let compression_ratio = raw_jan_snap.len() as f64 / archive_bytes.len().max(1) as f64;
    assert!(
        compression_ratio > 3.0,
        "expected >3x compression ratio, got {compression_ratio:.2}x (raw={} B, gz={} B)",
        raw_jan_snap.len(),
        archive_bytes.len()
    );

    // Verify archived shard reloads cleanly from disk with 100% lossless state.
    let reloaded_jan = ChannelShardDoc::from_archived_shallow_snapshot(
        jan_shard.clone(),
        Some(&owner.peer_id()),
        &archive_bytes,
    )
    .expect("reload archived jan shard");
    assert_eq!(reloaded_jan.list_messages().len(), msgs_per_shard);

    // Run maintenance checkpoint (WAL + FTS5 optimize + PRAGMA optimize).
    store
        .maintenance_checkpoint()
        .expect("maintenance checkpoint");

    // Measure batched cursor pagination latency.
    let t_page = Instant::now();
    let (page1, has_more1) = store
        .get_messages(&group.id, &channels[0], None, 50)
        .expect("page 1");
    let (page2, has_more2) = store
        .get_messages(&group.id, &channels[0], Some(page1[0].timestamp_ms), 50)
        .expect("page 2");
    let page_elapsed = t_page.elapsed();
    assert_eq!(page1.len(), 50);
    assert!(has_more1);
    assert_eq!(page2.len(), 50);
    assert!(has_more2);
    assert!(
        page1.iter().any(|m| !m.reactions.is_empty()),
        "expected batched reactions on latest page"
    );
    assert!(
        page_elapsed.as_millis() < 15,
        "expected pagination <15ms, got {:?}",
        page_elapsed
    );

    // Measure FTS5 search latency across 5,400 indexed messages.
    let t_fts = Instant::now();
    let hits = store
        .search_messages(&group.id, None, "needlequark", 50)
        .expect("fts5 search");
    let fts_elapsed = t_fts.elapsed();
    assert_eq!(hits.len(), 50);
    assert!(
        fts_elapsed.as_millis() < 15,
        "expected FTS5 search <15ms, got {:?}",
        fts_elapsed
    );

    // Append a simulated truncated tail frame to an active April shard's delta log and reopen store.
    let apr_shard =
        ShardKey::new(group.id.clone(), channels[0].clone(), "2026-04").expect("apr shard");
    let apr_delta_path = shards_dir.join(format!("{}.delta.log", apr_shard.storage_key()));
    {
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&apr_delta_path)
            .expect("open apr delta log");
        // Claim a 9999-byte frame, only write 3 bytes.
        f.write_all(&9999u32.to_le_bytes()).unwrap();
        f.write_all(&[1, 2, 3]).unwrap();
    }
    drop(store);

    // Reopen and verify lossless recovery (both archived Jan shard and compacted+tail-delta Apr shard).
    let reopened =
        StateStore::open_with_config(&tmp.0, owner.peer_id(), cfg).expect("reopen state store");
    let jan_msgs = reopened
        .get_or_load_shard(&jan_shard)
        .expect("reload frozen jan")
        .list_messages();
    assert_eq!(jan_msgs.len(), msgs_per_shard);

    let apr_msgs = reopened
        .get_or_load_shard(&apr_shard)
        .expect("reload apr with tail deltas")
        .list_messages();
    assert_eq!(apr_msgs.len(), msgs_per_shard);
    let apr_last = &last_msg_id_per_shard
        .iter()
        .find(|(sk, _)| sk == &apr_shard)
        .unwrap()
        .1;
    assert!(
        apr_msgs.iter().any(|m| &m.id == apr_last),
        "tail-delta message missing after reopen"
    );

    let avg_delta_b = metrics.delta_bytes_written / metrics.delta_appends.max(1);
    let total_written_mb =
        (metrics.delta_bytes_written + metrics.snapshot_bytes_written) as f64 / (1024.0 * 1024.0);
    println!(
        "SCALE_OPT_METRICS msgs={total_msgs} deltas={} avg_delta_b={avg_delta_b} compactions={} snap_bytes={} total_written_mb={total_written_mb:.2} evictions={} frozen={frozen_count} jan_raw_b={} jan_gz_b={} ratio={compression_ratio:.2}x page_ms={:.3} fts_ms={:.3}",
        metrics.delta_appends,
        metrics.snapshot_compactions,
        metrics.snapshot_bytes_written,
        metrics.shard_evictions,
        raw_jan_snap.len(),
        archive_bytes.len(),
        page_elapsed.as_secs_f64() * 1000.0,
        fts_elapsed.as_secs_f64() * 1000.0,
    );
}

#[test]
fn compressed_active_snap_ratio_and_legacy_uncompressed_compat() {
    let tmp = TempDirGuard::new("compressed_snap");
    let owner = LocalIdentity::generate(DeviceId::generate());
    let cfg = StateStoreConfig {
        max_cached_shards: 4,
        compact_delta_count: 500,
        compact_delta_bytes: 1024 * 1024,
        auto_freeze_prior_months: false,
    };

    let store = StateStore::open_with_config(&tmp.0, owner.peer_id(), cfg.clone()).unwrap();
    let (group, ch, _bundle) = store
        .create_group(
            &owner,
            "Snap Test".into(),
            None,
            UserProfile {
                display_name: "Alice".into(),
                ..Default::default()
            },
        )
        .unwrap();

    let base_ts = 1_775_001_600_000u64; // 2026-04-01
    let shard_key = ShardKey::new(group.id.clone(), ch.id.clone(), "2026-04").unwrap();
    for i in 0..450u64 {
        let msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group.id.clone(),
            channel_id: ch.id.clone(),
            author_id: owner.peer_id(),
            timestamp_ms: base_ts + i * 1000,
            content: format!(
                "message #{i} room-0 2026-04 conversation: testing fast gzip compression of active Loro shard snapshots on disk for TruongChat scale"
            ),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
            reactions: Vec::new(),
            pinned: false,
        };
        store.record_message(&msg).unwrap();
    }

    let raw_snap = store
        .get_or_load_shard(&shard_key)
        .unwrap()
        .export_snapshot()
        .unwrap();
    store.compact_shard(&shard_key).unwrap();

    let snap_path = store
        .shards_dir()
        .unwrap()
        .join(format!("{}.snap", shard_key.storage_key()));
    let disk_bytes = fs::read(&snap_path).expect("read compressed .snap");
    assert!(
        disk_bytes.starts_with(b"TCSG"),
        "expected TCSG compressed snapshot header"
    );
    let ratio = raw_snap.len() as f64 / disk_bytes.len().max(1) as f64;
    let frozen_bytes = store.archive_shard(&shard_key).unwrap();
    let frozen_ratio = raw_snap.len() as f64 / frozen_bytes.len().max(1) as f64;
    println!(
        "SNAP_COMPRESS_BENCH raw_b={} active_gz_fast_b={} active_ratio={ratio:.2}x archive_gz_default_b={} archive_ratio={frozen_ratio:.2}x",
        raw_snap.len(),
        disk_bytes.len(),
        frozen_bytes.len(),
    );
    // Active .snap keeps full Loro oplog history (higher entropy from UUIDv7 ops) compressed with fast gzip (~1.9x+).
    // Frozen ShallowSnapshot archive strips history + default gzip (>3x).
    assert!(
        ratio > 1.7,
        "expected >1.7x compression on active .snap (fast gzip over full Loro oplog), got {ratio:.2}x (raw={} B, compressed={} B)",
        raw_snap.len(),
        disk_bytes.len()
    );
    assert!(
        frozen_ratio > 3.0,
        "expected >3.0x compression on archived ShallowSnapshot, got {frozen_ratio:.2}x"
    );
    drop(store);

    // Reload compressed .snap cleanly (write it back since archive_shard replaced it with .archive.gz).
    let archive_path = store_archive_path(&tmp.0, &shard_key);
    let _ = fs::remove_file(&archive_path);
    fs::write(&snap_path, &disk_bytes).unwrap();
    let reopened = StateStore::open_with_config(&tmp.0, owner.peer_id(), cfg.clone()).unwrap();
    assert_eq!(
        reopened
            .get_or_load_shard(&shard_key)
            .unwrap()
            .list_messages()
            .len(),
        450
    );
    drop(reopened);

    // Backward-compat: overwrite .snap with raw legacy uncompressed Loro snapshot bytes.
    fs::write(&snap_path, &raw_snap).unwrap();
    let reopened_legacy = StateStore::open_with_config(&tmp.0, owner.peer_id(), cfg).unwrap();
    assert_eq!(
        reopened_legacy
            .get_or_load_shard(&shard_key)
            .unwrap()
            .list_messages()
            .len(),
        450
    );
}

fn store_archive_path(data_dir: &std::path::Path, shard_key: &ShardKey) -> PathBuf {
    data_dir
        .join("shards")
        .join(format!("{}.archive.gz", shard_key.storage_key()))
}

#[test]
fn storage_audit_1000_messages_disk_footprint() {
    let tmp = TempDirGuard::new("audit1k");
    let owner = LocalIdentity::generate(DeviceId::generate());
    let cfg = StateStoreConfig {
        max_cached_shards: 4,
        compact_delta_count: 200,
        compact_delta_bytes: 256 * 1024,
        auto_freeze_prior_months: false,
    };
    let store = StateStore::open_with_config(&tmp.0, owner.peer_id(), cfg).expect("open store");
    let (group, ch0, _) = store
        .create_group(
            &owner,
            "Storage Audit".into(),
            None,
            UserProfile {
                display_name: "Alice".into(),
                ..Default::default()
            },
        )
        .expect("create group");

    let base_ts = 1_767_225_600_000u64; // 2026-01
    let shard_key = ShardKey::new(group.id.clone(), ch0.id.clone(), "2026-01").unwrap();
    for i in 0..1_000usize {
        let msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group.id.clone(),
            channel_id: ch0.id.clone(),
            author_id: owner.peer_id(),
            timestamp_ms: base_ts + (i as u64) * 1_000,
            content: format!(
                "Message #{i}: Hey everyone, checking out our P2P encrypted sync speed and storage efficiency across devices!"
            ),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
            reactions: Vec::new(),
            pinned: false,
        };
        store.record_message(&msg).expect("record message");
    }
    store.flush_all_shards().expect("flush");
    store
        .maintenance_checkpoint_with_truncate(true)
        .expect("checkpoint");

    let snap_path = tmp
        .0
        .join("shards")
        .join(format!("{}.snap", shard_key.storage_key()));
    let snap_bytes = fs::metadata(&snap_path).unwrap().len();
    let db_bytes_active = dir_sqlite_bytes(&tmp.0);
    println!(
        "AUDIT active_1000: snap={snap_bytes} B, sqlite={db_bytes_active} B, total={} B",
        snap_bytes + db_bytes_active
    );

    let archive = store.archive_shard(&shard_key).expect("archive shard");
    store
        .maintenance_checkpoint_with_truncate(true)
        .expect("checkpoint after archive");
    let archive_path = store_archive_path(&tmp.0, &shard_key);
    let archive_bytes = fs::metadata(&archive_path).unwrap().len();
    let db_bytes_archived = dir_sqlite_bytes(&tmp.0);
    let sqlite_snap_row = store
        .db()
        .load_crdt_snapshot(&shard_key.storage_key())
        .expect("query crdt_snapshots");
    println!(
        "AUDIT archived_1000: archive_file={archive_bytes} B, archive_ret={} B, sqlite={db_bytes_archived} B, total={} B, sqlite_dup_present={}",
        archive.len(),
        archive_bytes + db_bytes_archived,
        sqlite_snap_row.is_some()
    );
    assert!(
        sqlite_snap_row.is_none(),
        "disk-backed store must not duplicate archived shard in SQLite crdt_snapshots"
    );

    // Verify expired issued_invites are pruned by maintenance_checkpoint_with_truncate.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let expired_digest = [0x11u8; 32];
    let live_digest = [0x22u8; 32];
    store
        .db()
        .store_invite_secret_digest(
            &group.id,
            &expired_digest,
            now_ms.saturating_sub(1_000),
            now_ms.saturating_sub(5_000),
        )
        .expect("insert expired invite");
    store
        .db()
        .store_invite_secret_digest(&group.id, &live_digest, now_ms + 60_000, now_ms)
        .expect("insert live invite");
    // Re-insert expired row bypassing store_invite_secret_digest's own cleanup so we test maintenance pruning directly.
    store
        .db()
        .store_invite_secret_digest(&group.id, &expired_digest, now_ms.saturating_sub(1_000), 0)
        .expect("seed expired invite");
    store
        .maintenance_checkpoint_with_truncate(true)
        .expect("maintenance checkpoint");
    assert!(
        store
            .db()
            .verify_invite_secret_digest(&group.id, &live_digest, now_ms)
            .expect("verify live invite"),
        "live invite must survive maintenance pruning"
    );
    assert!(
        !store
            .db()
            .verify_invite_secret_digest(&group.id, &expired_digest, 0)
            .expect("verify expired invite gone"),
        "expired invite must be pruned by maintenance_checkpoint_with_truncate"
    );
}

fn dir_sqlite_bytes(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".db") || name.ends_with(".db-wal") || name.ends_with(".db-shm") {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}
