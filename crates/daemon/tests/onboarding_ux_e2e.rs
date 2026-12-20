//! Fresh-install onboarding end-to-end tests verifying first-launch UX, profile persistence,
//! default channel provisioning, invites, messaging, file attachments, 1-click voice join/leave,
//! and plain-English error messages over real `truongchat-ipc`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, watch};
use truongchat_daemon::{DaemonConfig, P2pBackendOptions, run_daemon_with_p2p_options};
use truongchat_ipc::{IpcClient, IpcEndpoint};
use truongchat_protocol::{
    BootstrapPeer, ChannelKind, DaemonRequest, DaemonResponse, GroupId, INVITE_TICKET_PREFIX,
    InviteTicket, PROTOCOL_VERSION, PeerId, SignatureHex, UserProfile, UserStatus,
};
use truongchat_state_crdt::{
    MemorySecretStore, SecretStore, decode_and_verify_invite_ticket, now_ms,
};

async fn spawn_disk_daemon(
    dir: &std::path::Path,
    secret_store: Arc<dyn SecretStore>,
) -> (
    IpcEndpoint,
    String,
    tokio::task::JoinHandle<Result<(), truongchat_daemon::DaemonError>>,
) {
    let endpoint = IpcEndpoint::for_dir(dir);
    let config = DaemonConfig {
        data_dir: dir.to_path_buf(),
        ipc_endpoint: endpoint.clone(),
    };
    let options = P2pBackendOptions {
        data_dir: Some(dir.to_path_buf()),
        secret_store,
        secret_account: "onboarding-test".to_owned(),
        use_relays: false,
        live_audio: false,
        vault_kdf: Some(truongchat_state_crdt::VaultKdfParams::for_tests()),
    };
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = oneshot::channel();
    let task = tokio::spawn(run_daemon_with_p2p_options(
        config,
        options,
        shutdown_tx,
        shutdown_rx,
        Some(ready_tx),
    ));
    let ready_res = tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("daemon ready timeout");
    let Ok(ready) = ready_res else {
        let task_res = task.await.expect("join failed daemon task");
        panic!("daemon exited before signaling ready: {task_res:?}");
    };
    let token = ready
        .ipc_auth_token
        .expect("daemon must issue IPC auth token");
    (endpoint, token, task)
}

fn assert_no_technical_jargon(msg: &str) {
    let lower = msg.to_ascii_lowercase();
    for forbidden in [
        "postcard",
        "base64",
        "decodeerror",
        "serde",
        "netp2perror",
        "statecrdterror",
        "protocolerror",
        "quic",
        "epoch key",
        "missing epoch",
    ] {
        assert!(
            !lower.contains(forbidden),
            "user-facing error leaked technical term `{forbidden}`: {msg}"
        );
    }
}

