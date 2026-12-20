use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::timeout;
use truongchat_net_p2p::{BlobStoreConfig, P2pConfig, TruongP2pService, group_topic_id};
use truongchat_protocol::{BlobTransferState, DaemonEvent, DeviceId, UserProfile, UserStatus};
use truongchat_state_crdt::{
    LocalIdentity, StateStore, encrypt_delta_frame, year_month_from_timestamp_ms,
};

fn loopback_config() -> P2pConfig {
    P2pConfig {
        use_relays: false,
        blob_store: BlobStoreConfig::Memory,
        app_version: "1.0.0-test".into(),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_node_loopback_handshake_invite_gossip_blobs_and_revocation() {
    let alice = start_service("Alice").await;
    let bob = start_service("Bob").await;

    // Wait briefly for loopback socket addresses to stabilize.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Exchange endpoint addresses via MemoryLookup.
    let alice_addr = alice.node().endpoint_addr();
    let bob_addr = bob.node().endpoint_addr();
    alice.node().add_peer_addr(bob_addr.clone());
    bob.node().add_peer_addr(alice_addr.clone());

    // 1. VersionHandshake over `/truongchat/sync/1`.
    let remote_peer = timeout(
        Duration::from_secs(10),
        bob.handshake_peer(alice_addr.clone()),
    )
    .await
    .expect("handshake timeout")
    .expect("handshake failed");
    assert_eq!(remote_peer, alice.node().peer_id());

    // 2. Deterministic TopicId check.
    let group = alice
        .create_group("Loopback Squad".into(), Some("P2P test".into()))
        .await
        .expect("create group");
    assert_eq!(group_topic_id(&group.id), group_topic_id(&group.id));

    let channels = alice.list_channels(&group.id).unwrap();
    assert_eq!(channels.len(), 1);
    let general = &channels[0];

    // 3. Multi-peer InviteTicket onboarding over `/truongchat/sync/1`.
    let (ticket, _expires) = alice
        .create_invite_ticket(&group.id, 300)
        .expect("create invite ticket");
    let mut bob_events = bob.subscribe_events();
    let joined_group = timeout(Duration::from_secs(10), bob.join_group_by_ticket(&ticket))
        .await
        .expect("invite join timeout")
        .expect("invite join failed");
    assert_eq!(joined_group.id, group.id);
    assert_eq!(joined_group.name, "Loopback Squad");

    // Allow iroh-gossip neighbor mesh to form between Alice and Bob.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 4. Encrypted CRDT delta over iroh-gossip + ephemeral typing indicator.
    let sent = alice
        .send_message(
            group.id.clone(),
            general.id.clone(),
            "Hello from Alice over iroh-gossip!".into(),
            None,
            Vec::new(),
            None,
        )
        .await
        .expect("alice send_message");

    // Wait for Bob to receive the decrypted message event.
    let got_msg = timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(DaemonEvent::MessageReceived(m)) = bob_events.recv().await
                && m.id == sent.id
            {
                return m;
            }
        }
    })
    .await
    .expect("bob did not receive encrypted gossip message");
    assert_eq!(got_msg.content, "Hello from Alice over iroh-gossip!");

    // Verify FTS5 indexed the received message on Bob's node.
    let search_hits = bob
        .search_messages(&group.id, Some(&general.id), "iroh-gossip", 5)
        .unwrap();
    assert_eq!(search_hits.len(), 1);
    assert_eq!(search_hits[0].message.id, sent.id);

    // Send ephemeral typing indicator and confirm it is NOT persisted as a message.
    alice
        .send_typing(&group.id, &general.id, true)
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(DaemonEvent::TypingChanged {
                peer_id,
                is_typing: true,
                ..
            }) = bob_events.recv().await
                && peer_id == alice.node().peer_id()
            {
                return;
            }
        }
    })
    .await
    .expect("bob did not receive typing indicator");
    let (bob_msgs, _) = bob.get_messages(&group.id, &general.id, None, 20).unwrap();
    assert_eq!(bob_msgs.len(), 1);

    // 5. Verified BLAKE3 `iroh-blobs` transfer between Alice and Bob.
    let payload: Vec<u8> = (0..128 * 1024).map(|i| (i % 251) as u8).collect();
    let expected_blake3 = *blake3::hash(&payload).as_bytes();
    let (blob_hash, blob_size) = alice
        .node()
        .blobs()
        .add_bytes(
            payload.clone(),
            &group.id,
            "application/octet-stream",
            false,
            &alice.node().peer_id(),
            alice.state().db(),
        )
        .await
        .expect("alice add_bytes");
    assert_eq!(blob_hash.to_bytes().unwrap(), expected_blake3);
    assert_eq!(blob_size, payload.len() as u64);

    let states = Arc::new(Mutex::new(Vec::new()));
    let states_clone = Arc::clone(&states);
    let dl_size = timeout(
        Duration::from_secs(10),
        bob.download_blob(
            &group.id,
            &blob_hash,
            "payload.bin",
            &[alice.node().peer_id()],
            blob_size,
            None,
            Some(Arc::new(move |p| {
                states_clone.lock().unwrap().push(p.state);
            })),
        ),
    )
    .await
    .expect("blob download timeout")
    .expect("blob download failed");
    assert_eq!(dl_size, blob_size);
    let downloaded = bob
        .node()
        .blobs()
        .read_blob_bytes(&blob_hash)
        .await
        .unwrap();
    assert_eq!(downloaded, payload);
    assert!(
        states
            .lock()
            .unwrap()
            .contains(&BlobTransferState::Completed)
    );

    // 6. Kick & revoke Bob (rotates epoch to 2) -> Bob's subsequent encrypted delta is rejected.
    alice
        .kick_member(&group.id, bob.node().peer_id(), Some("test revoke".into()))
        .await
        .expect("kick bob");
    let revoked = alice.state().revoked_peers(&group.id).unwrap();
    assert!(revoked.contains(&bob.node().peer_id()));

    let (epoch1_id, epoch1_key) = (
        truongchat_protocol::EpochId::INITIAL,
        bob.state()
            .epoch_key(&group.id, truongchat_protocol::EpochId::INITIAL)
            .unwrap()
            .unwrap(),
    );
    let shard = truongchat_protocol::ShardKey::new(
        group.id.clone(),
        general.id.clone(),
        year_month_from_timestamp_ms(sent.timestamp_ms),
    )
    .unwrap();
    let forged = encrypt_delta_frame(
        &epoch1_key,
        group.id.clone(),
        shard,
        epoch1_id,
        bob.node().peer_id(),
        b"revoked payload",
    )
    .unwrap();
    assert!(truongchat_state_crdt::decrypt_delta_frame(&forged, &epoch1_key, &revoked).is_err());

    alice.shutdown().await.unwrap();
    bob.shutdown().await.unwrap();
}
