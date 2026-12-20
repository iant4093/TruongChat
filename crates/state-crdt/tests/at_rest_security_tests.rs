use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use truongchat_protocol::{
    AttachmentMeta, BlobHash, ChannelId, ChannelKind, ChannelMeta, ChatMessage, DeviceId, GroupId,
    LinkPreview, MessageId, PeerId, ShardKey, UserProfile,
};
use truongchat_state_crdt::{
    AppVault, DEFAULT_STORAGE_KEY_ACCOUNT, EpochKey, KnownPeerRecord, LocalIdentity,
    MemorySecretStore, STORAGE_KEY_SERVICE, SecretStore, StateDb, StateStore, StateStoreConfig,
    StorageKey, VaultKdfParams, brute_force_cooldown_ms, compute_safety_number,
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::now_v7()));
        fs::create_dir_all(&dir).expect("create tempdir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn collect_all_files(root: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_all_files(&p, out);
            } else if p.is_file() {
                out.push(p);
            }
        }
    }
}

fn assert_no_plaintext_on_disk(root: &Path, secrets: &[&str]) -> (usize, u64) {
    let mut files = Vec::new();
    collect_all_files(root, &mut files);
    assert!(
        !files.is_empty(),
        "expected at least one file under {}",
        root.display()
    );
    let mut total_bytes = 0u64;
    for path in &files {
        let bytes = fs::read(path).expect("read file for raw scan");
        total_bytes += bytes.len() as u64;
        for secret in secrets {
            let needle = secret.as_bytes();
            let found = bytes.windows(needle.len()).any(|w| w == needle);
            assert!(
                !found,
                "PLAINTEXT LEAK DETECTED: secret `{secret}` found in raw bytes of {}",
                path.display()
            );
        }
    }
    (files.len(), total_bytes)
}

fn count_secret_hits_on_disk(root: &Path, secret: &str) -> usize {
    let mut files = Vec::new();
    collect_all_files(root, &mut files);
    let needle = secret.as_bytes();
    let mut hits = 0usize;
    for path in files {
        let bytes = fs::read(path).expect("read file");
        hits += bytes.windows(needle.len()).filter(|w| *w == needle).count();
    }
    hits
}

fn make_profile(name: &str) -> UserProfile {
    UserProfile {
        display_name: name.into(),
        ..Default::default()
    }
}

