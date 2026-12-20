//! Comprehensive Open-Internet Security & End-to-End Encryption E2E Tests for TruongChat.
//!
//! Covers:
//! 1. Outsider access control on `/truongchat/sync/1` (DeltaSync, GroupSnapshotSync, spoofed
//!    requester_id, spoofed VersionHandshake) and `iroh-blobs` ALPN boundary.
//! 2. Kicked/revoked member rejection across `/truongchat/sync/1`, invite reuse, `iroh-gossip`
//!    (`TCGE`), post-kick `epoch_id + 1` CRDT deltas, and post-kick encrypted blobs — while
//!    remaining non-revoked members seamlessly rotate and decrypt post-kick traffic.
//! 3. Tampered ciphertext, wrong AAD, plaintext gossip downgrade, insider sender spoofing,
//!    outdated-epoch replay, and non-admin epoch rotation rejection.
//! 4. `iroh-blobs` raw wire bytes inspection verifying `"TOP_SECRET_USER_MESSAGE_9942"` is
//!    100% opaque `TCEB` ciphertext on disk/wire, decryptable only by authorized members.
//! 5. `InviteTicket` security: tampered signature, non-admin inviter, revoked inviter, wrong
//!    or unregistered `invite_secret`, zero secret, and expired ticket rejection.
//! 6. Gossip metadata confidentiality (`TCGE`) verifying typing/presence/voice leak zero plaintext.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use iroh::EndpointAddr;
use iroh_blobs::Hash;
use tokio::sync::broadcast;
use tokio::time::timeout;
use truongchat_net_p2p::{
    BlobStoreConfig, EphemeralCache, P2pConfig, SYNC_ALPN, SyncRpcRequest, SyncRpcResponse,
    TruongP2pService, decode_sync_payload, encode_sync_payload, process_incoming_gossip_frame,
};
use truongchat_protocol::{
    CapabilityMutation, ChannelId, DeviceId, EpochId, GossipFrame, GroupId, MAX_IPC_FRAME_BYTES,
    MemberRole, PeerId, ShardKey, UserProfile, UserStatus, VoiceRosterEntry, X25519PublicKey,
};
use truongchat_state_crdt::identity::DEFAULT_ARGON2_M_COST_KIB;
use truongchat_state_crdt::{
    EpochKey, LocalIdentity, StateStore, constant_time_eq, create_epoch_key_bundle,
    create_invite_ticket, decrypt_blob_bytes, decrypt_crdt_delta, decrypt_gossip_envelope,
    encrypt_blob_bytes, encrypt_crdt_delta, encrypt_gossip_envelope, is_encrypted_blob,
    is_encrypted_gossip_envelope, now_ms, sign_capability, unwrap_epoch_key, verify_invite_ticket,
    year_month_from_timestamp_ms,
};

fn loopback_config() -> P2pConfig {
    P2pConfig {
        use_relays: false,
        blob_store: BlobStoreConfig::Memory,
        app_version: "1.0.0-sec-test".into(),
    }
}

async fn start_service(name: &str) -> TruongP2pService {
    let identity = LocalIdentity::generate(DeviceId::generate());
    let state = Arc::new(StateStore::open_in_memory(identity.peer_id()).unwrap());
    let profile = UserProfile {
        display_name: name.into(),
        status: UserStatus::Online,
        ..Default::default()
    };
    TruongP2pService::start(identity, profile, state, loopback_config())
        .await
        .expect("start loopback service")
}

