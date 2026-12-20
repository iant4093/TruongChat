//! End-to-end integration tests exercising `P2pDaemonBackend` (real `TruongP2pService` +
//! Loro CRDT + SQLite WAL/FTS5 + `iroh-blobs`) over real `truongchat-ipc` (`IpcServer` + `IpcClient`).

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use truongchat_daemon::{
    DaemonBackend, DaemonConfig, P2pBackendOptions, P2pDaemonBackend, run_daemon_with_backend,
    run_daemon_with_p2p_options,
};
use truongchat_ipc::{IpcClient, IpcEndpoint, IpcServer};
use truongchat_protocol::{
    ChannelKind, DaemonEvent, DaemonRequest, DaemonResponse, INVITE_TICKET_PREFIX,
};
use truongchat_state_crdt::{decode_and_verify_invite_ticket, now_ms};

async fn recv_matching_event<F>(
    events: &mut mpsc::Receiver<DaemonEvent>,
    mut predicate: F,
) -> DaemonEvent
where
    F: FnMut(&DaemonEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(evt) = events.recv().await {
            if predicate(&evt) {
                return evt;
            }
        }
        panic!("IPC event stream closed before expected event arrived");
    })
    .await
    .expect("timed out waiting for expected DaemonEvent")
}

#[tokio::test]
async fn p2p_daemon_ipc_full_lifecycle_e2e() {
    let dir = std::env::temp_dir().join(format!(
        "tc-p2p-ipc-e2e-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let endpoint = IpcEndpoint::for_dir(&dir);
    let config = DaemonConfig {
        data_dir: dir.clone(),
        ipc_endpoint: endpoint.clone(),
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = oneshot::channel();
    let daemon_task = tokio::spawn(run_daemon_with_p2p_options(
        config,
        P2pBackendOptions::ephemeral(),
        shutdown_tx,
        shutdown_rx,
        Some(ready_tx),
    ));

    let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("daemon ready timeout")
        .expect("daemon ready info");
    assert!(ready.loopback_ws_url.starts_with("ws://127.0.0.1:"));

    let client = IpcClient::connect(endpoint)
        .await
        .expect("connect to P2P daemon over IPC");
    let mut events = client.subscribe_events();
    tokio::time::sleep(Duration::from_millis(25)).await;

    // 1. Identity verification
    let DaemonResponse::Identity(identity) = client
        .request(DaemonRequest::GetIdentity)
        .await
        .expect("GetIdentity RPC")
    else {
        panic!("expected DaemonResponse::Identity");
    };
    assert_eq!(identity.peer_id.as_str().len(), 64);
    assert_eq!(identity.x25519_pubkey.as_str().len(), 64);
    assert!(!identity.devices.is_empty());

    // 2. Create group & observe GroupUpdated broadcast
    let DaemonResponse::GroupCreated(group) = client
        .request(DaemonRequest::CreateGroup {
            name: "Phase 1 Mesh Crew".into(),
            description: Some("Real P2P + CRDT integration group".into()),
        })
        .await
        .expect("CreateGroup RPC")
    else {
        panic!("expected DaemonResponse::GroupCreated");
    };
    assert_eq!(group.name, "Phase 1 Mesh Crew");
    assert_eq!(group.member_count, 1);

    let group_evt = recv_matching_event(
        &mut events,
        |e| matches!(e, DaemonEvent::GroupUpdated(g) if g.id == group.id),
    )
    .await;
    assert!(matches!(group_evt, DaemonEvent::GroupUpdated(g) if g.id == group.id));

    // 3. Create channel & observe ChannelUpdated broadcast
    let DaemonResponse::ChannelCreated(channel) = client
        .request(DaemonRequest::CreateChannel {
            group_id: group.id.clone(),
            name: "engineering".into(),
            kind: ChannelKind::Text,
            topic: Some("Loro CRDT + FTS5 sync".into()),
        })
        .await
        .expect("CreateChannel RPC")
    else {
        panic!("expected DaemonResponse::ChannelCreated");
    };
    assert_eq!(channel.name, "engineering");

    let ch_evt = recv_matching_event(
        &mut events,
        |e| matches!(e, DaemonEvent::ChannelUpdated(c) if c.id == channel.id),
    )
    .await;
    assert!(matches!(ch_evt, DaemonEvent::ChannelUpdated(c) if c.id == channel.id));

    // 4. Send message & observe MessageReceived broadcast
    let DaemonResponse::MessageSent(msg) = client
        .request(DaemonRequest::SendMessage {
            group_id: group.id.clone(),
            channel_id: channel.id.clone(),
            content: "Quasar telemetry synced cleanly over iroh QUIC mesh!".into(),
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
        })
        .await
        .expect("SendMessage RPC")
    else {
        panic!("expected DaemonResponse::MessageSent");
    };
    assert_eq!(msg.author_id, identity.peer_id);

    let msg_evt = recv_matching_event(
        &mut events,
        |e| matches!(e, DaemonEvent::MessageReceived(m) if m.id == msg.id),
    )
    .await;
    assert!(matches!(msg_evt, DaemonEvent::MessageReceived(m) if m.id == msg.id));

    // 5. SQLite FTS5 full-text search
    let DaemonResponse::SearchResults(hits) = client
        .request(DaemonRequest::SearchMessages {
            group_id: group.id.clone(),
            channel_id: Some(channel.id.clone()),
            query: "Quasar telemetry".into(),
            limit: 10,
        })
        .await
        .expect("SearchMessages RPC")
    else {
        panic!("expected DaemonResponse::SearchResults");
    };
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.id, msg.id);
    assert!(hits[0].snippet.contains("Quasar"));

    // 6. Edit, react, and pin message (verifying live event broadcasts)
    let DaemonResponse::MessageSent(edited) = client
        .request(DaemonRequest::EditMessage {
            group_id: group.id.clone(),
            channel_id: channel.id.clone(),
            message_id: msg.id.clone(),
            new_content: "Quasar telemetry verified end-to-end!".into(),
        })
        .await
        .expect("EditMessage RPC")
    else {
        panic!("expected edited MessageSent");
    };
    assert!(edited.edited_at_ms.is_some());
    let _ = recv_matching_event(
        &mut events,
        |e| matches!(e, DaemonEvent::MessageEdited(m) if m.id == msg.id),
    )
    .await;

    assert_eq!(
        client
            .request(DaemonRequest::ToggleReaction {
                group_id: group.id.clone(),
                channel_id: channel.id.clone(),
                message_id: msg.id.clone(),
                emoji: "🚀".into(),
                emote_id: None,
            })
            .await
            .expect("ToggleReaction RPC"),
        DaemonResponse::Ack
    );
    let _ = recv_matching_event(
        &mut events,
        |e| matches!(e, DaemonEvent::ReactionChanged(r) if r.message_id == msg.id && r.added),
    )
    .await;

    assert_eq!(
        client
            .request(DaemonRequest::SendTyping {
                group_id: group.id.clone(),
                channel_id: channel.id.clone(),
                is_typing: true,
            })
            .await
            .expect("SendTyping RPC"),
        DaemonResponse::Ack
    );
    let _ = recv_matching_event(&mut events, |e| {
        matches!(
            e,
            DaemonEvent::TypingChanged { channel_id, is_typing: true, .. } if *channel_id == channel.id
        )
    })
    .await;

    // 7. Generate and cryptographically validate signed multi-peer invite ticket
    let DaemonResponse::InviteTicket {
        ticket,
        expires_at_ms,
    } = client
        .request(DaemonRequest::CreateInviteTicket {
            group_id: group.id.clone(),
            ttl_secs: 3600,
        })
        .await
        .expect("CreateInviteTicket RPC")
    else {
        panic!("expected DaemonResponse::InviteTicket");
    };
    assert!(ticket.starts_with(INVITE_TICKET_PREFIX));
    assert!(expires_at_ms > now_ms());

    let verified = decode_and_verify_invite_ticket(&ticket, now_ms())
        .expect("signed invite ticket must verify cryptographically");
    assert_eq!(verified.group_id, group.id);
    assert_eq!(verified.group_name, "Phase 1 Mesh Crew");
    assert_eq!(verified.inviter_peer_id, identity.peer_id);
    assert!(!verified.bootstrap_peers.is_empty());
    assert_eq!(verified.bootstrap_peers[0].peer_id, identity.peer_id);

    // 8. Clean shutdown
    assert_eq!(
        client
            .request(DaemonRequest::Shutdown)
            .await
            .expect("Shutdown RPC"),
        DaemonResponse::Ack
    );
    client.close();
    tokio::time::timeout(Duration::from_secs(5), daemon_task)
        .await
        .expect("daemon shutdown timeout")
        .expect("daemon join")
        .expect("daemon clean exit");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn p2p_daemon_disk_blobs_and_svg_media_guard_e2e() {
    let dir = std::env::temp_dir().join(format!(
        "tc-p2p-blob-e2e-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let endpoint = IpcEndpoint::for_dir(&dir);
    let server = IpcServer::bind(endpoint.clone()).expect("bind IPC server");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = oneshot::channel();

    let backend: Arc<dyn DaemonBackend> = Arc::new(
        P2pDaemonBackend::start(
            P2pBackendOptions::disk_without_keyring(dir.join("state")),
            server.event_sender(),
            shutdown_tx.clone(),
        )
        .await
        .expect("start disk P2pDaemonBackend"),
    );

    let daemon_task = tokio::spawn(run_daemon_with_backend(
        server,
        backend,
        shutdown_tx,
        shutdown_rx,
        Some(ready_tx),
    ));

    let _ = tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("ready timeout")
        .expect("ready");

    let client = IpcClient::connect(endpoint).await.expect("connect");
    let mut events = client.subscribe_events();
    tokio::time::sleep(Duration::from_millis(25)).await;

    // SVG upload must be rejected by media_guard
    let svg_path = dir.join("evil.svg");
    std::fs::write(&svg_path, b"<svg onload=\"alert(1)\"></svg>").expect("write svg");
    let svg_res = client
        .request(DaemonRequest::UploadBlob {
            file_path: svg_path.to_string_lossy().into_owned(),
            mime_type: "image/svg+xml".into(),
            group_id: None,
        })
        .await
        .expect("UploadBlob RPC");
    assert!(
        matches!(svg_res, DaemonResponse::Error { ref code, .. } if code == "media_rejected"),
        "expected media_rejected for SVG, got {svg_res:?}"
    );

    // Valid plain-text blob upload + local export via DownloadBlob
    let txt_path = dir.join("notes.txt");
    let payload = b"TruongChat content-addressed FsStore blob test";
    std::fs::write(&txt_path, payload).expect("write txt");
    let DaemonResponse::BlobUploaded(meta) = client
        .request(DaemonRequest::UploadBlob {
            file_path: txt_path.to_string_lossy().into_owned(),
            mime_type: "text/plain".into(),
            group_id: None,
        })
        .await
        .expect("UploadBlob txt RPC")
    else {
        panic!("expected BlobUploaded");
    };
    assert_eq!(meta.size_bytes, payload.len() as u64);
    assert_eq!(meta.blob_hash.as_str().len(), 64);

    let _ = recv_matching_event(
        &mut events,
        |e| matches!(e, DaemonEvent::BlobProgress(p) if p.blob_hash == meta.blob_hash),
    )
    .await;

    let out_path = dir.join("exported.txt");
    let DaemonResponse::BlobDownloadStarted { blob_hash } = client
        .request(DaemonRequest::DownloadBlob {
            blob_hash: meta.blob_hash.clone(),
            destination_path: out_path.to_string_lossy().into_owned(),
        })
        .await
        .expect("DownloadBlob RPC")
    else {
        panic!("expected BlobDownloadStarted");
    };
    assert_eq!(blob_hash, meta.blob_hash);
    assert_eq!(std::fs::read(&out_path).expect("read exported"), payload);

    assert_eq!(
        client.request(DaemonRequest::Shutdown).await.unwrap(),
        DaemonResponse::Ack
    );
    client.close();
    tokio::time::timeout(Duration::from_secs(5), daemon_task)
        .await
        .expect("shutdown timeout")
        .expect("join")
        .expect("clean exit");

    let _ = std::fs::remove_dir_all(&dir);
}