#[test]
fn raw_disk_byte_scan_proves_zero_plaintext_on_disk() {
    let dir = TempDirGuard::new("tc_at_rest_scan");
    let key = StorageKey::generate();
    let id = LocalIdentity::generate(DeviceId::generate());

    let secret_msg = "SUPER_SECRET_AT_REST_MSG_7731";
    let secret_topic = "CONFIDENTIAL_TOPIC_9918";
    let secret_desc = "TOP_SECRET_GROUP_DESC_5542";
    let secret_file = "secret_tax_return.pdf";
    let secret_preview_url = "https://private.internal/payroll-2026";
    let secret_relay = "https://secret-relay.internal.example";
    let secret_addr = "10.99.88.77:54321";

    let group_id: GroupId;
    let channel_id: ChannelId;
    let cold_channel_id = ChannelId::generate();
    let hot_ts = 1_767_225_600_000u64; // 2026-01-01
    let cold_ts = 1_735_689_600_000u64; // 2025-01-01

    {
        let cfg = StateStoreConfig {
            compact_delta_count: 100,
            auto_freeze_prior_months: false,
            ..Default::default()
        };
        let store =
            StateStore::open_with_config_and_key(dir.path(), id.peer_id(), cfg, key.clone())
                .expect("open encrypted store");
        assert!(store.is_encrypted_at_rest());
        assert!(store.db().is_encrypted());

        let (group, default_ch, _) = store
            .create_group(
                &id,
                "Vault Group".into(),
                Some(secret_desc.into()),
                make_profile("Alice"),
            )
            .expect("create group");
        group_id = group.id.clone();
        channel_id = default_ch.id.clone();

        // Update channel topic to a secret string.
        store
            .db()
            .upsert_channel(&ChannelMeta {
                id: channel_id.clone(),
                group_id: group_id.clone(),
                name: default_ch.name,
                topic: Some(secret_topic.into()),
                kind: ChannelKind::Text,
                position: 0,
                created_at_ms: hot_ts,
                archived: false,
            })
            .expect("upsert secret topic");
        store
            .db()
            .upsert_channel(&ChannelMeta {
                id: cold_channel_id.clone(),
                group_id: group_id.clone(),
                name: "archive".into(),
                topic: Some(format!("{secret_topic}_COLD")),
                kind: ChannelKind::Text,
                position: 1,
                created_at_ms: cold_ts,
                archived: false,
            })
            .expect("upsert cold channel");

        // Store secret known peer hints.
        store
            .db()
            .upsert_known_peer(&KnownPeerRecord {
                group_id: group_id.clone(),
                peer_id: PeerId("peer-bob".into()),
                relay_url: Some(secret_relay.into()),
                direct_addrs: vec![secret_addr.into()],
                last_seen_ms: truongchat_state_crdt::now_ms(),
            })
            .expect("upsert known peer");

        // Insert active message with secret content, attachment filename, and link preview.
        let msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
            author_id: id.peer_id(),
            timestamp_ms: hot_ts,
            content: format!("Please review {secret_msg} before Monday."),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: vec![AttachmentMeta {
                blob_hash: BlobHash("deadbeef".repeat(8)),
                filename: secret_file.into(),
                mime_type: "application/pdf".into(),
                size_bytes: 42_000,
                width: None,
                height: None,
                blurhash: None,
                thumb_blob_hash: None,
                seeder_count: 1,
            }],
            link_preview: Some(LinkPreview {
                url: secret_preview_url.into(),
                title: Some("Confidential Payroll".into()),
                description: None,
                site_name: None,
                thumb_data_url: None,
            }),
            reactions: Vec::new(),
            pinned: false,
        };
        let (hot_shard, _) = store.record_message(&msg).expect("record hot msg");

        // Second message left in uncompacted delta log on a separate channel.
        let delta_ch = ChannelId::generate();
        let delta_msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group_id.clone(),
            channel_id: delta_ch,
            author_id: id.peer_id(),
            timestamp_ms: hot_ts + 1000,
            content: format!("Delta log secret {secret_msg}"),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
            reactions: Vec::new(),
            pinned: false,
        };
        store.record_message(&delta_msg).expect("record delta msg");

        // Compact active shard to `.snap` and freeze cold shard to `.archive.gz`.
        store.compact_shard(&hot_shard).expect("compact hot shard");

        let cold_msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group_id.clone(),
            channel_id: cold_channel_id.clone(),
            author_id: id.peer_id(),
            timestamp_ms: cold_ts,
            content: format!("Archived secret {secret_msg} {secret_file}"),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
            reactions: Vec::new(),
            pinned: false,
        };
        let (cold_shard, _) = store.record_message(&cold_msg).expect("record cold msg");
        store.archive_shard(&cold_shard).expect("freeze cold shard");

        // Store a known raw epoch key and verify its raw bytes do not appear on disk either.
        let epoch_key = EpochKey::from_bytes(*b"EPOCH_KEY_RAW_SECRET_MATERIAL_42");
        store
            .db()
            .store_epoch_key(
                &group_id,
                truongchat_protocol::EpochId(2),
                &epoch_key,
                hot_ts,
            )
            .expect("store epoch key");

        store
            .maintenance_checkpoint_with_truncate(true)
            .expect("checkpoint truncate");

        // Confirm zero on-disk `main.messages_fts` exists.
        let raw_conn = rusqlite::Connection::open(dir.path().join("truongchat.db")).unwrap();
        let disk_fts_count: i64 = raw_conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'messages_fts%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(disk_fts_count, 0, "no messages_fts tables allowed on disk");
    }

    // Raw byte scan across EVERY SINGLE FILE under data_dir.
    let (file_count, total_bytes) = assert_no_plaintext_on_disk(
        dir.path(),
        &[
            secret_msg,
            secret_topic,
            secret_desc,
            secret_file,
            secret_preview_url,
            secret_relay,
            secret_addr,
            "EPOCH_KEY_RAW_SECRET_MATERIAL_42",
        ],
    );
    println!("RAW_DISK_SCAN_CLEAN files={file_count} total_bytes={total_bytes} plaintext_hits=0");

    // Ensure shard files of all 3 types actually existed and were scanned.
    let mut files = Vec::new();
    collect_all_files(dir.path(), &mut files);
    assert!(files.iter().any(|p| p.to_string_lossy().ends_with(".snap")));
    assert!(
        files
            .iter()
            .any(|p| p.to_string_lossy().ends_with(".delta.log"))
    );
    assert!(
        files
            .iter()
            .any(|p| p.to_string_lossy().ends_with(".archive.gz"))
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for f in &files {
            if f.file_name().and_then(|n| n.to_str()) == Some("truongchat.db")
                || f.to_string_lossy().ends_with(".snap")
                || f.to_string_lossy().ends_with(".delta.log")
                || f.to_string_lossy().ends_with(".archive.gz")
            {
                let mode = fs::metadata(f).unwrap().permissions().mode() & 0o777;
                assert_eq!(
                    mode,
                    0o600,
                    "expected 0600 on {}, got {mode:o}",
                    f.display()
                );
            }
        }
    }

    // Wrong key MUST fail closed on reopen.
    let wrong_key = StorageKey::generate();
    assert!(
        StateStore::open_encrypted(dir.path(), id.peer_id(), wrong_key).is_err(),
        "opening encrypted store with wrong StorageKey must fail"
    );

    // Reopen with correct StorageKey and verify decrypted reads + :memory: FTS5 search.
    let reopened =
        StateStore::open_encrypted(dir.path(), id.peer_id(), key).expect("reopen encrypted");
    let (msgs, _) = reopened
        .get_messages(&group_id, &channel_id, None, 50)
        .expect("get decrypted messages");
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].content.contains(secret_msg));
    assert_eq!(msgs[0].attachments[0].filename, secret_file);
    assert_eq!(
        msgs[0].link_preview.as_ref().unwrap().url,
        secret_preview_url
    );

    let hits = reopened
        .search_messages(&group_id, None, secret_msg, 10)
        .expect("search encrypted :memory: fts5");
    assert_eq!(hits.len(), 3);

    let channels = reopened.list_channels(&group_id).expect("list channels");
    assert!(
        channels
            .iter()
            .any(|c| c.topic.as_deref() == Some(secret_topic))
    );

    let peers = reopened
        .db()
        .list_known_peers(&group_id)
        .expect("list peers");
    assert_eq!(peers[0].relay_url.as_deref(), Some(secret_relay));
    assert_eq!(peers[0].direct_addrs, vec![secret_addr.to_owned()]);

    // Confirm shard files remain decryptable via Loro reload.
    let cold_shard_key = ShardKey::new(group_id.clone(), cold_channel_id, "2025-01").unwrap();
    let loaded_cold = reopened
        .get_or_load_shard(&cold_shard_key)
        .expect("load encrypted archive shard");
    assert_eq!(loaded_cold.list_messages().len(), 1);
}