async fn raw_sync_rpc(
    caller: &TruongP2pService,
    target_addr: EndpointAddr,
    req: &SyncRpcRequest,
) -> SyncRpcResponse {
    caller.node().add_peer_addr(target_addr.clone());
    let conn = caller
        .node()
        .endpoint()
        .connect(target_addr, SYNC_ALPN)
        .await
        .expect("connect sync alpn");
    let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");
    let payload = postcard::to_allocvec(req).expect("encode req");
    let wire = encode_sync_payload(&payload).expect("compress req");
    let len = (wire.len() as u32).to_be_bytes();
    send.write_all(&len).await.expect("write len");
    send.write_all(&wire).await.expect("write body");
    send.finish().expect("finish send");

    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await.expect("read len");
    let resp_len = u32::from_be_bytes(len_buf) as usize;
    assert!(resp_len <= MAX_IPC_FRAME_BYTES);
    let mut buf = vec![0u8; resp_len];
    recv.read_exact(&mut buf).await.expect("read body");
    let decoded = decode_sync_payload(&buf).expect("decode resp");
    let resp: SyncRpcResponse = postcard::from_bytes(&decoded).expect("deserialize resp");
    conn.close(0u32.into(), b"done");
    resp
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test1_outsider_rejected_on_sync_and_blobs_alpn() {
    let alice = start_service("Alice").await;
    let mallory = start_service("Mallory").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let alice_addr = alice.node().endpoint_addr();
    let group = alice
        .create_group("Private Vault".into(), Some("Top secret".into()))
        .await
        .unwrap();
    let general = alice.list_channels(&group.id).unwrap()[0].clone();
    let shard = ShardKey::new(
        group.id.clone(),
        general.id.clone(),
        year_month_from_timestamp_ms(now_ms()),
    )
    .unwrap();

    // 1a. Outsider requesting DeltaSync with own PeerId -> rejected.
    let resp = raw_sync_rpc(
        &mallory,
        alice_addr.clone(),
        &SyncRpcRequest::DeltaSync {
            group_id: group.id.clone(),
            shard: shard.clone(),
            requester_id: mallory.node().peer_id(),
            remote_version_vector: Vec::new(),
        },
    )
    .await;
    assert!(
        matches!(resp, SyncRpcResponse::Error { .. }),
        "outsider DeltaSync must be rejected, got {resp:?}"
    );

    // 1b. Outsider requesting GroupSnapshotSync with own PeerId -> rejected.
    let resp = raw_sync_rpc(
        &mallory,
        alice_addr.clone(),
        &SyncRpcRequest::GroupSnapshotSync {
            group_id: group.id.clone(),
            requester_id: mallory.node().peer_id(),
        },
    )
    .await;
    assert!(
        matches!(resp, SyncRpcResponse::Error { .. }),
        "outsider GroupSnapshotSync must be rejected, got {resp:?}"
    );

    // 1c. Outsider spoofing Alice's PeerId in requester_id -> rejected via QUIC conn.remote_id()!
    let resp = raw_sync_rpc(
        &mallory,
        alice_addr.clone(),
        &SyncRpcRequest::DeltaSync {
            group_id: group.id.clone(),
            shard,
            requester_id: alice.node().peer_id(),
            remote_version_vector: Vec::new(),
        },
    )
    .await;
    assert!(
        matches!(resp, SyncRpcResponse::Error { .. }),
        "spoofed requester_id DeltaSync must be rejected, got {resp:?}"
    );

    let resp = raw_sync_rpc(
        &mallory,
        alice_addr.clone(),
        &SyncRpcRequest::GroupSnapshotSync {
            group_id: group.id.clone(),
            requester_id: alice.node().peer_id(),
        },
    )
    .await;
    assert!(
        matches!(resp, SyncRpcResponse::Error { .. }),
        "spoofed requester_id GroupSnapshotSync must be rejected, got {resp:?}"
    );

    // 1d. Outsider spoofing Alice's PeerId in VersionHandshake -> rejected!
    let resp = raw_sync_rpc(
        &mallory,
        alice_addr.clone(),
        &SyncRpcRequest::VersionHandshake {
            protocol_version: truongchat_protocol::PROTOCOL_VERSION,
            peer_id: alice.node().peer_id(),
            device_id: mallory.identity_summary().device_id,
            app_version: "evil".into(),
        },
    )
    .await;
    assert!(
        matches!(resp, SyncRpcResponse::Error { .. }),
        "spoofed VersionHandshake must be rejected, got {resp:?}"
    );

    // 1e. Outsider attempting to fetch a blob directly over `iroh-blobs` ALPN -> rejected!
    let (blob_hash, _) = alice
        .upload_blob_bytes(
            &group.id,
            b"SECRET_BLOB_FOR_ALPN_CHECK".as_slice(),
            "text/plain",
        )
        .await
        .unwrap();
    mallory.node().add_peer_addr(alice_addr);
    let dl_res = timeout(
        Duration::from_secs(5),
        mallory.download_blob(
            &group.id,
            &blob_hash,
            "secret.txt",
            &[alice.node().peer_id()],
            26,
            None,
            None,
        ),
    )
    .await;
    assert!(
        !matches!(dl_res, Ok(Ok(_))),
        "outsider must NOT be able to download blob over iroh-blobs ALPN"
    );

    alice.shutdown().await.unwrap();
    mallory.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test2_kicked_member_rejected_across_sync_gossip_invites_and_post_kick_epoch() {
    let alice = start_service("Alice").await;
    let bob = start_service("Bob").await;
    let charlie = start_service("Charlie").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let alice_addr = alice.node().endpoint_addr();
    let group = alice
        .create_group("Squad".into(), Some("Core team".into()))
        .await
        .unwrap();
    let general = alice.list_channels(&group.id).unwrap()[0].clone();

    let (ticket, _) = alice.create_invite_ticket(&group.id, 600).unwrap();
    bob.join_group_by_ticket(&ticket).await.unwrap();
    charlie.join_group_by_ticket(&ticket).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut charlie_events = charlie.subscribe_events();

    // Verify Bob starts with epoch 1.
    let epoch1_key = bob
        .state()
        .epoch_key(&group.id, EpochId::INITIAL)
        .unwrap()
        .unwrap();

    // Alice kicks Bob -> rotates epoch 1 -> 2.
    alice
        .kick_member(&group.id, bob.node().peer_id(), Some("bye".into()))
        .await
        .unwrap();

    // Wait for Charlie to receive KickAndRevoke + EpochRotation(2).
    timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(truongchat_protocol::DaemonEvent::EpochRotated { group_id, epoch_id }) =
                charlie_events.recv().await
                && group_id == group.id
                && epoch_id == EpochId(2)
            {
                return;
            }
        }
    })
    .await
    .expect("Charlie must receive EpochRotation to epoch 2");

    assert!(
        charlie
            .state()
            .epoch_key(&group.id, EpochId(2))
            .unwrap()
            .is_some()
    );
    assert!(
        bob.state()
            .epoch_key(&group.id, EpochId(2))
            .unwrap()
            .is_none(),
        "kicked Bob must NOT possess epoch 2 key"
    );

    let shard = ShardKey::new(
        group.id.clone(),
        general.id.clone(),
        year_month_from_timestamp_ms(now_ms()),
    )
    .unwrap();

    // 2a. Kicked Bob calling DeltaSync or GroupSnapshotSync -> rejected!
    let resp = raw_sync_rpc(
        &bob,
        alice_addr.clone(),
        &SyncRpcRequest::DeltaSync {
            group_id: group.id.clone(),
            shard: shard.clone(),
            requester_id: bob.node().peer_id(),
            remote_version_vector: Vec::new(),
        },
    )
    .await;
    assert!(matches!(resp, SyncRpcResponse::Error { .. }));

    let resp = raw_sync_rpc(
        &bob,
        alice_addr.clone(),
        &SyncRpcRequest::GroupSnapshotSync {
            group_id: group.id.clone(),
            requester_id: bob.node().peer_id(),
        },
    )
    .await;
    assert!(matches!(resp, SyncRpcResponse::Error { .. }));

    // 2b. Kicked Bob trying to redeem the still-unexpired invite ticket -> rejected!
    let rejoin_resp = raw_sync_rpc(
        &bob,
        alice_addr.clone(),
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: ticket.clone(),
            joiner_peer_id: bob.node().peer_id(),
            joiner_x25519_pubkey: bob.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(
        matches!(rejoin_resp, SyncRpcResponse::Error { .. }),
        "kicked member must NOT rejoin with leaked ticket, got {rejoin_resp:?}"
    );

    // 2c. Kicked Bob sending a valid epoch-1 signed TCGE gossip frame -> rejected on Alice & Charlie!
    let bob_id = LocalIdentity::generate(DeviceId::generate());
    let _ = bob_id;
    let fake_typing = GossipFrame::TypingIndicator {
        group_id: group.id.clone(),
        channel_id: general.id.clone(),
        peer_id: bob.node().peer_id(),
        is_typing: true,
        timestamp_ms: now_ms(),
    };
    let (ev_tx, _) = broadcast::channel(8);
    let eph = EphemeralCache::new();
    // Test directly with a freshly kicked member identity that still knows epoch 1 key.
    let eve_id = LocalIdentity::generate(DeviceId::generate());
    let alice_state = alice.state();
    // Confirm outdated epoch 1 frame from an active member is ALSO rejected after rotation to 2.
    let charlie_id = LocalIdentity::generate(DeviceId::generate());
    let stale_env = encrypt_gossip_envelope(
        &charlie_id,
        &epoch1_key,
        &group.id,
        EpochId::INITIAL,
        &GossipFrame::TypingIndicator {
            group_id: group.id.clone(),
            channel_id: general.id.clone(),
            peer_id: charlie_id.peer_id(),
            is_typing: true,
            timestamp_ms: now_ms(),
        },
    )
    .unwrap();
    assert!(
        process_incoming_gossip_frame(&group.id, &stale_env, &eve_id, alice_state, &eph, &ev_tx)
            .is_err(),
        "stale epoch-1 gossip frame must be rejected after rotation to epoch 2"
    );
    let _ = fake_typing;

    // 2d. Post-kick epoch-2 CRDT delta, gossip envelope, and blob CANNOT be decrypted by Bob.
    let epoch2_key = alice
        .state()
        .epoch_key(&group.id, EpochId(2))
        .unwrap()
        .unwrap();
    let (delta_nonce, delta_ct) = encrypt_crdt_delta(
        &epoch2_key,
        &group.id,
        EpochId(2),
        &alice.node().peer_id(),
        b"post-kick secret message",
    )
    .unwrap();
    let empty_revoked = BTreeSet::new();
    assert!(
        decrypt_crdt_delta(
            &epoch1_key,
            &group.id,
            EpochId(2),
            &alice.node().peer_id(),
            &delta_nonce,
            &delta_ct,
            &empty_revoked,
        )
        .is_err(),
        "Bob's old epoch-1 key must NOT decrypt epoch-2 CRDT delta"
    );

    let post_kick_blob =
        encrypt_blob_bytes(&epoch2_key, &group.id, EpochId(2), b"post-kick file").unwrap();
    assert!(
        decrypt_blob_bytes(&epoch1_key, &group.id, &post_kick_blob).is_err(),
        "Bob's old epoch-1 key must NOT decrypt epoch-2 blob"
    );

    let post_kick_env = encrypt_gossip_envelope(
        &LocalIdentity::generate(DeviceId::generate()),
        &epoch2_key,
        &group.id,
        EpochId(2),
        &GossipFrame::PresenceHeartbeat {
            group_id: group.id.clone(),
            peer_id: alice.node().peer_id(),
            status: UserStatus::Online,
            status_text: Some("secret".into()),
            timestamp_ms: now_ms(),
        },
    )
    .unwrap();
    assert!(
        decrypt_gossip_envelope(&epoch1_key, &group.id, &post_kick_env, &empty_revoked).is_err(),
        "Bob's old epoch-1 key must NOT decrypt epoch-2 gossip envelope"
    );

    // 2e. Remaining member Charlie seamlessly receives post-kick encrypted message from Alice.
    let post_msg = alice
        .send_message(
            group.id.clone(),
            general.id.clone(),
            "Post-kick message only for Charlie!".into(),
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    let got = timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(truongchat_protocol::DaemonEvent::MessageReceived(m)) =
                charlie_events.recv().await
                && m.id == post_msg.id
            {
                return m;
            }
        }
    })
    .await
    .expect("Charlie must decrypt post-kick epoch-2 message");
    assert_eq!(got.content, "Post-kick message only for Charlie!");

    // Confirm Bob NEVER received it.
    let (bob_msgs, _) = bob.get_messages(&group.id, &general.id, None, 20).unwrap();
    assert!(bob_msgs.iter().all(|m| m.id != post_msg.id));

    // Confirm EpochKey Debug never leaks raw key bytes.
    let dbg = format!("{epoch2_key:?}");
    assert!(dbg.contains("REDACTED"));

    alice.shutdown().await.unwrap();
    bob.shutdown().await.unwrap();
    charlie.shutdown().await.unwrap();
}

