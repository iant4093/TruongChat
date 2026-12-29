use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use truongchat_protocol::{
    AttachmentMeta, BlobHash, BootstrapPeer, CapabilityMutation, ChannelId, ChannelKind,
    ChannelMeta, ChatMessage, EpochId, GroupId, MAX_GROUP_MEMBERS, MemberRecord, MemberRole,
    MessageId, ReactionUpdate, ShardKey, UserProfile, UserStatus,
};
use truongchat_state_crdt::identity::LocalIdentity;
use truongchat_state_crdt::media_guard::ImageFormat;
use truongchat_state_crdt::{
    ChannelShardDoc, EpochKey, GroupCrdtDoc, MemorySecretStore, StateDb, StateStore,
    create_epoch_key_bundle, create_invite_ticket, decode_and_verify_invite_ticket,
    decrypt_crdt_delta, encrypt_crdt_delta, sign_capability, unwrap_epoch_key,
    validate_media_mime_and_bytes, verify_device_record, verify_invite_ticket,
    year_month_from_timestamp_ms,
};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn make_member(id: &LocalIdentity, name: &str, role: MemberRole) -> MemberRecord {
    MemberRecord {
        peer_id: id.peer_id(),
        x25519_pubkey: id.x25519_pubkey(),
        role,
        profile: UserProfile {
            display_name: name.into(),
            status: UserStatus::Online,
            ..Default::default()
        },
        joined_at_ms: 1_765_000_000_000,
        revoked: false,
        revoked_at_ms: None,
        devices: Vec::new(),
    }
}