#[test]
fn legacy_v107_upgrade_migrates_losslessly_and_scrubs_disk() {
    let dir = TempDirGuard::new("tc_legacy_migrate");
    let id = LocalIdentity::generate(DeviceId::generate());
    let legacy_msg = "LEGACY_PLAINTEXT_8821";
    let legacy_topic = "LEGACY_TOPIC_4412";
    let legacy_file = "legacy_secret_file.pdf";
    let group_id: GroupId;
    let channel_id: ChannelId;
    let ts = 1_767_225_600_000u64;

    // 1. Write legacy unencrypted v1.0.7 StateStore (SQLite plaintext + on-disk FTS5 + raw shards).
    {
        let store = StateStore::open(dir.path(), id.peer_id()).expect("open legacy store");
        let (group, ch, _) = store
            .create_group(
                &id,
                "Legacy Group".into(),
                Some(legacy_topic.into()),
                make_profile("Alice"),
            )
            .expect("create group");
        group_id = group.id;
        channel_id = ch.id;
        let msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
            author_id: id.peer_id(),
            timestamp_ms: ts,
            content: format!("Hello from v1.0.7 with {legacy_msg}"),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: vec![AttachmentMeta {
                blob_hash: BlobHash("11".repeat(32)),
                filename: legacy_file.into(),
                mime_type: "application/pdf".into(),
                size_bytes: 1234,
                width: None,
                height: None,
                blurhash: None,
                thumb_blob_hash: None,
                seeder_count: 1,
            }],
            link_preview: None,
            reactions: Vec::new(),
            pinned: false,
        };
        let (sk, _) = store.record_message(&msg).expect("record legacy msg");
        store.compact_shard(&sk).expect("compact legacy shard");
        store
            .maintenance_checkpoint_with_truncate(true)
            .expect("checkpoint");
    }

    // Confirm legacy store actually had plaintext on disk before upgrade.
    assert!(
        count_secret_hits_on_disk(dir.path(), legacy_msg) > 0,
        "sanity check: legacy unencrypted store should contain plaintext"
    );

    // 2. Reopen with encryption-at-rest: triggers automatic in-place migration + VACUUM.
    let key = StorageKey::generate();
    {
        let migrated = StateStore::open_encrypted(dir.path(), id.peer_id(), key.clone())
            .expect("migrate to encrypted");
        migrated
            .maintenance_checkpoint_with_truncate(true)
            .expect("checkpoint post-migration");

        let hits = migrated
            .search_messages(&group_id, Some(&channel_id), legacy_msg, 10)
            .expect("search migrated");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.attachments[0].filename, legacy_file);

        let group = migrated.db().get_group(&group_id).unwrap().unwrap();
        assert_eq!(group.description.as_deref(), Some(legacy_topic));
    }

    // 3. Raw disk scan MUST find 0 occurrences of any legacy secret across all files.
    assert_no_plaintext_on_disk(dir.path(), &[legacy_msg, legacy_topic, legacy_file]);

    let raw_conn = rusqlite::Connection::open(dir.path().join("truongchat.db")).unwrap();
    let disk_fts: i64 = raw_conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'messages_fts%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(disk_fts, 0, "legacy on-disk messages_fts must be dropped");
}