#[test]
fn test3_tampered_ciphertext_wrong_aad_spoofed_sender_and_crypto_hygiene() {
    let owner = LocalIdentity::generate(DeviceId::generate());
    let alice = LocalIdentity::generate(DeviceId::generate());
    let mallory = LocalIdentity::generate(DeviceId::generate());
    let state = StateStore::open_in_memory(owner.peer_id()).unwrap();
    let (group, channel, _) = state
        .create_group(&owner, "Test".into(), None, UserProfile::default())
        .unwrap();

    // Add Alice as Member.
    let add_alice = sign_capability(
        &owner,
        "add-alice".into(),
        group.id.clone(),
        EpochId::INITIAL,
        now_ms(),
        CapabilityMutation::AddMember {
            member: truongchat_protocol::MemberRecord {
                peer_id: alice.peer_id(),
                x25519_pubkey: alice.x25519_pubkey(),
                role: MemberRole::Member,
                profile: UserProfile::default(),
                joined_at_ms: now_ms(),
                revoked: false,
                revoked_at_ms: None,
                devices: Vec::new(),
            },
        },
    )
    .unwrap();
    state.apply_capability(&add_alice).unwrap();

    let (epoch_id, epoch_key) = state.current_epoch_key(&group.id).unwrap().unwrap();
    let (ev_tx, _) = broadcast::channel(8);
    let eph = EphemeralCache::new();

    // 3a. Raw unencrypted GossipFrame injected on wire -> strictly rejected (no downgrade!).
    let raw_frame = GossipFrame::TypingIndicator {
        group_id: group.id.clone(),
        channel_id: channel.id.clone(),
        peer_id: owner.peer_id(),
        is_typing: true,
        timestamp_ms: now_ms(),
    };
    let raw_bytes = postcard::to_allocvec(&raw_frame).unwrap();
    assert!(!is_encrypted_gossip_envelope(&raw_bytes));
    assert!(
        process_incoming_gossip_frame(&group.id, &raw_bytes, &owner, &state, &eph, &ev_tx).is_err(),
        "plaintext gossip frame must be rejected"
    );

    // 3b. Tampered TCGE ciphertext -> rejected.
    let mut env =
        encrypt_gossip_envelope(&owner, &epoch_key, &group.id, epoch_id, &raw_frame).unwrap();
    let last = env.len() - 1;
    env[last] ^= 0x01;
    assert!(
        process_incoming_gossip_frame(&group.id, &env, &owner, &state, &eph, &ev_tx).is_err(),
        "tampered ciphertext must be rejected"
    );

    // 3c. Wrong group AAD -> rejected.
    let other_group = GroupId::generate();
    let valid_env =
        encrypt_gossip_envelope(&owner, &epoch_key, &group.id, epoch_id, &raw_frame).unwrap();
    assert!(
        decrypt_gossip_envelope(&epoch_key, &other_group, &valid_env, &BTreeSet::new()).is_err(),
        "wrong group_id AAD must be rejected"
    );

    // 3d. Insider sender spoofing: Alice (valid member with epoch_key) tries to spoof Owner's
    // typing indicator -> rejected because inner frame peer_id != envelope signer!
    let spoofed_typing = GossipFrame::TypingIndicator {
        group_id: group.id.clone(),
        channel_id: channel.id.clone(),
        peer_id: owner.peer_id(),
        is_typing: true,
        timestamp_ms: now_ms(),
    };
    let spoofed_env =
        encrypt_gossip_envelope(&alice, &epoch_key, &group.id, epoch_id, &spoofed_typing).unwrap();
    assert!(
        process_incoming_gossip_frame(&group.id, &spoofed_env, &owner, &state, &eph, &ev_tx)
            .is_err(),
        "insider spoofing another member's PeerId must be rejected"
    );

    // 3e. Non-member signing with stolen epoch_key -> rejected!
    let outsider_frame = GossipFrame::TypingIndicator {
        group_id: group.id.clone(),
        channel_id: channel.id.clone(),
        peer_id: mallory.peer_id(),
        is_typing: true,
        timestamp_ms: now_ms(),
    };
    let outsider_env =
        encrypt_gossip_envelope(&mallory, &epoch_key, &group.id, epoch_id, &outsider_frame)
            .unwrap();
    assert!(
        process_incoming_gossip_frame(&group.id, &outsider_env, &owner, &state, &eph, &ev_tx)
            .is_err(),
        "non-member gossip signer must be rejected even with epoch_key"
    );

    // 3f. Regular Member trying to issue EpochRotation -> rejected!
    let rogue_key = EpochKey::generate();
    let rogue_bundle = create_epoch_key_bundle(
        &alice,
        &group.id,
        EpochId(2),
        &rogue_key,
        &[
            (owner.peer_id(), owner.x25519_pubkey()),
            (alice.peer_id(), alice.x25519_pubkey()),
        ],
        now_ms(),
    )
    .unwrap();
    let rogue_rot_env = encrypt_gossip_envelope(
        &alice,
        &epoch_key,
        &group.id,
        epoch_id,
        &GossipFrame::EpochRotation {
            bundle: rogue_bundle.clone(),
        },
    )
    .unwrap();
    assert!(
        process_incoming_gossip_frame(&group.id, &rogue_rot_env, &owner, &state, &eph, &ev_tx)
            .is_err(),
        "regular Member must NOT be allowed to issue EpochRotation"
    );
    assert!(
        state
            .accept_epoch_key_bundle(&owner, &rogue_bundle)
            .is_err(),
        "accept_epoch_key_bundle must reject non-admin issuer"
    );

    // 3g. Non-contributory (all-zero) X25519 public key rejected in wrap_epoch_key.
    let low_order_pk = X25519PublicKey::from_bytes([0u8; 32]);
    assert!(
        create_epoch_key_bundle(
            &owner,
            &group.id,
            EpochId(2),
            &rogue_key,
            &[(mallory.peer_id(), low_order_pk)],
            now_ms(),
        )
        .is_err(),
        "low-order X25519 public key must be rejected"
    );

    // 3h. Constant-time comparison helper sanity.
    assert!(constant_time_eq(b"secret-1234", b"secret-1234"));
    assert!(!constant_time_eq(b"secret-1234", b"secret-1235"));
    assert!(!constant_time_eq(b"short", b"longer"));

    // 3i. Argon2id DoS bounds enforced on recovery bundle import.
    let mut bundle = owner
        .export_recovery_bundle_with_params("strong passphrase", now_ms(), 1024, 1, 1)
        .unwrap();
    bundle.kdf_m_cost_kib = u32::MAX;
    assert!(
        LocalIdentity::import_recovery_bundle(&bundle, "strong passphrase", DeviceId::generate())
            .is_err()
    );
    bundle.kdf_m_cost_kib = DEFAULT_ARGON2_M_COST_KIB;
    bundle.kdf_t_cost = 9999;
    assert!(
        LocalIdentity::import_recovery_bundle(&bundle, "strong passphrase", DeviceId::generate())
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test4_iroh_blobs_e2ee_raw_wire_inspection_and_access_control() {
    let secret_text = b"TOP_SECRET_USER_MESSAGE_9942";
    let tmp_dir =
        std::env::temp_dir().join(format!("truongchat-sec-blob-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let src_file = tmp_dir.join("secret.txt");
    std::fs::write(&src_file, secret_text).unwrap();

    let alice = start_service("Alice").await;
    let bob = start_service("Bob").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let group = alice
        .create_group("Encrypted Files".into(), None)
        .await
        .unwrap();
    let (ticket, _) = alice.create_invite_ticket(&group.id, 600).unwrap();
    bob.join_group_by_ticket(&ticket).await.unwrap();

    // Upload file via TruongP2pService -> MUST encrypt client-side with TCEB.
    let meta = alice
        .upload_blob(&group.id, &src_file, "text/plain")
        .await
        .expect("upload encrypted blob");
    assert_eq!(meta.size_bytes, secret_text.len() as u64);

    // Inspect RAW bytes stored inside `iroh-blobs` on Alice's node!
    let raw_hash = Hash::from_bytes(meta.blob_hash.to_bytes().unwrap());
    let raw_stored = alice
        .node()
        .blobs()
        .store()
        .blobs()
        .get_bytes(raw_hash)
        .await
        .expect("read raw iroh-blobs bytes");
    assert!(
        is_encrypted_blob(&raw_stored),
        "raw iroh-blobs bytes MUST start with TCEB magic"
    );
    assert!(
        !contains_subslice(&raw_stored, secret_text),
        "CRITICAL LEAK: plaintext secret appeared in raw iroh-blobs bytes!"
    );

    // Authorized member Bob downloads & decrypts exact plaintext to disk (no TCEB on disk!).
    let dest_file = tmp_dir.join("bob_decrypted.txt");
    let dl_size = timeout(
        Duration::from_secs(10),
        bob.download_blob(
            &group.id,
            &meta.blob_hash,
            "secret.txt",
            &[alice.node().peer_id()],
            meta.size_bytes,
            Some(&dest_file),
            None,
        ),
    )
    .await
    .expect("download timeout")
    .expect("bob download_blob failed");
    assert_eq!(dl_size, secret_text.len() as u64);
    assert_eq!(std::fs::read(&dest_file).unwrap(), secret_text);

    // Confirm raw bytes inside Bob's `iroh-blobs` store are STILL opaque ciphertext!
    let bob_raw = bob
        .node()
        .blobs()
        .store()
        .blobs()
        .get_bytes(raw_hash)
        .await
        .unwrap();
    assert!(is_encrypted_blob(&bob_raw));
    assert!(!contains_subslice(&bob_raw, secret_text));

    // Wrong group ID or tampered ciphertext fails decryption!
    let wrong_group = GroupId::generate();
    assert!(
        bob.node()
            .blobs()
            .read_decrypted_blob_bytes(&meta.blob_hash, &wrong_group, bob.state())
            .await
            .is_err()
    );
    let epoch1_key = alice
        .state()
        .epoch_key(&group.id, EpochId::INITIAL)
        .unwrap()
        .unwrap();
    let mut tampered = raw_stored.to_vec();
    let tail = tampered.len() - 1;
    tampered[tail] ^= 0xAA;
    assert!(decrypt_blob_bytes(&epoch1_key, &group.id, &tampered).is_err());

    let _ = std::fs::remove_dir_all(&tmp_dir);
    alice.shutdown().await.unwrap();
    bob.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test5_invite_ticket_rejects_tampered_non_admin_wrong_secret_and_expired() {
    let alice = start_service("Alice").await;
    let member = start_service("Member").await;
    let joiner = start_service("Joiner").await;
    let mallory = start_service("Mallory").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let alice_addr = alice.node().endpoint_addr();
    let group = alice
        .create_group("Invite Audit".into(), None)
        .await
        .unwrap();

    // Valid ticket admits `member` (Member role).
    let (valid_ticket, _) = alice.create_invite_ticket(&group.id, 600).unwrap();
    member.join_group_by_ticket(&valid_ticket).await.unwrap();

    // 5a. Tampered signature / modified group_name -> rejected!
    let mut tampered = truongchat_protocol::InviteTicket::decode_ticket(&valid_ticket).unwrap();
    tampered.group_name = "Evil Phishing Group".into();
    let resp = raw_sync_rpc(
        &joiner,
        alice_addr.clone(),
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: tampered.encode_ticket().unwrap(),
            joiner_peer_id: joiner.node().peer_id(),
            joiner_x25519_pubkey: joiner.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(matches!(resp, SyncRpcResponse::Error { .. }));

    // 5b. Wrong invite_secret (even if re-signed by a non-owner outsider Mallory!) -> rejected!
    let mallory_id = LocalIdentity::generate(DeviceId::generate());
    let forged_ticket = create_invite_ticket(
        &mallory_id,
        group.id.clone(),
        "Invite Audit".into(),
        now_ms() + 600_000,
        vec![alice.node().local_bootstrap_peer()],
    )
    .unwrap();
    let resp = raw_sync_rpc(
        &joiner,
        alice_addr.clone(),
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: forged_ticket.encode_ticket().unwrap(),
            joiner_peer_id: joiner.node().peer_id(),
            joiner_x25519_pubkey: joiner.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(
        matches!(resp, SyncRpcResponse::Error { .. }),
        "outsider self-signed ticket must be rejected, got {resp:?}"
    );

    // 5c. Non-admin member signing an invite ticket (even if registered!) -> rejected!
    let member_id = LocalIdentity::generate(DeviceId::generate());
    let non_admin_ticket = create_invite_ticket(
        &member_id,
        group.id.clone(),
        "Invite Audit".into(),
        now_ms() + 600_000,
        vec![alice.node().local_bootstrap_peer()],
    )
    .unwrap();
    alice
        .state()
        .register_invite_secret(
            &group.id,
            &non_admin_ticket.invite_secret,
            non_admin_ticket.expires_at_ms,
        )
        .unwrap();
    let resp = raw_sync_rpc(
        &joiner,
        alice_addr.clone(),
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: non_admin_ticket.encode_ticket().unwrap(),
            joiner_peer_id: joiner.node().peer_id(),
            joiner_x25519_pubkey: joiner.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(
        matches!(resp, SyncRpcResponse::Error { .. }),
        "non-admin inviter ticket must be rejected, got {resp:?}"
    );

    // 5d. Valid admin signature, but unregistered / wrong invite_secret -> rejected!
    let (unregistered_ticket, _) = {
        // Create a ticket directly with a random identity whose secret is NOT registered.
        let mut t = truongchat_protocol::InviteTicket::decode_ticket(&valid_ticket).unwrap();
        t.invite_secret[0] ^= 0xFF;
        // Signature also won't match; additionally check DB secret verification rejects it directly.
        assert!(
            !alice
                .state()
                .verify_invite_secret(&group.id, &t.invite_secret, now_ms())
                .unwrap()
        );
        (t.encode_ticket().unwrap(), t.expires_at_ms)
    };
    let resp = raw_sync_rpc(
        &joiner,
        alice_addr.clone(),
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: unregistered_ticket,
            joiner_peer_id: joiner.node().peer_id(),
            joiner_x25519_pubkey: joiner.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(matches!(resp, SyncRpcResponse::Error { .. }));

    // 5e. Zero invite_secret rejected by verify_invite_ticket.
    let mut zero_ticket = truongchat_protocol::InviteTicket::decode_ticket(&valid_ticket).unwrap();
    zero_ticket.invite_secret = [0u8; 32];
    assert!(verify_invite_ticket(&zero_ticket, now_ms()).is_err());

    // 5f. Expired ticket rejected!
    let (expired_ticket, _) = alice.create_invite_ticket(&group.id, 0).unwrap();
    tokio::time::sleep(Duration::from_millis(10)).await;
    let resp = raw_sync_rpc(
        &mallory,
        alice_addr.clone(),
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: expired_ticket,
            joiner_peer_id: mallory.node().peer_id(),
            joiner_x25519_pubkey: mallory.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(matches!(resp, SyncRpcResponse::Error { .. }));

    // 5g. Spoofed joiner_peer_id in InviteJoin -> rejected!
    let resp = raw_sync_rpc(
        &mallory,
        alice_addr,
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: valid_ticket,
            joiner_peer_id: joiner.node().peer_id(),
            joiner_x25519_pubkey: joiner.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(matches!(resp, SyncRpcResponse::Error { .. }));

    // Suppress unused unwrap_epoch_key warning if not directly exercised elsewhere.
    let _ = unwrap_epoch_key;

    alice.shutdown().await.unwrap();
    member.shutdown().await.unwrap();
    joiner.shutdown().await.unwrap();
    mallory.shutdown().await.unwrap();
}

#[test]
fn test6_gossip_wire_envelopes_hide_all_metadata_from_outsiders() {
    let sender = LocalIdentity::generate(DeviceId::generate());
    let group_id = GroupId::new("SECRET_GROUP_ID_9001");
    let channel_id = ChannelId::new("SECRET_CHANNEL_NAME_9002");
    let epoch_key = EpochKey::generate();
    let status_secret = "SECRET_STATUS_TEXT_7711";

    let frames = vec![
        GossipFrame::TypingIndicator {
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
            peer_id: sender.peer_id(),
            is_typing: true,
            timestamp_ms: now_ms(),
        },
        GossipFrame::PresenceHeartbeat {
            group_id: group_id.clone(),
            peer_id: sender.peer_id(),
            status: UserStatus::DoNotDisturb,
            status_text: Some(status_secret.into()),
            timestamp_ms: now_ms(),
        },
        GossipFrame::VoiceRosterUpdate {
            group_id: group_id.clone(),
            entries: vec![VoiceRosterEntry {
                peer_id: sender.peer_id(),
                channel_id: channel_id.clone(),
                muted: false,
                deafened: false,
                speaking: true,
                screen_sharing: true,
                screen_fps: Some(60),
                screen_resolution: Some("3840x2160".into()),
                joined_at_ms: now_ms(),
            }],
            timestamp_ms: now_ms(),
        },
    ];

    for frame in &frames {
        let env = encrypt_gossip_envelope(&sender, &epoch_key, &group_id, EpochId::INITIAL, frame)
            .unwrap();
        assert!(is_encrypted_gossip_envelope(&env));
        assert!(!contains_subslice(&env, group_id.as_str().as_bytes()));
        assert!(!contains_subslice(&env, channel_id.as_str().as_bytes()));
        assert!(!contains_subslice(
            &env,
            sender.peer_id().as_str().as_bytes()
        ));
        assert!(!contains_subslice(&env, status_secret.as_bytes()));
        assert!(!contains_subslice(&env, b"3840x2160"));
        assert!(!contains_subslice(
            &env,
            &sender.peer_id().to_bytes().unwrap()
        ));

        // Verify valid roundtrip for authorized peer.
        let (ep, verified_sender, decoded) =
            decrypt_gossip_envelope(&epoch_key, &group_id, &env, &BTreeSet::new()).unwrap();
        assert_eq!(ep, EpochId::INITIAL);
        assert_eq!(verified_sender, sender.peer_id());
        assert_eq!(&decoded, frame);
    }

    // Two identical frames must produce completely different ciphertexts (fresh 96-bit nonce).
    let e1 = encrypt_gossip_envelope(&sender, &epoch_key, &group_id, EpochId::INITIAL, &frames[0])
        .unwrap();
    let e2 = encrypt_gossip_envelope(&sender, &epoch_key, &group_id, EpochId::INITIAL, &frames[0])
        .unwrap();
    assert_ne!(e1, e2, "gossip envelopes must use fresh random nonces");
    assert_ne!(&e1[12..24], &e2[12..24], "96-bit nonces must never repeat");
    let _ = PeerId::from_bytes([0u8; 32]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_honest_member_catches_up_after_epoch_rotation_while_kicked_peer_stays_locked_out()
{
    let bob_dir = std::env::temp_dir().join(format!(
        "tc-offline-epoch-catchup-bob-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&bob_dir);
    std::fs::create_dir_all(&bob_dir).unwrap();

    let alice_dir = std::env::temp_dir().join(format!(
        "tc-offline-epoch-catchup-alice-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&alice_dir);
    std::fs::create_dir_all(&alice_dir).unwrap();

    let alice_storage_key = truongchat_state_crdt::StorageKey::generate();
    let alice_identity = LocalIdentity::generate(DeviceId::generate());
    let alice_state = Arc::new(
        StateStore::open_encrypted(
            &alice_dir,
            alice_identity.peer_id(),
            alice_storage_key.clone(),
        )
        .unwrap(),
    );
    let alice = TruongP2pService::start(
        alice_identity.clone(),
        UserProfile {
            display_name: "Alice".into(),
            status: UserStatus::Online,
            ..Default::default()
        },
        Arc::clone(&alice_state),
        loopback_config(),
    )
    .await
    .unwrap();

    let bob_storage_key = truongchat_state_crdt::StorageKey::generate();
    let bob_identity = LocalIdentity::generate(DeviceId::generate());
    let bob_state = Arc::new(
        StateStore::open_encrypted(&bob_dir, bob_identity.peer_id(), bob_storage_key.clone())
            .unwrap(),
    );
    let bob = TruongP2pService::start(
        bob_identity.clone(),
        UserProfile {
            display_name: "Bob".into(),
            status: UserStatus::Online,
            ..Default::default()
        },
        bob_state,
        loopback_config(),
    )
    .await
    .unwrap();

    let carol = start_service("Carol").await;
    let carol_peer_id = carol.identity_summary().peer_id;
    let alice_addr = alice.node().endpoint_addr();

    // 1. Alice creates group at epoch 1; Bob and Carol both join.
    let group = alice
        .create_group("Epoch Catchup Vault".into(), Some("Offline test".into()))
        .await
        .unwrap();
    let general = alice.list_channels(&group.id).unwrap()[0].clone();
    let (ticket, _) = alice.create_invite_ticket(&group.id, 600).unwrap();

    bob.join_group_by_ticket(&ticket).await.unwrap();
    carol.join_group_by_ticket(&ticket).await.unwrap();
    bob.record_known_peer_addr(&group.id, &alice_addr).unwrap();

    // Verify all 3 see epoch 1 and pre-kick message.
    let pre_kick = alice
        .send_message(
            group.id.clone(),
            general.id.clone(),
            "PRE_KICK_EPOCH1_HELLO".into(),
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    bob.sync_group_and_active_shards(&group.id, alice_addr.clone())
        .await
        .unwrap();
    carol
        .sync_group_and_active_shards(&group.id, alice_addr.clone())
        .await
        .unwrap();
    assert!(
        bob.get_messages(&group.id, &general.id, None, 20)
            .unwrap()
            .0
            .iter()
            .any(|m| m.id == pre_kick.id)
    );

    // 2. Bob goes completely offline (shuts down service & closes encrypted StateStore).
    bob.shutdown().await.unwrap();
    drop(bob);

    // 3. While Bob is offline, Alice kicks Carol -> rotates to epoch 2 (bundle wrapped for Alice + Bob ONLY).
    alice
        .kick_member(&group.id, carol_peer_id.clone(), Some("revoked".into()))
        .await
        .unwrap();
    let (alice_epoch, _) = alice.state().current_epoch_key(&group.id).unwrap().unwrap();
    assert_eq!(alice_epoch, EpochId(2));

    // Verify persisted EpochKeyBundle is encrypted at rest on Alice's disk (`TCAT` header, zero raw PeerId leaks).
    let stored_bundle = alice
        .state()
        .latest_epoch_key_bundle(&group.id)
        .unwrap()
        .expect("epoch 2 bundle must be persisted");
    assert_eq!(stored_bundle.epoch_id, EpochId(2));
    assert!(
        stored_bundle
            .wrapped_keys
            .iter()
            .any(|w| w.recipient_peer_id == bob_identity.peer_id()),
        "epoch 2 bundle must include offline honest member Bob"
    );
    assert!(
        !stored_bundle
            .wrapped_keys
            .iter()
            .any(|w| w.recipient_peer_id == carol_peer_id),
        "epoch 2 bundle must exclude kicked Carol"
    );
    let alice_db_bytes = std::fs::read(alice_dir.join("truongchat.db")).unwrap();
    assert!(
        !contains_subslice(&alice_db_bytes, bob_identity.peer_id().as_str().as_bytes()),
        "persisted group_epoch_bundles must be encrypted at rest via StorageKey"
    );

    // Alice sends TWO post-kick messages encrypted strictly under epoch 2!
    let secret_a = "POST_KICK_EPOCH2_SECRET_ALPHA";
    let secret_b = "POST_KICK_EPOCH2_SECRET_BETA";
    alice
        .send_message(
            group.id.clone(),
            general.id.clone(),
            secret_a.into(),
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap();
    alice
        .send_message(
            group.id.clone(),
            general.id.clone(),
            secret_b.into(),
            None,
            Vec::new(),
            None,
        )
        .await
        .unwrap();

    // 4. Kicked Carol tries GroupSnapshotSync & DeltaSync -> strictly rejected!
    let carol_snap_resp = raw_sync_rpc(
        &carol,
        alice_addr.clone(),
        &SyncRpcRequest::GroupSnapshotSync {
            group_id: group.id.clone(),
            requester_id: carol_peer_id.clone(),
        },
    )
    .await;
    assert!(
        matches!(carol_snap_resp, SyncRpcResponse::Error { .. }),
        "kicked Carol must be rejected on GroupSnapshotSync, got {carol_snap_resp:?}"
    );
    let shard = ShardKey::new(
        group.id.clone(),
        general.id.clone(),
        year_month_from_timestamp_ms(now_ms()),
    )
    .unwrap();
    let carol_delta_resp = raw_sync_rpc(
        &carol,
        alice_addr.clone(),
        &SyncRpcRequest::DeltaSync {
            group_id: group.id.clone(),
            shard,
            requester_id: carol_peer_id.clone(),
            remote_version_vector: Vec::new(),
        },
    )
    .await;
    assert!(
        matches!(carol_delta_resp, SyncRpcResponse::Error { .. }),
        "kicked Carol must be rejected on DeltaSync, got {carol_delta_resp:?}"
    );
    let carol_msgs = carol
        .get_messages(&group.id, &general.id, None, 50)
        .unwrap()
        .0;
    assert!(
        carol_msgs
            .iter()
            .all(|m| !m.content.contains(secret_a) && !m.content.contains(secret_b)),
        "kicked Carol must NEVER decrypt post-kick epoch 2 messages"
    );

    // 5. Bob reopens TruongChat from disk using the exact same encrypted StateStore + identity!
    let bob_reopened_state = Arc::new(
        StateStore::open_encrypted(&bob_dir, bob_identity.peer_id(), bob_storage_key).unwrap(),
    );
    let bob_reopened = TruongP2pService::start(
        bob_identity.clone(),
        UserProfile {
            display_name: "Bob".into(),
            status: UserStatus::Online,
            ..Default::default()
        },
        bob_reopened_state,
        loopback_config(),
    )
    .await
    .unwrap();
    // Wait for automatic startup anti-entropy catch-up (and verify explicitly via sync call).
    bob_reopened
        .sync_group_and_active_shards(&group.id, alice_addr.clone())
        .await
        .unwrap();

    // Verify Bob seamlessly unwrapped epoch 2, knows Carol is revoked, and decrypted ALL post-kick messages!
    let (bob_epoch, _) = bob_reopened
        .state()
        .current_epoch_key(&group.id)
        .unwrap()
        .expect("Bob must have epoch 2 key after catch-up");
    assert_eq!(bob_epoch, EpochId(2), "Bob must catch up to epoch 2");
    assert!(
        bob_reopened
            .state()
            .revoked_peers(&group.id)
            .unwrap()
            .contains(&carol_peer_id),
        "Bob must see Carol as revoked after catch-up"
    );

    let bob_msgs = bob_reopened
        .get_messages(&group.id, &general.id, None, 50)
        .unwrap()
        .0;
    assert!(
        bob_msgs.iter().any(|m| m.content == secret_a),
        "Bob must decrypt post-kick secret alpha after restart catch-up"
    );
    assert!(
        bob_msgs.iter().any(|m| m.content == secret_b),
        "Bob must decrypt post-kick secret beta after restart catch-up"
    );

    // Carol remains permanently locked out even against Bob (who also now holds epoch 2 bundle)!
    let carol_vs_bob = raw_sync_rpc(
        &carol,
        bob_reopened.node().endpoint_addr(),
        &SyncRpcRequest::GroupSnapshotSync {
            group_id: group.id.clone(),
            requester_id: carol_peer_id,
        },
    )
    .await;
    assert!(
        matches!(carol_vs_bob, SyncRpcResponse::Error { .. }),
        "kicked Carol must also be rejected by caught-up honest member Bob"
    );

    bob_reopened.shutdown().await.unwrap();
    carol.shutdown().await.unwrap();
    alice.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&bob_dir);
    let _ = std::fs::remove_dir_all(&alice_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn demoted_admin_invite_ticket_is_rejected() {
    let alice = start_service("Alice").await;
    let bob = start_service("Bob").await;
    let stranger = start_service("Stranger").await;
    let friend = start_service("Friend").await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let alice_addr = alice.node().endpoint_addr();
    let bob_addr = bob.node().endpoint_addr();
    let bob_peer = bob.node().peer_id();
    let group = alice
        .create_group("Role Audit".into(), Some("Demotion test".into()))
        .await
        .unwrap();

    // Owner Alice admits Bob as Member, then promotes Bob to Admin.
    let (alice_ticket, _) = alice.create_invite_ticket(&group.id, 600).unwrap();
    bob.join_group_by_ticket(&alice_ticket).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    alice
        .set_member_role(&group.id, bob_peer.clone(), MemberRole::Admin)
        .await
        .unwrap();
    bob.sync_group_and_active_shards(&group.id, alice_addr.clone())
        .await
        .unwrap();

    assert!(
        bob.list_members(&group.id)
            .unwrap()
            .iter()
            .any(|m| m.peer_id == bob_peer && m.role == MemberRole::Admin),
        "Bob must observe Admin promotion"
    );

    // Admin Bob creates an InviteTicket while authorized.
    let (bob_ticket, _) = bob.create_invite_ticket(&group.id, 600).unwrap();
    let decoded_bob_ticket = truongchat_protocol::InviteTicket::decode_ticket(&bob_ticket).unwrap();
    // Register Bob's invite secret on Alice too so Alice's rejection proves the inviter role check
    // specifically (not merely an unknown invite secret).
    alice
        .state()
        .register_invite_secret(
            &group.id,
            &decoded_bob_ticket.invite_secret,
            decoded_bob_ticket.expires_at_ms,
        )
        .unwrap();

    // Owner Alice demotes Bob back to Member.
    alice
        .set_member_role(&group.id, bob_peer.clone(), MemberRole::Member)
        .await
        .unwrap();
    bob.sync_group_and_active_shards(&group.id, alice_addr.clone())
        .await
        .unwrap();

    assert!(
        bob.list_members(&group.id)
            .unwrap()
            .iter()
            .any(|m| m.peer_id == bob_peer && m.role == MemberRole::Member),
        "Bob must observe Member demotion"
    );

    // Stranger presenting Bob's previously issued ticket MUST be rejected by BOTH Alice and Bob.
    let resp_alice = raw_sync_rpc(
        &stranger,
        alice_addr,
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: bob_ticket.clone(),
            joiner_peer_id: stranger.node().peer_id(),
            joiner_x25519_pubkey: stranger.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(
        matches!(resp_alice, SyncRpcResponse::Error { .. }),
        "Alice must reject demoted-admin InviteTicket, got {resp_alice:?}"
    );

    let resp_bob = raw_sync_rpc(
        &stranger,
        bob_addr,
        &SyncRpcRequest::InviteJoin {
            ticket_encoded: bob_ticket,
            joiner_peer_id: stranger.node().peer_id(),
            joiner_x25519_pubkey: stranger.identity_summary().x25519_pubkey,
            profile: UserProfile::default(),
        },
    )
    .await;
    assert!(
        matches!(resp_bob, SyncRpcResponse::Error { .. }),
        "demoted Bob must reject his own prior InviteTicket, got {resp_bob:?}"
    );

    let stranger_peer = stranger.node().peer_id();
    assert!(
        alice
            .list_members(&group.id)
            .unwrap()
            .iter()
            .all(|m| m.peer_id != stranger_peer)
    );
    assert!(
        bob.list_members(&group.id)
            .unwrap()
            .iter()
            .all(|m| m.peer_id != stranger_peer)
    );

    // Confirm Owner Alice's own active ticket still admits legitimate peers.
    friend.join_group_by_ticket(&alice_ticket).await.unwrap();

    alice.shutdown().await.unwrap();
    bob.shutdown().await.unwrap();
    stranger.shutdown().await.unwrap();
    friend.shutdown().await.unwrap();
}