#[tokio::test]
async fn fresh_install_onboarding_flow_and_persistence() {
    let dir = std::env::temp_dir().join(format!(
        "tc-onboarding-e2e-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let secret_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    // ── Session 1: Brand-new install with empty data dir ──────────────────────────────
    let (endpoint, token, daemon_task) = spawn_disk_daemon(&dir, Arc::clone(&secret_store)).await;
    let client = IpcClient::with_auth_token(endpoint, token)
        .await
        .expect("connect session 1");

    // 1. GetIdentity returns a friendly display name (never raw hex PeerId, empty, or "Peer").
    let DaemonResponse::Identity(initial_id) = client
        .request(DaemonRequest::GetIdentity)
        .await
        .expect("GetIdentity")
    else {
        panic!("expected Identity");
    };
    assert!(
        !initial_id.profile.display_name.trim().is_empty(),
        "default display name must not be empty"
    );
    assert_ne!(
        initial_id.profile.display_name,
        initial_id.peer_id.as_str(),
        "default display name must not be raw PeerId hex"
    );
    assert_ne!(
        initial_id.profile.display_name, "Peer",
        "default display name should be friendly, not generic 'Peer'"
    );

    // 2. Empty display name returns a friendly validation error.
    let blank_res = client
        .request(DaemonRequest::UpdateProfile {
            profile: UserProfile {
                display_name: "   ".into(),
                status: UserStatus::Online,
                status_text: None,
                avatar_blob: None,
                banner_blob: None,
                group_nicknames: BTreeMap::new(),
            },
        })
        .await
        .expect("UpdateProfile blank");
    let DaemonResponse::Error {
        code: blank_code,
        message: blank_msg,
    } = blank_res
    else {
        panic!("expected Error for blank display name, got {blank_res:?}");
    };
    assert_eq!(blank_code, "invalid_name");
    assert_no_technical_jargon(&blank_msg);

    // 3. Valid display name saves cleanly and trims surrounding whitespace.
    let DaemonResponse::Identity(updated_id) = client
        .request(DaemonRequest::UpdateProfile {
            profile: UserProfile {
                display_name: "  Maya Lin  ".into(),
                status: UserStatus::Online,
                status_text: Some("Ready to game".into()),
                avatar_blob: None,
                banner_blob: None,
                group_nicknames: BTreeMap::new(),
            },
        })
        .await
        .expect("UpdateProfile valid")
    else {
        panic!("expected Identity");
    };
    assert_eq!(updated_id.profile.display_name, "Maya Lin");

    // 4. Clean shutdown + restart verifies profile and peer_id persist on disk.
    assert_eq!(
        client.request(DaemonRequest::Shutdown).await.unwrap(),
        DaemonResponse::Ack
    );
    client.close();
    tokio::time::timeout(Duration::from_secs(5), daemon_task)
        .await
        .expect("shutdown session 1")
        .expect("join session 1")
        .expect("clean exit session 1");

    // ── Session 2: Instant restart on same data dir ───────────────────────────────────
    let (endpoint2, token2, daemon_task2) =
        spawn_disk_daemon(&dir, Arc::clone(&secret_store)).await;
    let client2 = IpcClient::with_auth_token(endpoint2, token2)
        .await
        .expect("connect session 2");

    let DaemonResponse::Identity(restarted_id) = client2
        .request(DaemonRequest::GetIdentity)
        .await
        .expect("GetIdentity after restart")
    else {
        panic!("expected Identity after restart");
    };
    assert_eq!(restarted_id.peer_id, initial_id.peer_id);
    assert_eq!(restarted_id.profile.display_name, "Maya Lin");
    assert_eq!(
        restarted_id.profile.status_text.as_deref(),
        Some("Ready to game")
    );

    // 5. CreateGroup immediately provisions both #general (Text) and Lounge (Voice).
    let DaemonResponse::GroupCreated(group) = client2
        .request(DaemonRequest::CreateGroup {
            name: "Game Night".into(),
            description: None,
        })
        .await
        .expect("CreateGroup")
    else {
        panic!("expected GroupCreated");
    };
    assert_eq!(group.name, "Game Night");
    assert_eq!(group.member_count, 1);

    let DaemonResponse::Channels(channels) = client2
        .request(DaemonRequest::ListChannels {
            group_id: group.id.clone(),
        })
        .await
        .expect("ListChannels")
    else {
        panic!("expected Channels");
    };
    let general = channels
        .iter()
        .find(|c| c.name == "general" && c.kind == ChannelKind::Text)
        .expect("#general text channel must be provisioned");
    let lounge = channels
        .iter()
        .find(|c| c.name == "Lounge" && c.kind == ChannelKind::Voice)
        .expect("Lounge voice channel must be provisioned");

    // 6. CreateInviteTicket produces a valid, verifiable ticket right away.
    let DaemonResponse::InviteTicket {
        ticket,
        expires_at_ms,
    } = client2
        .request(DaemonRequest::CreateInviteTicket {
            group_id: group.id.clone(),
            ttl_secs: 24 * 3600,
        })
        .await
        .expect("CreateInviteTicket")
    else {
        panic!("expected InviteTicket");
    };
    assert!(ticket.starts_with(INVITE_TICKET_PREFIX));
    assert!(expires_at_ms > now_ms());
    let decoded = decode_and_verify_invite_ticket(&ticket, now_ms()).expect("verify ticket");
    assert_eq!(decoded.group_id, group.id);
    assert_eq!(decoded.group_name, "Game Night");

    // 7. SendMessage and UploadBlob + attachment work cleanly with zero epoch-key errors.
    let sample_file = dir.join("welcome.txt");
    std::fs::write(&sample_file, b"hello from onboarding test").expect("write sample file");
    let DaemonResponse::BlobUploaded(attachment) = client2
        .request(DaemonRequest::UploadBlob {
            file_path: sample_file.to_string_lossy().into_owned(),
            mime_type: "text/plain".into(),
            group_id: Some(group.id.clone()),
        })
        .await
        .expect("UploadBlob")
    else {
        panic!("expected BlobUploaded");
    };
    let DaemonResponse::MessageSent(msg) = client2
        .request(DaemonRequest::SendMessage {
            group_id: group.id.clone(),
            channel_id: general.id.clone(),
            content: "Welcome to Game Night!".into(),
            reply_to: None,
            attachments: vec![attachment],
            link_preview: None,
        })
        .await
        .expect("SendMessage")
    else {
        panic!("expected MessageSent");
    };
    assert_eq!(msg.content, "Welcome to Game Night!");
    assert_eq!(msg.attachments.len(), 1);

    // 8. 1-click JoinVoiceChannel & LeaveVoiceChannel succeed even without microphone access.
    let DaemonResponse::VoiceJoined(voice_snap) = client2
        .request(DaemonRequest::JoinVoiceChannel {
            group_id: group.id.clone(),
            channel_id: lounge.id.clone(),
        })
        .await
        .expect("JoinVoiceChannel")
    else {
        panic!("expected VoiceJoined");
    };
    assert_eq!(voice_snap.channel_id, lounge.id);
    assert_eq!(voice_snap.participants.len(), 1);
    assert_eq!(
        client2
            .request(DaemonRequest::LeaveVoiceChannel)
            .await
            .expect("LeaveVoiceChannel"),
        DaemonResponse::Ack
    );

    // 9. Friendly errors on empty, invalid, and expired invite codes.
    let empty_invite = client2
        .request(DaemonRequest::JoinGroupByTicket {
            ticket: "   ".into(),
        })
        .await
        .expect("JoinGroupByTicket empty");
    let DaemonResponse::Error {
        code: empty_code,
        message: empty_msg,
    } = empty_invite
    else {
        panic!("expected Error for empty invite, got {empty_invite:?}");
    };
    assert_eq!(empty_code, "invalid_ticket");
    assert_no_technical_jargon(&empty_msg);

    let bad_invite = client2
        .request(DaemonRequest::JoinGroupByTicket {
            ticket: "not-a-real-invite".into(),
        })
        .await
        .expect("JoinGroupByTicket invalid");
    let DaemonResponse::Error {
        code: bad_code,
        message: bad_msg,
    } = bad_invite
    else {
        panic!("expected Error for invalid invite, got {bad_invite:?}");
    };
    assert_eq!(bad_code, "invalid_ticket");
    assert_no_technical_jargon(&bad_msg);

    let expired_ticket = InviteTicket {
        version: PROTOCOL_VERSION,
        group_id: GroupId::generate(),
        group_name: "Old Group".into(),
        invite_secret: [7u8; 32],
        expires_at_ms: now_ms().saturating_sub(60_000),
        inviter_peer_id: PeerId::from_bytes([1u8; 32]),
        admin_sig: SignatureHex::from_bytes([0u8; 64]),
        bootstrap_peers: vec![BootstrapPeer {
            peer_id: PeerId::from_bytes([1u8; 32]),
            relay_url: None,
            direct_addrs: Vec::new(),
        }],
    }
    .encode_ticket()
    .expect("encode expired ticket");
    let expired_invite = client2
        .request(DaemonRequest::JoinGroupByTicket {
            ticket: expired_ticket,
        })
        .await
        .expect("JoinGroupByTicket expired");
    let DaemonResponse::Error {
        code: exp_code,
        message: exp_msg,
    } = expired_invite
    else {
        panic!("expected Error for expired invite, got {expired_invite:?}");
    };
    assert!(
        exp_code == "ticket_expired" || exp_code == "invalid_ticket",
        "unexpected error code for expired ticket: {exp_code}"
    );
    assert_no_technical_jargon(&exp_msg);

    // Clean shutdown.
    assert_eq!(
        client2.request(DaemonRequest::Shutdown).await.unwrap(),
        DaemonResponse::Ack
    );
    client2.close();
    tokio::time::timeout(Duration::from_secs(5), daemon_task2)
        .await
        .expect("shutdown session 2")
        .expect("join session 2")
        .expect("clean exit session 2");

    let _ = std::fs::remove_dir_all(&dir);
}