#[test]
fn app_vault_lifecycle_and_bruteforce_backoff() {
    let dir = TempDirGuard::new("tc_app_vault");
    let secret_store = MemorySecretStore::new();
    let kdf = VaultKdfParams::for_tests();

    // 1. Transparent mode (passcode OFF): auto-generates random StorageKey in secret_store.
    let mut vault =
        AppVault::open_with_kdf(dir.path(), DEFAULT_STORAGE_KEY_ACCOUNT, kdf).expect("open vault");
    let original_key = vault
        .load_or_init_transparent(&secret_store)
        .expect("init transparent key");
    assert_eq!(format!("{original_key:?}"), "StorageKey([REDACTED])");

    let status = vault.status(false);
    assert!(!status.enabled);
    assert!(!status.locked);
    assert!(status.storage_encrypted_at_rest);
    assert!(
        secret_store
            .get(STORAGE_KEY_SERVICE, DEFAULT_STORAGE_KEY_ACCOUNT)
            .unwrap()
            .is_some()
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(vault.vault_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "vault.json must have 0600 permissions");
    }

    // 2. Minimum passcode validation.
    let err = vault
        .enable_passcode("123", 15, &secret_store)
        .expect_err("short passcode must fail");
    assert!(
        err.to_string()
            .contains("Passcode must be at least 4 characters."),
        "unexpected error: {err}"
    );

    // 3. Enable passcode -> wraps key with Argon2id, removes key from secret_store.
    vault
        .enable_passcode("correct-horse-99", 15, &secret_store)
        .expect("enable passcode");
    assert!(
        secret_store
            .get(STORAGE_KEY_SERVICE, DEFAULT_STORAGE_KEY_ACCOUNT)
            .unwrap()
            .is_none(),
        "enable_passcode must delete raw StorageKey from OS keychain"
    );
    assert!(
        vault.load_or_init_transparent(&secret_store).is_err(),
        "transparent open must fail closed when passcode is enabled"
    );

    // Verify progressive cooldown curve values.
    assert_eq!(brute_force_cooldown_ms(0), 0);
    assert_eq!(brute_force_cooldown_ms(2), 0);
    assert_eq!(brute_force_cooldown_ms(3), 1_000);
    assert_eq!(brute_force_cooldown_ms(4), 2_000);
    assert_eq!(brute_force_cooldown_ms(5), 4_000);
    assert_eq!(brute_force_cooldown_ms(6), 8_000);
    assert_eq!(brute_force_cooldown_ms(7), 15_000);
    assert_eq!(brute_force_cooldown_ms(8), 30_000);
    assert_eq!(brute_force_cooldown_ms(12), 60_000);

    // 4. Wrong passcode triggers progressive cooldown after 3+ failures.
    let mut now = 1_000_000u64;
    for attempt in 1..=3 {
        assert!(vault.unlock_at("wrong", now).is_err());
        let st = vault.status_at(true, now);
        assert_eq!(st.failed_attempts, attempt);
        if attempt < 3 {
            assert_eq!(st.retry_after_ms, 0);
        } else {
            assert_eq!(st.retry_after_ms, 1_000);
        }
    }

    // Attempting correct passcode during active cooldown must still be blocked.
    assert!(vault.unlock_at("correct-horse-99", now + 500).is_err());

    // After 1s cooldown expires, 4th wrong attempt triggers 2s cooldown.
    now += 1_000;
    assert!(vault.unlock_at("wrong-again", now).is_err());
    assert_eq!(vault.status_at(true, now).failed_attempts, 4);
    assert_eq!(vault.status_at(true, now).retry_after_ms, 2_000);

    // Reopen vault from disk to verify failed_attempts + cooldown persisted.
    let mut reopened =
        AppVault::open_with_kdf(dir.path(), DEFAULT_STORAGE_KEY_ACCOUNT, kdf).expect("reopen");
    assert_eq!(reopened.status_at(true, now).failed_attempts, 4);
    assert_eq!(reopened.status_at(true, now).retry_after_ms, 2_000);

    // 5. Correct passcode after cooldown unlocks exact same StorageKey & resets failures.
    now += 2_000;
    let unlocked = reopened
        .unlock_at("correct-horse-99", now)
        .expect("unlock with valid passcode");
    assert_eq!(unlocked.as_bytes(), original_key.as_bytes());
    let st = reopened.status_at(false, now);
    assert!(st.enabled);
    assert!(!st.locked);
    assert_eq!(st.failed_attempts, 0);
    assert_eq!(st.retry_after_ms, 0);

    // 6. Change passcode re-wraps the SAME StorageKey instantaneously.
    reopened
        .change_passcode_at("correct-horse-99", "new-pass-4242", now)
        .expect("change passcode");
    assert!(reopened.unlock_at("correct-horse-99", now).is_err());
    let after_change = reopened
        .unlock_at("new-pass-4242", now)
        .expect("unlock new passcode");
    assert_eq!(after_change.as_bytes(), original_key.as_bytes());

    // 7. Update auto-lock minutes.
    reopened.set_auto_lock_minutes(30).expect("set auto-lock");
    assert_eq!(reopened.auto_lock_minutes(), 30);
    assert!(reopened.set_auto_lock_minutes(2000).is_err());

    // 8. Disable passcode restores exact StorageKey to OS secret store.
    reopened
        .disable_passcode_at("new-pass-4242", &secret_store, now)
        .expect("disable passcode");
    let restored = secret_store
        .get(STORAGE_KEY_SERVICE, DEFAULT_STORAGE_KEY_ACCOUNT)
        .unwrap()
        .expect("restored key in secret store");
    assert_eq!(restored.as_slice(), original_key.as_bytes());
    assert!(!reopened.is_passcode_enabled());
}