fn make_msg(
    group_id: &GroupId,
    channel_id: &ChannelId,
    author: &LocalIdentity,
    idx: u64,
    content: &str,
) -> ChatMessage {
    ChatMessage {
        id: MessageId::new(format!("msg-{}-{}", &author.peer_id().as_str()[..8], idx)),
        group_id: group_id.clone(),
        channel_id: channel_id.clone(),
        author_id: author.peer_id(),
        timestamp_ms: 1_765_000_000_000 + idx * 1000,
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
fn identity_memory_store_and_device_record_verification() {
    let store = MemorySecretStore::new();
    let id1 = LocalIdentity::load_or_create(&store, "test-account").unwrap();
    let id2 = LocalIdentity::load_or_create(&store, "test-account").unwrap();
    assert_eq!(id1.peer_id(), id2.peer_id());
    assert_eq!(id1.x25519_pubkey(), id2.x25519_pubkey());
    assert_eq!(id1.device_id(), id2.device_id());

    let laptop = LocalIdentity::generate(truongchat_protocol::DeviceId::generate());
    let record = id1
        .sign_device_record(
            laptop.device_id().clone(),
            "MacBook Pro".into(),
            "macos".into(),
            laptop.peer_id(),
            laptop.x25519_pubkey(),
            now_ms(),
            now_ms(),
            false,
        )
        .unwrap();
    verify_device_record(&id1.peer_id(), &record).unwrap();
    assert!(verify_device_record(&laptop.peer_id(), &record).is_err());

    let mut tampered = record.clone();
    tampered.device_name = "Evil Device".into();
    assert!(verify_device_record(&id1.peer_id(), &tampered).is_err());
}

#[test]
fn argon2id_recovery_bundle_round_trip_and_rejection() {
    let original = LocalIdentity::generate(truongchat_protocol::DeviceId::generate());
    // Fast params strictly for unit test speed; production API uses 64 MiB / t=3.
    let bundle = original
        .export_recovery_bundle_with_params(
            "correct horse battery staple",
            1_765_000_000_000,
            1024,
            1,
            1,
        )
        .unwrap();

    let recovered = LocalIdentity::import_recovery_bundle(
        &bundle,
        "correct horse battery staple",
        truongchat_protocol::DeviceId::generate(),
    )
    .unwrap();
    assert_eq!(recovered.peer_id(), original.peer_id());
    assert_eq!(recovered.x25519_pubkey(), original.x25519_pubkey());

    assert!(
        LocalIdentity::import_recovery_bundle(
            &bundle,
            "wrong passphrase",
            truongchat_protocol::DeviceId::generate(),
        )
        .is_err()
    );

    let mut bad_bundle = bundle.clone();
    bad_bundle.ciphertext[0] ^= 0xFF;
    assert!(
        LocalIdentity::import_recovery_bundle(
            &bad_bundle,
            "correct horse battery staple",
            truongchat_protocol::DeviceId::generate(),
        )
        .is_err()
    );
}

#[test]
fn epoch_key_pairwise_wrap_rotate_and_revocation() {
    let peers: Vec<LocalIdentity> = (0..MAX_GROUP_MEMBERS)
        .map(|_| LocalIdentity::generate(truongchat_protocol::DeviceId::generate()))
        .collect();
    let group_id = GroupId::generate();
    let epoch1_key = EpochKey::generate();
    let recipients: Vec<_> = peers
        .iter()
        .map(|p| (p.peer_id(), p.x25519_pubkey()))
        .collect();

    let bundle = create_epoch_key_bundle(
        &peers[0],
        &group_id,
        EpochId::INITIAL,
        &epoch1_key,
        &recipients,
        now_ms(),
    )
    .unwrap();

    // All 10 peers unwrap the exact same epoch key.
    for peer in &peers {
        let unwrapped = unwrap_epoch_key(&bundle, peer).unwrap();
        assert_eq!(unwrapped, epoch1_key);
    }

    // 11th recipient rejected.
    let outsider = LocalIdentity::generate(truongchat_protocol::DeviceId::generate());
    let mut too_many = recipients.clone();
    too_many.push((outsider.peer_id(), outsider.x25519_pubkey()));
    assert!(
        create_epoch_key_bundle(
            &peers[0],
            &group_id,
            EpochId::INITIAL,
            &epoch1_key,
            &too_many,
            now_ms(),
        )
        .is_err()
    );

    // Outsider cannot unwrap.
    assert!(unwrap_epoch_key(&bundle, &outsider).is_err());

    // Encrypt/decrypt bound to (group_id, epoch_id).
    let payload = b"secret CRDT delta bytes";
    let (nonce, ct) = encrypt_crdt_delta(
        &epoch1_key,
        &group_id,
        EpochId::INITIAL,
        &peers[1].peer_id(),
        payload,
    )
    .unwrap();

    let empty_revoked = BTreeSet::new();
    let dec = decrypt_crdt_delta(
        &epoch1_key,
        &group_id,
        EpochId::INITIAL,
        &peers[1].peer_id(),
        &nonce,
        &ct,
        &empty_revoked,
    )
    .unwrap();
    assert_eq!(dec, payload);

    // Wrong epoch AAD fails.
    assert!(
        decrypt_crdt_delta(
            &epoch1_key,
            &group_id,
            EpochId::INITIAL.next(),
            &peers[1].peer_id(),
            &nonce,
            &ct,
            &empty_revoked,
        )
        .is_err()
    );

    // Revoked peer rejected immediately before decryption.
    let mut revoked = BTreeSet::new();
    revoked.insert(peers[1].peer_id());
    assert!(
        decrypt_crdt_delta(
            &epoch1_key,
            &group_id,
            EpochId::INITIAL,
            &peers[1].peer_id(),
            &nonce,
            &ct,
            &revoked,
        )
        .is_err()
    );

    // Rotate to epoch 2 excluding kicked peer[9].
    let epoch2_key = EpochKey::generate();
    let remaining: Vec<_> = peers[..9]
        .iter()
        .map(|p| (p.peer_id(), p.x25519_pubkey()))
        .collect();
    let bundle2 = create_epoch_key_bundle(
        &peers[0],
        &group_id,
        EpochId::INITIAL.next(),
        &epoch2_key,
        &remaining,
        now_ms(),
    )
    .unwrap();
    assert!(unwrap_epoch_key(&bundle2, &peers[0]).is_ok());
    assert!(unwrap_epoch_key(&bundle2, &peers[9]).is_err());
}

#[test]
fn group_crdt_enforces_max_10_members_roles_and_kick_epoch() {
    let peers: Vec<LocalIdentity> = (0..11)
        .map(|_| LocalIdentity::generate(truongchat_protocol::DeviceId::generate()))
        .collect();
    let group_id = GroupId::generate();
    let doc = GroupCrdtDoc::create_genesis(
        group_id.clone(),
        "Core Squad".into(),
        Some("10 max".into()),
        make_member(&peers[0], "Owner", MemberRole::Owner),
        1_765_000_000_000,
    )
    .unwrap();

    // Add peers 1..=9 -> total 10 active members.
    for (i, peer) in peers.iter().enumerate().take(10).skip(1) {
        let cap = sign_capability(
            &peers[0],
            format!("add-{i}"),
            group_id.clone(),
            EpochId::INITIAL,
            1_765_000_000_000 + i as u64,
            CapabilityMutation::AddMember {
                member: make_member(peer, &format!("Peer {i}"), MemberRole::Member),
            },
        )
        .unwrap();
        assert!(doc.apply_capability(&cap).unwrap());
        // Idempotent replay.
        assert!(!doc.apply_capability(&cap).unwrap());
    }
    assert_eq!(doc.active_member_count(), 10);

    // 11th member rejected.
    let overflow_cap = sign_capability(
        &peers[0],
        "add-10".into(),
        group_id.clone(),
        EpochId::INITIAL,
        1_765_000_001_000,
        CapabilityMutation::AddMember {
            member: make_member(&peers[10], "Overflow", MemberRole::Member),
        },
    )
    .unwrap();
    assert!(doc.apply_capability(&overflow_cap).is_err());

    // Regular member cannot create channels.
    let unauthorized_ch = sign_capability(
        &peers[1],
        "ch-bad".into(),
        group_id.clone(),
        EpochId::INITIAL,
        1_765_000_002_000,
        CapabilityMutation::CreateChannel {
            channel: ChannelMeta {
                id: ChannelId::generate(),
                group_id: group_id.clone(),
                name: "nope".into(),
                topic: None,
                kind: ChannelKind::Text,
                position: 0,
                created_at_ms: 1_765_000_002_000,
                archived: false,
            },
        },
    )
    .unwrap();
    assert!(doc.apply_capability(&unauthorized_ch).is_err());

    // Owner kicks peer[9] and advances epoch to 2.
    let kick_cap = sign_capability(
        &peers[0],
        "kick-9".into(),
        group_id.clone(),
        EpochId::INITIAL,
        1_765_000_003_000,
        CapabilityMutation::KickAndRevoke {
            target_peer: peers[9].peer_id(),
            next_epoch: EpochId::INITIAL.next(),
            reason: Some("removed".into()),
        },
    )
    .unwrap();
    assert!(doc.apply_capability(&kick_cap).unwrap());
    assert_eq!(doc.current_epoch(), EpochId(2));
    assert!(doc.is_revoked(&peers[9].peer_id()));
    assert_eq!(doc.active_member_count(), 9);
}

#[test]
fn ten_peer_partition_reconnect_crdt_convergence_and_sparse_schema() {
    let group_id = GroupId::generate();
    let channel_id = ChannelId::generate();
    let shard_key = ShardKey::new(group_id.clone(), channel_id.clone(), "2025-12").unwrap();

    let peers: Vec<LocalIdentity> = (0..10)
        .map(|_| LocalIdentity::generate(truongchat_protocol::DeviceId::generate()))
        .collect();
    let shards: Vec<ChannelShardDoc> = peers
        .iter()
        .map(|p| ChannelShardDoc::new(shard_key.clone(), Some(&p.peer_id())))
        .collect();

    // During partition, every peer writes 5 messages and reacts to its own first message.
    for (p_idx, peer) in peers.iter().enumerate() {
        for m_idx in 0..5u64 {
            let mut msg = make_msg(
                &group_id,
                &channel_id,
                peer,
                m_idx,
                &format!("peer {p_idx} message {m_idx}"),
            );
            // Attach metadata ONLY to message 4 to verify sparse container rule.
            if m_idx == 4 {
                msg.attachments.push(AttachmentMeta {
                    blob_hash: BlobHash::from_bytes([p_idx as u8; 32]),
                    filename: "shot.png".into(),
                    mime_type: "image/png".into(),
                    size_bytes: 1234,
                    width: Some(640),
                    height: Some(480),
                    blurhash: None,
                    thumb_blob_hash: None,
                    seeder_count: 1,
                });
            }
            shards[p_idx].upsert_message(&msg).unwrap();
            if m_idx == 0 {
                assert!(!shards[p_idx].has_attachments_field(&msg.id));
                shards[p_idx]
                    .set_reaction(&ReactionUpdate {
                        group_id: group_id.clone(),
                        channel_id: channel_id.clone(),
                        message_id: msg.id.clone(),
                        emoji: "🔥".into(),
                        emote_id: None,
                        reactor_id: peer.peer_id(),
                        added: true,
                        timestamp_ms: msg.timestamp_ms + 10,
                    })
                    .unwrap();
            } else if m_idx == 4 {
                assert!(shards[p_idx].has_attachments_field(&msg.id));
            }
        }
    }

    // Reconnect: 1-RTT anti-entropy gossip ring sync across all 10 peers (two passes).
    for _pass in 0..2 {
        for i in 0..10 {
            let next = (i + 1) % 10;
            let vv = shards[next].export_version_vector();
            let delta = shards[i].export_delta_since(&vv).unwrap();
            shards[next].import_delta(&delta).unwrap();
        }
    }

    let ref_hash = shards[0].state_hash();
    assert_eq!(shards[0].list_messages().len(), 50);
    for (idx, shard) in shards.iter().enumerate() {
        assert_eq!(shard.list_messages().len(), 50, "peer {idx} lost a message");
        assert_eq!(
            shard.state_hash(),
            ref_hash,
            "peer {idx} failed to converge to identical hash"
        );
    }

    // Test two-tier persistence: active snapshot + frozen gzip ShallowSnapshot archive.
    let active_snap = shards[0].export_snapshot().unwrap();
    let restored_active =
        ChannelShardDoc::from_snapshot(shard_key.clone(), None, &active_snap).unwrap();
    assert_eq!(restored_active.state_hash(), ref_hash);

    let archive = shards[0].export_archived_shallow_snapshot().unwrap();
    let restored_archive =
        ChannelShardDoc::from_archived_shallow_snapshot(shard_key, None, &archive).unwrap();
    assert_eq!(restored_archive.state_hash(), ref_hash);
}

#[test]
fn invite_ticket_sign_verify_and_expiry() {
    let admin = LocalIdentity::generate(truongchat_protocol::DeviceId::generate());
    let now = 1_765_000_000_000u64;
    let ticket = create_invite_ticket(
        &admin,
        GroupId::generate(),
        "Lan Party".into(),
        now + 60_000,
        vec![BootstrapPeer {
            peer_id: admin.peer_id(),
            relay_url: Some("https://relay.example.net".into()),
            direct_addrs: vec!["127.0.0.1:41234".into()],
        }],
    )
    .unwrap();

    let encoded = ticket.encode_ticket().unwrap();
    let decoded = decode_and_verify_invite_ticket(&encoded, now + 1000).unwrap();
    assert_eq!(decoded, ticket);

    // Expired ticket rejected.
    assert!(verify_invite_ticket(&ticket, now + 60_001).is_err());

    // Tampered group name invalidates admin Ed25519 signature.
    let mut tampered = ticket.clone();
    tampered.group_name = "Phishing Group".into();
    assert!(verify_invite_ticket(&tampered, now + 1000).is_err());
}

#[test]
fn sqlite_fts5_search_edit_delete_and_lru_eviction() {
    let id = LocalIdentity::generate(truongchat_protocol::DeviceId::generate());
    let store = StateStore::open_in_memory(id.peer_id()).unwrap();
    let (group, channel, _bundle) = store
        .create_group(
            &id,
            "Test Group".into(),
            None,
            UserProfile {
                display_name: "Alice".into(),
                ..Default::default()
            },
        )
        .unwrap();

    let m1 = make_msg(
        &group.id,
        &channel.id,
        &id,
        1,
        "Testing quantum mesh routing",
    );
    let m2 = make_msg(&group.id, &channel.id, &id, 2, "Dinner tonight at seven");
    store.record_message(&m1).unwrap();
    store.record_message(&m2).unwrap();

    let hits = store
        .search_messages(&group.id, Some(&channel.id), "quantum mesh", 10)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.id, m1.id);
    // Plain text: the search panel highlights the match itself.
    assert_eq!(hits[0].snippet, m1.content);

    // Edit removes old token and indexes new token.
    store
        .edit_message(
            &group.id,
            &channel.id,
            &m1.id,
            "Updated photon relay note",
            m1.timestamp_ms + 500,
        )
        .unwrap();
    assert!(
        store
            .search_messages(&group.id, None, "quantum", 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .search_messages(&group.id, None, "photon", 10)
            .unwrap()
            .len(),
        1
    );

    // Delete removes from FTS5.
    store
        .delete_message(&group.id, &channel.id, &m1.id)
        .unwrap();
    assert!(
        store
            .search_messages(&group.id, None, "photon", 10)
            .unwrap()
            .is_empty()
    );

    // Special chars in FTS5 query must never fail.
    assert!(
        store
            .search_messages(&group.id, None, "foo\"bar:* (test) OR", 10)
            .is_ok()
    );

    // LRU blob eviction respects pinned entries and max_bytes / max_age_ms.
    let db: &StateDb = store.db();
    let h_pinned = BlobHash::from_bytes([1; 32]);
    let h_old = BlobHash::from_bytes([2; 32]);
    let h_mid = BlobHash::from_bytes([3; 32]);
    let h_new = BlobHash::from_bytes([4; 32]);
    db.record_blob_access(&h_pinned, &group.id, 500, 100, true)
        .unwrap();
    db.record_blob_access(&h_old, &group.id, 400, 100, false)
        .unwrap();
    db.record_blob_access(&h_mid, &group.id, 400, 500, false)
        .unwrap();
    db.record_blob_access(&h_new, &group.id, 400, 900, false)
        .unwrap();

    // Evict age > 500ms at now=1000 (only h_old is expired unpinned), then trim total <= 900 bytes (evicts h_mid).
    let evicted = db
        .evict_lru_blobs(Some(&group.id), 900, Some(500), 1000)
        .unwrap();
    assert_eq!(evicted, vec![h_old, h_mid]);
    assert!(db.get_blob_cache_entry(&h_pinned).unwrap().is_some());
    assert!(db.get_blob_cache_entry(&h_new).unwrap().is_some());
}

#[test]
fn media_guard_blocks_svg_and_decompression_bombs() {
    assert!(validate_media_mime_and_bytes("image/svg+xml", b"<svg></svg>").is_err());
    assert!(validate_media_mime_and_bytes("image/png", b"   <svg xmlns='x'>").is_err());
    assert!(
        validate_media_mime_and_bytes(
            "application/octet-stream",
            b"\xEF\xBB\xBF<?xml version='1.0'?><svg/>"
        )
        .is_err()
    );

    // Valid PNG 320x240 header.
    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&320u32.to_be_bytes());
    png.extend_from_slice(&240u32.to_be_bytes());
    let dims = validate_media_mime_and_bytes("image/png", &png)
        .unwrap()
        .unwrap();
    assert_eq!(dims.format, ImageFormat::Png);
    assert_eq!((dims.width, dims.height), (320, 240));

    // Decompression bomb PNG 20000x20000 rejected.
    let mut bomb = png.clone();
    bomb[16..20].copy_from_slice(&20_000u32.to_be_bytes());
    bomb[20..24].copy_from_slice(&20_000u32.to_be_bytes());
    assert!(validate_media_mime_and_bytes("image/png", &bomb).is_err());

    // Valid GIF 64x32 header.
    let mut gif = b"GIF89a".to_vec();
    gif.extend_from_slice(&64u16.to_le_bytes());
    gif.extend_from_slice(&32u16.to_le_bytes());
    let gdims = validate_media_mime_and_bytes("image/gif", &gif)
        .unwrap()
        .unwrap();
    assert_eq!(gdims.format, ImageFormat::Gif);
    assert_eq!((gdims.width, gdims.height), (64, 32));

    // Pixel-count bomb GIF 12000x12000 (144M > 100M px).
    let mut gif_bomb = b"GIF89a".to_vec();
    gif_bomb.extend_from_slice(&12_000u16.to_le_bytes());
    gif_bomb.extend_from_slice(&12_000u16.to_le_bytes());
    assert!(validate_media_mime_and_bytes("image/gif", &gif_bomb).is_err());

    // Valid WebP VP8L header 128x96.
    let mut webp = b"RIFF\x20\x00\x00\x00WEBPVP8L\x05\x00\x00\x00\x2F".to_vec();
    let bits: u32 = (128 - 1) | ((96 - 1) << 14);
    webp.extend_from_slice(&bits.to_le_bytes());
    let wdims = validate_media_mime_and_bytes("image/webp", &webp)
        .unwrap()
        .unwrap();
    assert_eq!(wdims.format, ImageFormat::WebP);
    assert_eq!((wdims.width, wdims.height), (128, 96));

    // Valid JPEG SOF0 header 800x600.
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x0B, 0x08];
    jpeg.extend_from_slice(&600u16.to_be_bytes());
    jpeg.extend_from_slice(&800u16.to_be_bytes());
    jpeg.extend_from_slice(&[1, 1, 0x11, 0x00]);
    let jdims = validate_media_mime_and_bytes("image/jpeg", &jpeg)
        .unwrap()
        .unwrap();
    assert_eq!(jdims.format, ImageFormat::Jpeg);
    assert_eq!((jdims.width, jdims.height), (800, 600));

    // Helper smoke check for UTC YYYY-MM formatting.
    assert_eq!(year_month_from_timestamp_ms(1_765_000_000_000), "2025-12");
}