#[test]
fn safety_number_symmetry_and_verification_persistence() {
    let dir = TempDirGuard::new("tc_safety_numbers");
    let alice = LocalIdentity::generate(DeviceId::generate()).peer_id();
    let bob = LocalIdentity::generate(DeviceId::generate()).peer_id();

    let (fp_ab, groups_ab) = compute_safety_number(&alice, &bob);
    let (fp_ba, groups_ba) = compute_safety_number(&bob, &alice);
    assert_eq!(fp_ab, fp_ba, "safety number must be symmetric");
    assert_eq!(groups_ab, groups_ba);
    assert_eq!(groups_ab.len(), 12);
    assert!(
        groups_ab
            .iter()
            .all(|g| g.len() == 5 && g.bytes().all(|b| b.is_ascii_digit()))
    );

    let key = StorageKey::generate();
    let db_path = dir.path().join("safety.db");
    {
        let db = StateDb::open_encrypted(&db_path, key.clone()).expect("open db");
        let initial = db.get_peer_safety_number(&alice, &bob).unwrap();
        assert!(!initial.verified);
        assert!(initial.verified_at_ms.is_none());
        assert_eq!(initial.fingerprint, fp_ab);

        let verified = db.set_peer_verified(&alice, &bob, true).unwrap();
        assert!(verified.verified);
        assert!(verified.verified_at_ms.is_some());
    }

    // Persisted across reopen.
    let db = StateDb::open_encrypted(&db_path, key).expect("reopen db");
    assert!(db.get_peer_safety_number(&alice, &bob).unwrap().verified);

    // If local/remote identity changes (e.g. key rebind), verified evaluates to false!
    let bob_rebound = LocalIdentity::generate(DeviceId::generate()).peer_id();
    assert!(
        !db.get_peer_safety_number(&alice, &bob_rebound)
            .unwrap()
            .verified
    );

    // Unverify cleanly.
    let cleared = db.set_peer_verified(&alice, &bob, false).unwrap();
    assert!(!cleared.verified);
    assert!(cleared.verified_at_ms.is_none());
    assert!(!db.get_peer_safety_number(&alice, &bob).unwrap().verified);
}

#[test]
fn encrypted_unlock_and_memory_fts5_benchmark_2000_msgs() {
    let dir = TempDirGuard::new("tc_bench_2000");
    let key = StorageKey::generate();
    let id = LocalIdentity::generate(DeviceId::generate());
    let group_id: GroupId;
    let channel_id: ChannelId;
    let base_ts = 1_767_225_600_000u64;

    {
        let store =
            StateStore::open_encrypted(dir.path(), id.peer_id(), key.clone()).expect("open");
        let (group, ch, _) = store
            .create_group(&id, "Perf".into(), None, make_profile("Alice"))
            .expect("create group");
        group_id = group.id;
        channel_id = ch.id;

        let batch: Vec<ChatMessage> = (0..2000u64)
            .map(|i| ChatMessage {
                id: MessageId::new(format!("msg-{i:04}")),
                group_id: group_id.clone(),
                channel_id: channel_id.clone(),
                author_id: id.peer_id(),
                timestamp_ms: base_ts + i * 1000,
                content: if i == 1337 {
                    "Unique needle token QUARTZ_FALCON_9988 inside encrypted message".into()
                } else {
                    format!(
                        "Encrypted benchmark chat message #{i} covering distributed consensus, local encryption at rest, and fast in-memory full text search"
                    )
                },
                edited_at_ms: None,
                deleted: false,
                reply_to: None,
                attachments: Vec::new(),
                link_preview: None,
                reactions: Vec::new(),
                pinned: false,
            })
            .collect();
        store
            .db()
            .upsert_messages_batch(&batch)
            .expect("insert 2000 msgs");
        store
            .maintenance_checkpoint_with_truncate(true)
            .expect("checkpoint");
    }

    let unlock_start = Instant::now();
    let reopened =
        StateStore::open_encrypted(dir.path(), id.peer_id(), key).expect("reopen encrypted");
    let unlock_ms = unlock_start.elapsed().as_secs_f64() * 1000.0;

    let search_start = Instant::now();
    let hits = reopened
        .search_messages(&group_id, Some(&channel_id), "QUARTZ_FALCON_9988", 10)
        .expect("search encrypted");
    let search_ms = search_start.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.id.as_str(), "msg-1337");
    assert_no_plaintext_on_disk(dir.path(), &["QUARTZ_FALCON_9988"]);

    println!(
        "ENCRYPTED_2000_BENCH unlock_and_fts_rebuild_ms={unlock_ms:.2} search_ms={search_ms:.2}"
    );
}