#[test]
fn media_guard_rejects_zero_dimensions_sof2_bombs_and_truncated_webp() {
    // Zero-dimension PNG (0x100, 100x0, 0x0).
    for (w, h) in [(0u32, 100u32), (100, 0), (0, 0)] {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&w.to_be_bytes());
        png.extend_from_slice(&h.to_be_bytes());
        assert!(
            validate_media_mime_and_bytes("image/png", &png).is_err(),
            "PNG {w}x{h} must be rejected"
        );
    }

    // Zero-dimension GIF (0x64, 64x0).
    for (w, h) in [(0u16, 64u16), (64, 0)] {
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&w.to_le_bytes());
        gif.extend_from_slice(&h.to_le_bytes());
        assert!(
            validate_media_mime_and_bytes("image/gif", &gif).is_err(),
            "GIF {w}x{h} must be rejected"
        );
    }

    // Zero-dimension WebP VP8 lossy frame (0x64, 64x0).
    for (w, h) in [(0u16, 64u16), (64, 0)] {
        let mut webp =
            b"RIFF\x16\x00\x00\x00WEBPVP8 \x0A\x00\x00\x00\x00\x00\x00\x9D\x01\x2A".to_vec();
        webp.extend_from_slice(&w.to_le_bytes());
        webp.extend_from_slice(&h.to_le_bytes());
        assert!(
            validate_media_mime_and_bytes("image/webp", &webp).is_err(),
            "WebP VP8 {w}x{h} must be rejected"
        );
    }

    // Valid WebP VP8X and VP8 headers plus truncated prefix fuzzing with zero panics.
    let mut vp8x = b"RIFF\x16\x00\x00\x00WEBPVP8X\x0A\x00\x00\x00\x00\x00\x00\x00".to_vec();
    vp8x.extend_from_slice(&[63, 0, 0, 47, 0, 0]); // 64x48
    let vx_dims = validate_media_mime_and_bytes("image/webp", &vp8x)
        .unwrap()
        .unwrap();
    assert_eq!((vx_dims.width, vx_dims.height), (64, 48));
    for len in 0..vp8x.len() {
        assert!(validate_media_mime_and_bytes("image/webp", &vp8x[..len]).is_err());
    }

    let mut vp8l = b"RIFF\x20\x00\x00\x00WEBPVP8L\x05\x00\x00\x00\x2F".to_vec();
    vp8l.extend_from_slice(&((128u32 - 1) | ((96u32 - 1) << 14)).to_le_bytes());
    for len in 0..vp8l.len() {
        assert!(validate_media_mime_and_bytes("image/webp", &vp8l[..len]).is_err());
    }

    let mut vp8 = b"RIFF\x16\x00\x00\x00WEBPVP8 \x0A\x00\x00\x00\x00\x00\x00\x9D\x01\x2A".to_vec();
    vp8.extend_from_slice(&320u16.to_le_bytes());
    vp8.extend_from_slice(&240u16.to_le_bytes());
    let v8_dims = validate_media_mime_and_bytes("image/webp", &vp8)
        .unwrap()
        .unwrap();
    assert_eq!((v8_dims.width, v8_dims.height), (320, 240));
    for len in 0..vp8.len() {
        assert!(validate_media_mime_and_bytes("image/webp", &vp8[..len]).is_err());
    }
    let unknown_chunk = b"RIFF\x16\x00\x00\x00WEBPNOPE\x00\x00\x00\x00\x00\x00\x00\x00";
    assert!(validate_media_mime_and_bytes("image/webp", unknown_chunk).is_err());

    // Progressive JPEG SOF2 (0xC2): valid, zero-dim, bomb, and truncated.
    let make_jpeg = |marker: u8, w: u16, h: u16| {
        let mut j = vec![0xFF, 0xD8, 0xFF, marker, 0x00, 0x0B, 0x08];
        j.extend_from_slice(&h.to_be_bytes());
        j.extend_from_slice(&w.to_be_bytes());
        j.extend_from_slice(&[1, 1, 0x11, 0x00]);
        j
    };
    let sof2_ok = validate_media_mime_and_bytes("image/jpeg", &make_jpeg(0xC2, 1024, 768))
        .unwrap()
        .unwrap();
    assert_eq!(sof2_ok.format, ImageFormat::Jpeg);
    assert_eq!((sof2_ok.width, sof2_ok.height), (1024, 768));

    assert!(validate_media_mime_and_bytes("image/jpeg", &make_jpeg(0xC0, 0, 100)).is_err());
    assert!(validate_media_mime_and_bytes("image/jpeg", &make_jpeg(0xC0, 100, 0)).is_err());
    assert!(validate_media_mime_and_bytes("image/jpeg", &make_jpeg(0xC2, 0, 100)).is_err());
    assert!(validate_media_mime_and_bytes("image/jpeg", &make_jpeg(0xC2, 100, 0)).is_err());
    assert!(validate_media_mime_and_bytes("image/jpeg", &make_jpeg(0xC2, 20_000, 20_000)).is_err());
    assert!(validate_media_mime_and_bytes("image/jpeg", &make_jpeg(0xC2, 12_000, 12_000)).is_err());
    let truncated_sof2 = vec![0xFF, 0xD8, 0xFF, 0xC2, 0x00, 0x05, 0x08, 0x01, 0x00];
    assert!(validate_media_mime_and_bytes("image/jpeg", &truncated_sof2).is_err());

    // MIME parameter stripping still rejects spoofed non-PNG payloads.
    assert!(validate_media_mime_and_bytes("image/png; charset=binary", b"not-a-png").is_err());

    // Mixed-case, whitespace-padded, parameterized SVG MIME types are strictly rejected.
    for svg_mime in [
        "Image/SVG+XML; charset=utf-8",
        "  IMAGE/SVG+XML ; charset=utf-8  ",
        "image/png; name=payload.svg",
    ] {
        assert!(
            validate_media_mime_and_bytes(svg_mime, b"harmless").is_err(),
            "{svg_mime:?} must be rejected"
        );
    }
}