#[test]
fn app_vault_backward_clock_jump_caps_cooldown_at_60s() {
    let dir = TempDirGuard::new("tc_vault_clock_skew");
    let store = MemorySecretStore::new();
    let kdf = VaultKdfParams::for_tests();
    let mut vault = AppVault::open_with_kdf(dir.path(), "clock-test", kdf).expect("open vault");
    let key = vault
        .load_or_init_transparent(&store)
        .expect("init transparent key");
    vault
        .enable_passcode("987654", 15, &store)
        .expect("enable passcode");

    // Trigger maximum 60s brute-force cooldown (9 consecutive failed attempts).
    let base_now: u64 = 1_800_000_000_000;
    let mut now = base_now;
    for _ in 0..9 {
        assert!(vault.unlock_at("000000", now).is_err());
        now += 61_000;
    }
    let st_before = vault.status_at(true, now - 61_000);
    assert_eq!(st_before.retry_after_ms, 60_000);

    // Simulate system clock jumping backward by 1 full year (365 days).
    let one_year_ms: u64 = 365 * 24 * 60 * 60 * 1_000;
    let past_now = base_now - one_year_ms;

    // Status MUST cap retry_after_ms strictly at 60s (never ~1 year).
    let st_skewed = vault.status_at(true, past_now);
    assert_eq!(st_skewed.retry_after_ms, 60_000);
    assert!(st_skewed.retry_after_ms <= truongchat_state_crdt::app_lock::MAX_COOLDOWN_MS);

    // Unlock attempt immediately after backward jump clamps persisted cooldown to past_now + 60s
    // and reports <= 60 seconds (NOT ~31,536,060 seconds).
    let err = vault
        .unlock_at("987654", past_now)
        .expect_err("must still enforce 60s cooldown");
    assert!(
        err.to_string().contains("60 seconds"),
        "expected capped 60s message, got: {err}"
    );

    // 59s later: still waiting (1s left).
    assert!(vault.unlock_at("987654", past_now + 59_000).is_err());

    // 60s later: unlocks cleanly without waiting a year!
    let unlocked = vault
        .unlock_at("987654", past_now + 60_000)
        .expect("must unlock after capped 60s cooldown");
    assert_eq!(unlocked.as_bytes(), key.as_bytes());
}
