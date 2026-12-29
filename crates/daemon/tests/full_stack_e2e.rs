//! Full 2-peer real-stack end-to-end daemon test suite.
//!
//! Spawns TWO real `P2pDaemonBackend` daemons (Alice & Bob) over TWO real authenticated
//! `IpcServer` + `IpcClient` sockets talking over real `iroh 1.7` loopback QUIC:
//! 1. Transparent at-rest encryption, profiles, group & channel creation, signed invite ticket.
//! 2. Real `/truongchat/sync/1` join over loopback QUIC, member count (`2/10`) and channels synced.
//! 3. Live messaging (`MessageReceived`), edit, reaction toggle, pin, and FTS5 search on both peers.
//! 4. `TCEB`-encrypted blob upload by Alice & download/decrypt by Bob over real `iroh-blobs`.
//! 5. Mutual Safety Number fingerprint match & persistent verification + event.
//! 6. Voice channel join, peer volume/mute/deafen/PTT, soundboard clip, 4K60 screen share + `TCV1`
//!    keyframe over authenticated loopback WebSocket.
//! 7. `KickMember` epoch rotation (`epoch_id + 1`) & post-kick secret isolation.
//! 8. Passcode Lock, lock + full `data_dir` plaintext scan (0 hits), restart locked & fail-closed
//!    `app_locked` rejection, unlock + restored history/search, `LeaveGroup` + zero orphaned files.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use truongchat_daemon::{
    DaemonConfig, DaemonReadyInfo, P2pBackendOptions, run_daemon_with_p2p_options,
};
use truongchat_ipc::{IpcClient, IpcEndpoint, IpcError, ipc_auth_token_path, read_auth_token};
use truongchat_protocol::{
    ChannelKind, DaemonEvent, DaemonRequest, DaemonResponse, LoopbackVideoPacket,
    ScreenShareConfig, UserProfile, UserStatus, VideoCodec, ViewerCodecCapabilities,
};
use truongchat_state_crdt::{MemorySecretStore, SecretStore, VaultKdfParams};

struct PeerHarness {
    data_dir: PathBuf,
    endpoint: IpcEndpoint,
    ready: DaemonReadyInfo,
    client: IpcClient,
    events: mpsc::Receiver<DaemonEvent>,
    task: tokio::task::JoinHandle<Result<(), truongchat_daemon::DaemonError>>,
}

impl PeerHarness {
    async fn start(data_dir: PathBuf, secret_store: Arc<dyn SecretStore>, label: &str) -> Self {
        std::fs::create_dir_all(&data_dir).expect("create peer data dir");
        let endpoint = IpcEndpoint::for_dir(&data_dir);
        let config = DaemonConfig {
            data_dir: data_dir.clone(),
            ipc_endpoint: endpoint.clone(),
        };
        let options = P2pBackendOptions::disk_without_keyring(data_dir.clone())
            .with_secret_store(secret_store)
            .with_vault_kdf(VaultKdfParams::for_tests());

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(run_daemon_with_p2p_options(
            config,
            options,
            shutdown_tx,
            shutdown_rx,
            Some(ready_tx),
        ));

        let ready = tokio::time::timeout(Duration::from_secs(10), ready_rx)
            .await
            .unwrap_or_else(|_| panic!("{label} daemon ready timeout"))
            .unwrap_or_else(|_| panic!("{label} daemon exited before ready"));

        let token = ready
            .ipc_auth_token
            .clone()
            .expect("daemon must issue per-launch IPC auth token");
        assert_eq!(token.len(), 64, "IPC auth token must be 32-byte hex");
        assert_eq!(
            read_auth_token(&ipc_auth_token_path(&data_dir))
                .expect("read ipc.token")
                .as_deref(),
            Some(token.as_str()),
            "ipc.token file must match daemon ready token"
        );

        // Verify unauthenticated / wrong-token connection is rejected on the real daemon socket!
        let wrong_res = IpcClient::with_auth_token(endpoint.clone(), "00".repeat(32)).await;
        assert!(
            matches!(wrong_res, Err(IpcError::Unauthorized)),
            "{label} daemon must reject wrong IPC auth token"
        );

        let client = IpcClient::with_auth_token(endpoint.clone(), token)
            .await
            .unwrap_or_else(|e| panic!("{label} authenticated IPC connect failed: {e}"));
        let events = client.subscribe_events();
        tokio::time::sleep(Duration::from_millis(25)).await;

        Self {
            data_dir,
            endpoint,
            ready,
            client,
            events,
            task,
        }
    }

    async fn req(&self, request: DaemonRequest) -> DaemonResponse {
        self.client
            .request(request)
            .await
            .expect("authenticated IPC RPC failed")
    }

    async fn shutdown(self) {
        let _ = self.client.request(DaemonRequest::Shutdown).await;
        self.client.close();
        tokio::time::timeout(Duration::from_secs(8), self.task)
            .await
            .expect("daemon shutdown timeout")
            .expect("daemon task join")
            .expect("daemon clean exit");
        assert!(
            !ipc_auth_token_path(&self.data_dir).exists(),
            "ipc.token must be removed cleanly on shutdown"
        );
        let _ = &self.endpoint;
    }
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tc-fullstack-e2e-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn read_file_waiting_for_unlock(path: &Path) -> Vec<u8> {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match std::fs::read(path) {
            Ok(bytes) => return bytes,
            Err(err) if err.raw_os_error() == Some(33) && std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                panic!("read file for plaintext scan ({}): {err}", path.display());
            }
        }
    }
}

async fn recv_matching_event<F>(
    events: &mut mpsc::Receiver<DaemonEvent>,
    timeout: Duration,
    label: &str,
    mut predicate: F,
) -> DaemonEvent
where
    F: FnMut(&DaemonEvent) -> bool,
{
    tokio::time::timeout(timeout, async {
        while let Some(evt) = events.recv().await {
            if predicate(&evt) {
                return evt;
            }
        }
        panic!("IPC event stream closed while waiting for {label}");
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

async fn wait_for<F, Fut>(timeout: Duration, label: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if f().await {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for condition: {label}");
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

async fn connect_loopback_ws(ws_url: &str, token: &str) -> TcpStream {
    let addr_str = ws_url
        .strip_prefix("ws://")
        .expect("loopback WS URL must use ws://");
    let addr: SocketAddr = addr_str.parse().expect("valid loopback socket addr");
    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to loopback WS");
    let req = format!(
        "GET / HTTP/1.1\r\n\
         Host: {addr_str}\r\n\
         Origin: tauri://localhost\r\n\
         Authorization: Bearer {token}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write WS upgrade");

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).await.expect("read WS response");
        assert!(n > 0, "EOF during WS upgrade handshake");
        head.push(byte[0]);
    }
    let head_str = String::from_utf8_lossy(&head);
    assert!(
        head_str.starts_with("HTTP/1.1 101"),
        "expected 101 Switching Protocols, got: {head_str}"
    );
    stream
}

async fn read_server_ws_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 2];
    stream
        .read_exact(&mut head)
        .await
        .expect("read WS frame header");
    let opcode = head[0] & 0x0f;
    let masked = (head[1] & 0x80) != 0;
    assert!(!masked, "server-to-client WS frames must not be masked");
    let len = match head[1] & 0x7f {
        126 => {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.expect("read 16-bit len");
            u16::from_be_bytes(ext) as usize
        }
        127 => {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.expect("read 64-bit len");
            u64::from_be_bytes(ext) as usize
        }
        n => n as usize,
    };
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .await
        .expect("read WS payload");
    (opcode, payload)
}

#[tokio::test]
async fn full_two_peer_real_stack_e2e_all_eight_stages() {
    let alice_dir = unique_temp_dir("alice");
    let bob_dir = unique_temp_dir("bob");
    let io_dir = unique_temp_dir("io");

    let alice_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let bob_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 1: Startup with transparent at-rest encryption, profile, group, #clips, invite
    // ═══════════════════════════════════════════════════════════════════════════
    let mut alice = PeerHarness::start(alice_dir.clone(), Arc::clone(&alice_store), "alice").await;
    let mut bob = PeerHarness::start(bob_dir.clone(), Arc::clone(&bob_store), "bob").await;

    for (name, peer) in [("alice", &alice), ("bob", &bob)] {
        let DaemonResponse::LockStatus(lock) = peer.req(DaemonRequest::GetLockStatus).await else {
            panic!("{name}: expected LockStatus");
        };
        assert!(
            lock.storage_encrypted_at_rest,
            "{name}: encryption must be enabled"
        );
        assert!(
            !lock.locked,
            "{name}: should start unlocked in transparent mode"
        );
        assert!(!lock.enabled, "{name}: passcode not configured initially");
    }

    let DaemonResponse::Identity(alice_id) = alice
        .req(DaemonRequest::UpdateProfile {
            profile: UserProfile {
                display_name: "Alice".into(),
                status: UserStatus::Online,
                ..Default::default()
            },
        })
        .await
    else {
        panic!("expected Alice Identity after UpdateProfile");
    };
    assert_eq!(alice_id.profile.display_name, "Alice");

    let DaemonResponse::GroupCreated(group) = alice
        .req(DaemonRequest::CreateGroup {
            name: "E2E Squad".into(),
            description: Some("Full 2-peer real-stack verification".into()),
        })
        .await
    else {
        panic!("expected GroupCreated");
    };
    assert_eq!(group.name, "E2E Squad");
    let group_id = group.id.clone();

    let DaemonResponse::Channels(initial_channels) = alice
        .req(DaemonRequest::ListChannels {
            group_id: group_id.clone(),
        })
        .await
    else {
        panic!("expected Channels");
    };
    let general_ch = initial_channels
        .iter()
        .find(|c| c.name == "general" && c.kind == ChannelKind::Text)
        .expect("default #general text channel")
        .clone();
    let lounge_ch = initial_channels
        .iter()
        .find(|c| c.name == "Lounge" && c.kind == ChannelKind::Voice)
        .expect("default Lounge voice channel")
        .clone();

    let DaemonResponse::ChannelCreated(clips_ch) = alice
        .req(DaemonRequest::CreateChannel {
            group_id: group_id.clone(),
            name: "clips".into(),
            kind: ChannelKind::Text,
            topic: Some("Encrypted media clips".into()),
        })
        .await
    else {
        panic!("expected ChannelCreated(#clips)");
    };
    assert_eq!(clips_ch.name, "clips");

    let DaemonResponse::InviteTicket { ticket, .. } = alice
        .req(DaemonRequest::CreateInviteTicket {
            group_id: group_id.clone(),
            ttl_secs: 600,
        })
        .await
    else {
        panic!("expected InviteTicket");
    };
    assert!(ticket.starts_with("truongchat://invite/"));

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 2: Bob sets profile & joins via Alice's InviteTicket over /truongchat/sync/1
    // ═══════════════════════════════════════════════════════════════════════════
    let DaemonResponse::Identity(bob_id) = bob
        .req(DaemonRequest::UpdateProfile {
            profile: UserProfile {
                display_name: "Bob".into(),
                status: UserStatus::Online,
                ..Default::default()
            },
        })
        .await
    else {
        panic!("expected Bob Identity after UpdateProfile");
    };
    assert_eq!(bob_id.profile.display_name, "Bob");

    let DaemonResponse::GroupCreated(bob_group) =
        bob.req(DaemonRequest::JoinGroupByTicket { ticket }).await
    else {
        panic!("expected Bob GroupCreated on JoinGroupByTicket");
    };
    assert_eq!(bob_group.id, group_id);
    assert_eq!(bob_group.name, "E2E Squad");

    // Verify Bob sees #general, #clips, Lounge, and both members (2/10).
    let DaemonResponse::Channels(bob_channels) = bob
        .req(DaemonRequest::ListChannels {
            group_id: group_id.clone(),
        })
        .await
    else {
        panic!("expected Bob Channels");
    };
    assert!(
        bob_channels
            .iter()
            .any(|c| c.id == general_ch.id && c.name == "general")
    );
    assert!(
        bob_channels
            .iter()
            .any(|c| c.id == clips_ch.id && c.name == "clips")
    );
    assert!(
        bob_channels
            .iter()
            .any(|c| c.id == lounge_ch.id && c.name == "Lounge")
    );

    wait_for(
        Duration::from_secs(10),
        "both peers see 2 members",
        || async {
            let alice_ok = matches!(
                alice.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(m) if m.len() == 2
            );
            let bob_ok = matches!(
                bob.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(m) if m.len() == 2
            );
            alice_ok && bob_ok
        },
    )
    .await;

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 3: Live message, edit, reaction, pin & FTS5 search on both peers
    // ═══════════════════════════════════════════════════════════════════════════
    let orig_text = "Hello encrypted P2P world!";
    let edited_text = "Hello encrypted P2P world — edited live with obsidiankey!";

    let DaemonResponse::MessageSent(sent_msg) = alice
        .req(DaemonRequest::SendMessage {
            group_id: group_id.clone(),
            channel_id: general_ch.id.clone(),
            content: orig_text.into(),
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
        })
        .await
    else {
        panic!("expected Alice MessageSent");
    };

    recv_matching_event(
        &mut bob.events,
        Duration::from_secs(10),
        "Bob live MessageReceived",
        |e| matches!(e, DaemonEvent::MessageReceived(m) if m.id == sent_msg.id && m.content == orig_text),
    )
    .await;

    let DaemonResponse::MessageSent(edited_msg) = alice
        .req(DaemonRequest::EditMessage {
            group_id: group_id.clone(),
            channel_id: general_ch.id.clone(),
            message_id: sent_msg.id.clone(),
            new_content: edited_text.into(),
        })
        .await
    else {
        panic!("expected MessageSent after EditMessage");
    };
    assert_eq!(edited_msg.content, edited_text);

    assert_eq!(
        bob.req(DaemonRequest::ToggleReaction {
            group_id: group_id.clone(),
            channel_id: general_ch.id.clone(),
            message_id: sent_msg.id.clone(),
            emoji: "🔥".into(),
            emote_id: None,
        })
        .await,
        DaemonResponse::Ack
    );

    assert_eq!(
        alice
            .req(DaemonRequest::SetPinnedMessage {
                group_id: group_id.clone(),
                channel_id: general_ch.id.clone(),
                message_id: sent_msg.id.clone(),
                pinned: true,
            })
            .await,
        DaemonResponse::Ack
    );

    // Wait for edit, reaction, and pin to converge on both peers.
    wait_for(
        Duration::from_secs(10),
        "message edit/reaction/pin converged",
        || async {
            let a_ok = match alice
                .req(DaemonRequest::GetMessages {
                    group_id: group_id.clone(),
                    channel_id: general_ch.id.clone(),
                    before_timestamp_ms: None,
                    limit: 10,
                })
                .await
            {
                DaemonResponse::Messages { messages, .. } => messages.iter().any(|m| {
                    m.id == sent_msg.id
                        && m.content == edited_text
                        && m.pinned
                        && m.reactions
                            .iter()
                            .any(|r| r.emoji == "🔥" && !r.reactors.is_empty())
                }),
                _ => false,
            };
            let b_ok = match bob
                .req(DaemonRequest::GetMessages {
                    group_id: group_id.clone(),
                    channel_id: general_ch.id.clone(),
                    before_timestamp_ms: None,
                    limit: 10,
                })
                .await
            {
                DaemonResponse::Messages { messages, .. } => messages.iter().any(|m| {
                    m.id == sent_msg.id
                        && m.content == edited_text
                        && m.pinned
                        && m.reactions
                            .iter()
                            .any(|r| r.emoji == "🔥" && !r.reactors.is_empty())
                }),
                _ => false,
            };
            a_ok && b_ok
        },
    )
    .await;

    // Both Alice and Bob find the edited message via :memory: FTS5 search!
    for (name, peer) in [("alice", &alice), ("bob", &bob)] {
        let DaemonResponse::SearchResults(hits) = peer
            .req(DaemonRequest::SearchMessages {
                group_id: group_id.clone(),
                channel_id: Some(general_ch.id.clone()),
                query: "obsidiankey".into(),
                limit: 10,
            })
            .await
        else {
            panic!("{name}: expected SearchResults");
        };
        assert!(
            hits.iter()
                .any(|h| h.message.id == sent_msg.id && h.message.content == edited_text),
            "{name}: FTS5 search must find edited message"
        );
    }

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 4: TCEB-encrypted blob upload (Alice) & download/decrypt (Bob) over iroh-blobs
    // ═══════════════════════════════════════════════════════════════════════════
    let secret_payload = b"E2E_TOP_SECRET_ATTACHMENT_5512";
    let upload_path = io_dir.join("secret_attachment_5512.txt");
    let download_path = io_dir.join("bob_downloaded_5512.txt");
    std::fs::write(&upload_path, secret_payload).expect("write secret attachment");

    let DaemonResponse::BlobUploaded(att_meta) = alice
        .req(DaemonRequest::UploadBlob {
            file_path: upload_path.to_string_lossy().into_owned(),
            mime_type: "text/plain".into(),
            group_id: Some(group_id.clone()),
        })
        .await
    else {
        panic!("expected BlobUploaded");
    };

    // Share the attachment in #clips so Bob registers its group_id/blob_cache entry via CRDT sync.
    let DaemonResponse::MessageSent(att_msg) = alice
        .req(DaemonRequest::SendMessage {
            group_id: group_id.clone(),
            channel_id: clips_ch.id.clone(),
            content: "Sharing encrypted attachment".into(),
            reply_to: None,
            attachments: vec![att_meta.clone()],
            link_preview: None,
        })
        .await
    else {
        panic!("expected attachment MessageSent");
    };
    recv_matching_event(
        &mut bob.events,
        Duration::from_secs(10),
        "Bob receives attachment message",
        |e| matches!(e, DaemonEvent::MessageReceived(m) if m.id == att_msg.id),
    )
    .await;

    let DaemonResponse::BlobDownloadStarted { blob_hash } = bob
        .req(DaemonRequest::DownloadBlob {
            blob_hash: att_meta.blob_hash.clone(),
            destination_path: download_path.to_string_lossy().into_owned(),
        })
        .await
    else {
        panic!("expected BlobDownloadStarted");
    };
    assert_eq!(blob_hash, att_meta.blob_hash);
    let downloaded_bytes = std::fs::read(&download_path).expect("read Bob downloaded attachment");
    assert_eq!(
        downloaded_bytes.as_slice(),
        secret_payload.as_slice(),
        "Bob must decrypt exact TCEB attachment bytes over real iroh-blobs"
    );

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 5: Safety Numbers mutual match & persistent verification + event
    // ═══════════════════════════════════════════════════════════════════════════
    let DaemonResponse::PeerSafetyNumber(alice_sn) = alice
        .req(DaemonRequest::GetPeerSafetyNumber {
            peer_id: bob_id.peer_id.clone(),
        })
        .await
    else {
        panic!("expected Alice PeerSafetyNumber");
    };
    let DaemonResponse::PeerSafetyNumber(bob_sn) = bob
        .req(DaemonRequest::GetPeerSafetyNumber {
            peer_id: alice_id.peer_id.clone(),
        })
        .await
    else {
        panic!("expected Bob PeerSafetyNumber");
    };
    assert_eq!(
        alice_sn.fingerprint, bob_sn.fingerprint,
        "mutual safety number fingerprints must match"
    );
    assert!(!alice_sn.verified);

    let DaemonResponse::PeerSafetyNumber(alice_verified_sn) = alice
        .req(DaemonRequest::SetPeerVerified {
            peer_id: bob_id.peer_id.clone(),
            verified: true,
        })
        .await
    else {
        panic!("expected PeerSafetyNumber after SetPeerVerified");
    };
    assert!(alice_verified_sn.verified);
    recv_matching_event(
        &mut alice.events,
        Duration::from_secs(5),
        "Alice PeerVerificationChanged",
        |e| {
            matches!(
                e,
                DaemonEvent::PeerVerificationChanged { peer_id, verified: true, .. }
                    if *peer_id == bob_id.peer_id
            )
        },
    )
    .await;
    let DaemonResponse::PeerSafetyNumber(alice_sn_after) = alice
        .req(DaemonRequest::GetPeerSafetyNumber {
            peer_id: bob_id.peer_id.clone(),
        })
        .await
    else {
        panic!("expected verified PeerSafetyNumber");
    };
    assert!(alice_sn_after.verified);

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 6: Voice Lounge, Volume/Mute/Deafen/PTT, Soundboard, 4K60 Screen Share + TCV1 WS
    // ═══════════════════════════════════════════════════════════════════════════
    let DaemonResponse::VoiceJoined(_) = alice
        .req(DaemonRequest::JoinVoiceChannel {
            group_id: group_id.clone(),
            channel_id: lounge_ch.id.clone(),
        })
        .await
    else {
        panic!("Alice failed to join Lounge");
    };
    let DaemonResponse::VoiceJoined(_) = bob
        .req(DaemonRequest::JoinVoiceChannel {
            group_id: group_id.clone(),
            channel_id: lounge_ch.id.clone(),
        })
        .await
    else {
        panic!("Bob failed to join Lounge");
    };

    assert_eq!(
        bob.req(DaemonRequest::SetPeerVolume {
            peer_id: alice_id.peer_id.clone(),
            volume: 1.5,
        })
        .await,
        DaemonResponse::Ack
    );
    assert_eq!(
        bob.req(DaemonRequest::SetVoiceState {
            muted: true,
            deafened: true,
        })
        .await,
        DaemonResponse::Ack
    );
    assert_eq!(
        bob.req(DaemonRequest::SetPttActive(true)).await,
        DaemonResponse::Ack
    );
    assert_eq!(
        bob.req(DaemonRequest::SetPttActive(false)).await,
        DaemonResponse::Ack
    );

    let sound_path = io_dir.join("horn.wav");
    std::fs::write(&sound_path, b"RIFFfakewavdata0000").expect("write sound clip");
    let DaemonResponse::SoundboardClips(clips) = alice
        .req(DaemonRequest::AddSoundboardClip {
            group_id: group_id.clone(),
            name: "E2E Horn".into(),
            file_path: sound_path.to_string_lossy().into_owned(),
            is_join_sound: false,
        })
        .await
    else {
        panic!("expected SoundboardClips");
    };
    let clip_id = clips[0].id.clone();
    assert_eq!(
        alice
            .req(DaemonRequest::PlaySoundboardClip {
                group_id: group_id.clone(),
                clip_id: clip_id.clone(),
            })
            .await,
        DaemonResponse::Ack
    );
    recv_matching_event(
        &mut alice.events,
        Duration::from_secs(5),
        "Alice SoundboardPlayed",
        |e| {
            matches!(
                e,
                DaemonEvent::SoundboardPlayed { group_id: gid, clip_id: cid, .. }
                    if *gid == group_id && *cid == clip_id
            )
        },
    )
    .await;

    let mut ws =
        connect_loopback_ws(&alice.ready.loopback_ws_url, &alice.ready.loopback_ws_token).await;
    assert_eq!(
        alice
            .req(DaemonRequest::StartScreenShareWithConfig {
                group_id: group_id.clone(),
                channel_id: lounge_ch.id.clone(),
                config: ScreenShareConfig {
                    source_id: "display:0".into(),
                    include_app_audio: true,
                    target_fps: 60,
                    max_bitrate_kbps: 20_000,
                    preferred_codec: VideoCodec::Av1,
                    hdr_to_sdr: true,
                },
            })
            .await,
        DaemonResponse::Ack
    );
    assert_eq!(
        alice
            .req(DaemonRequest::WatchStream {
                group_id: group_id.clone(),
                channel_id: lounge_ch.id.clone(),
                streamer_peer_id: alice_id.peer_id.clone(),
                capabilities: ViewerCodecCapabilities {
                    supports_av1_hw: true,
                    supports_hevc_hw: true,
                    supports_h264_hw: true,
                    max_width: 3840,
                    max_height: 2160,
                },
            })
            .await,
        DaemonResponse::Ack
    );

    let (opcode, payload) =
        tokio::time::timeout(Duration::from_secs(5), read_server_ws_frame(&mut ws))
            .await
            .expect("timed out waiting for TCV1 loopback WS frame");
    assert_eq!(opcode, 0x02, "expected binary WebSocket frame");
    let pkt =
        LoopbackVideoPacket::decode_ws_binary(&payload).expect("decode TCV1 loopback video packet");
    assert!(
        pkt.is_keyframe,
        "first streamed TCV1 frame must be a keyframe"
    );

    assert_eq!(
        alice.req(DaemonRequest::StopScreenShare).await,
        DaemonResponse::Ack
    );
    assert_eq!(
        bob.req(DaemonRequest::LeaveVoiceChannel).await,
        DaemonResponse::Ack
    );
    assert_eq!(
        alice.req(DaemonRequest::LeaveVoiceChannel).await,
        DaemonResponse::Ack
    );
    drop(ws);

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 7: KickMember rotates epoch & blocks Bob from post-kick secret
    // ═══════════════════════════════════════════════════════════════════════════
    let pre_kick_epoch = group.current_epoch.0;
    assert_eq!(
        alice
            .req(DaemonRequest::KickMember {
                group_id: group_id.clone(),
                target_peer: bob_id.peer_id.clone(),
                reason: Some("E2E revocation test".into()),
            })
            .await,
        DaemonResponse::Ack
    );

    let DaemonResponse::Groups(alice_groups_after_kick) =
        alice.req(DaemonRequest::ListGroups).await
    else {
        panic!("expected Alice ListGroups");
    };
    let kicked_group = alice_groups_after_kick
        .iter()
        .find(|g| g.id == group_id)
        .expect("Alice still in group");
    assert!(
        kicked_group.current_epoch.0 > pre_kick_epoch,
        "KickMember must rotate group epoch"
    );

    let post_kick_secret = "POST_KICK_SECRET_9911";
    let DaemonResponse::MessageSent(_) = alice
        .req(DaemonRequest::SendMessage {
            group_id: group_id.clone(),
            channel_id: general_ch.id.clone(),
            content: post_kick_secret.into(),
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
        })
        .await
    else {
        panic!("expected post-kick MessageSent");
    };

    // Give gossip/sync time to propagate any attempted traffic, then prove Bob never sees the secret.
    tokio::time::sleep(Duration::from_millis(800)).await;
    let bob_has_secret = match bob
        .req(DaemonRequest::SearchMessages {
            group_id: group_id.clone(),
            channel_id: None,
            query: post_kick_secret.into(),
            limit: 10,
        })
        .await
    {
        DaemonResponse::SearchResults(hits) => !hits.is_empty(),
        _ => false,
    };
    assert!(
        !bob_has_secret,
        "kicked peer Bob must NEVER receive or decrypt post-kick secret"
    );
    if let DaemonResponse::Messages { messages, .. } = bob
        .req(DaemonRequest::GetMessages {
            group_id: group_id.clone(),
            channel_id: general_ch.id.clone(),
            before_timestamp_ms: None,
            limit: 50,
        })
        .await
    {
        assert!(
            messages
                .iter()
                .all(|m| !m.content.contains(post_kick_secret)),
            "kicked peer Bob message list must not contain post-kick secret"
        );
    }

    // ═══════════════════════════════════════════════════════════════════════════
    // STAGE 8: Passcode Lock, 0 plaintext hits on disk, restart locked, unlock, LeaveGroup cleanup
    // ═══════════════════════════════════════════════════════════════════════════
    let passcode = "vault-pass-99";
    let DaemonResponse::LockStatus(lock_enabled) = alice
        .req(DaemonRequest::EnablePasscode {
            passcode: passcode.into(),
            auto_lock_minutes: 15,
        })
        .await
    else {
        panic!("expected LockStatus after EnablePasscode");
    };
    assert!(lock_enabled.enabled);

    let DaemonResponse::LockStatus(locked_status) = alice.req(DaemonRequest::LockApp).await else {
        panic!("expected LockStatus after LockApp");
    };
    assert!(locked_status.locked);
    recv_matching_event(
        &mut alice.events,
        Duration::from_secs(5),
        "Alice AppLocked",
        |e| matches!(e, DaemonEvent::AppLocked),
    )
    .await;

    // Shut down Alice cleanly so Windows releases byte-range locks on SQLite/redb files and
    // every buffer is flushed before we scan the ENTIRE data_dir on disk for plaintext leaks.
    alice.shutdown().await;

    // Scan EVERY file in Alice's data_dir asserting 0 plaintext hits!
    let mut files = Vec::new();
    collect_files_recursive(&alice_dir, &mut files);
    assert!(
        !files.is_empty(),
        "Alice data_dir must contain vault/state files"
    );
    let needles = [
        orig_text,
        edited_text,
        post_kick_secret,
        "E2E_TOP_SECRET_ATTACHMENT_5512",
        "secret_attachment_5512.txt",
        "E2E Squad",
        "Alice",
        "Bob",
        passcode,
    ];
    let mut leaks = Vec::new();
    for path in &files {
        let bytes = read_file_waiting_for_unlock(path);
        for needle in needles {
            if bytes.windows(needle.len()).any(|w| w == needle.as_bytes()) {
                leaks.push(format!("{} leaked `{needle}`", path.display()));
            }
        }
    }
    assert!(
        leaks.is_empty(),
        "plaintext leak(s) found in locked data_dir:\n{}",
        leaks.join("\n")
    );

    // Restart Alice's daemon on the SAME data_dir -> starts locked & rejects protected RPCs!
    let alice = PeerHarness::start(alice_dir.clone(), Arc::clone(&alice_store), "alice-2").await;

    let DaemonResponse::LockStatus(restarted_lock) = alice.req(DaemonRequest::GetLockStatus).await
    else {
        panic!("expected LockStatus on restart");
    };
    assert!(restarted_lock.locked, "restarted daemon must start locked");

    match alice.req(DaemonRequest::ListGroups).await {
        DaemonResponse::Error { code, .. } => assert_eq!(code, "app_locked"),
        other => panic!("expected app_locked for ListGroups, got {other:?}"),
    }
    match alice
        .req(DaemonRequest::SearchMessages {
            group_id: group_id.clone(),
            channel_id: None,
            query: "obsidiankey".into(),
            limit: 10,
        })
        .await
    {
        DaemonResponse::Error { code, .. } => assert_eq!(code, "app_locked"),
        other => panic!("expected app_locked for SearchMessages, got {other:?}"),
    }

    // Unlock -> verify history, search, and safety-number verification persisted!
    let DaemonResponse::LockStatus(unlocked) = alice
        .req(DaemonRequest::UnlockApp {
            passcode: passcode.into(),
        })
        .await
    else {
        panic!("expected LockStatus after UnlockApp");
    };
    assert!(!unlocked.locked);

    let DaemonResponse::SearchResults(restored_hits) = alice
        .req(DaemonRequest::SearchMessages {
            group_id: group_id.clone(),
            channel_id: Some(general_ch.id.clone()),
            query: "obsidiankey".into(),
            limit: 10,
        })
        .await
    else {
        panic!("expected restored SearchResults");
    };
    assert!(
        restored_hits.iter().any(|h| h.message.id == sent_msg.id),
        "FTS5 search must be restored after unlock"
    );
    let DaemonResponse::PeerSafetyNumber(restored_sn) = alice
        .req(DaemonRequest::GetPeerSafetyNumber {
            peer_id: bob_id.peer_id.clone(),
        })
        .await
    else {
        panic!("expected restored PeerSafetyNumber");
    };
    assert!(
        restored_sn.verified,
        "peer verification must persist across passcode lock restart"
    );

    // LeaveGroup -> zero orphaned group shard files on disk!
    assert_eq!(
        alice
            .req(DaemonRequest::LeaveGroup {
                group_id: group_id.clone(),
            })
            .await,
        DaemonResponse::Ack
    );
    let mut after_leave_files = Vec::new();
    collect_files_recursive(&alice_dir, &mut after_leave_files);
    let prefix = format!("{group_id}_");
    let orphaned: Vec<_> = after_leave_files
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix) || n.contains(group_id.as_str()))
        })
        .collect();
    assert!(
        orphaned.is_empty(),
        "found orphaned group files after LeaveGroup: {orphaned:?}"
    );

    alice.shutdown().await;
    bob.shutdown().await;
    let _ = std::fs::remove_dir_all(&alice_dir);
    let _ = std::fs::remove_dir_all(&bob_dir);
    let _ = std::fs::remove_dir_all(&io_dir);
}

#[tokio::test]
async fn live_two_peer_voice_and_remote_video_e2e() {
    let alice_dir = unique_temp_dir("live-media-alice");
    let bob_dir = unique_temp_dir("live-media-bob");
    let alice_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let bob_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    let mut alice = PeerHarness::start(alice_dir.clone(), Arc::clone(&alice_store), "alice").await;
    let mut bob = PeerHarness::start(bob_dir.clone(), Arc::clone(&bob_store), "bob").await;

    let DaemonResponse::Identity(alice_id) = alice.req(DaemonRequest::GetIdentity).await else {
        panic!("expected alice identity");
    };
    let DaemonResponse::Identity(bob_id) = bob.req(DaemonRequest::GetIdentity).await else {
        panic!("expected bob identity");
    };

    // 1. Alice creates a group and Bob joins via signed invite ticket over real loopback QUIC.
    let DaemonResponse::GroupCreated(group) = alice
        .req(DaemonRequest::CreateGroup {
            name: "Live Media Squad".into(),
            description: Some("2-peer encrypted voice & 4K60 screen-share test".into()),
        })
        .await
    else {
        panic!("expected GroupCreated");
    };
    let group_id = group.id.clone();

    let DaemonResponse::Channels(alice_channels) = alice
        .req(DaemonRequest::ListChannels {
            group_id: group_id.clone(),
        })
        .await
    else {
        panic!("expected alice channels");
    };
    let voice_ch = alice_channels
        .iter()
        .find(|c| c.kind == ChannelKind::Voice)
        .expect("default voice channel")
        .clone();

    let DaemonResponse::InviteTicket { ticket, .. } = alice
        .req(DaemonRequest::CreateInviteTicket {
            group_id: group_id.clone(),
            ttl_secs: 300,
        })
        .await
    else {
        panic!("expected InviteTicket");
    };
    let DaemonResponse::GroupCreated(_) =
        bob.req(DaemonRequest::JoinGroupByTicket { ticket }).await
    else {
        panic!("expected bob GroupCreated");
    };

    // Ensure both peers see each other as members & gossip neighbors are connected.
    wait_for(
        Duration::from_secs(15),
        "both peers see 2 members",
        || async {
            let alice_ok = matches!(
                alice.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m) if m.len() == 2
            );
            let bob_ok = matches!(
                bob.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m) if m.len() == 2
            );
            alice_ok && bob_ok
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 2. Security check: DownloadBlob must reject path traversal (`..`).
    let traversal = bob
        .req(DaemonRequest::DownloadBlob {
            blob_hash: truongchat_protocol::BlobHash::from_bytes([0u8; 32]),
            destination_path: "../escaped.bin".into(),
        })
        .await;
    assert!(
        matches!(traversal, DaemonResponse::Error { ref code, .. } if code == "invalid_destination"),
        "expected invalid_destination for '..' traversal, got {traversal:?}"
    );

    // 3. Alice joins Lounge -> Bob receives Alice via encrypted VoiceRosterUpdate gossip!
    let DaemonResponse::VoiceJoined(_) = alice
        .req(DaemonRequest::JoinVoiceChannel {
            group_id: group_id.clone(),
            channel_id: voice_ch.id.clone(),
        })
        .await
    else {
        panic!("expected alice VoiceJoined");
    };

    let _bob_saw_alice = recv_matching_event(
        &mut bob.events,
        Duration::from_secs(15),
        "bob sees alice in Lounge",
        |evt| {
            matches!(
                evt,
                DaemonEvent::VoicePresenceChanged(snap)
                    if snap.group_id == group_id
                        && snap.channel_id == voice_ch.id
                        && snap.participants.iter().any(|p| p.peer_id == alice_id.peer_id)
            )
        },
    )
    .await;

    // 4. Bob joins Lounge -> Alice sees BOTH Alice and Bob (no roster clobbering!).
    let DaemonResponse::VoiceJoined(bob_view) = bob
        .req(DaemonRequest::JoinVoiceChannel {
            group_id: group_id.clone(),
            channel_id: voice_ch.id.clone(),
        })
        .await
    else {
        panic!("expected bob VoiceJoined");
    };
    assert_eq!(bob_view.participants.len(), 2);
    let _alice_saw_bob = recv_matching_event(
        &mut alice.events,
        Duration::from_secs(15),
        "alice sees bob in Lounge",
        |evt| {
            matches!(
                evt,
                DaemonEvent::VoicePresenceChanged(snap)
                    if snap.group_id == group_id
                        && snap.channel_id == voice_ch.id
                        && snap.participants.iter().any(|p| p.peer_id == bob_id.peer_id)
                        && snap.participants.iter().any(|p| p.peer_id == alice_id.peer_id)
            )
        },
    )
    .await;

    // Both stay in the call, and audible to each other, past the voice roster's expiry.
    tokio::time::sleep(truongchat_net_p2p::gossip::VOICE_ROSTER_TTL + Duration::from_secs(2)).await;
    for node in [&mut alice, &mut bob] {
        let DaemonResponse::VoicePresence(snaps) = node
            .req(DaemonRequest::GetVoicePresence {
                group_id: group_id.clone(),
            })
            .await
        else {
            panic!("expected VoicePresence");
        };
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].participants.len(), 2, "{snaps:?}");
    }

    // 5. Alice mutes -> Bob sees Alice muted: true in real time!
    assert_eq!(
        alice
            .req(DaemonRequest::SetVoiceState {
                muted: true,
                deafened: false,
            })
            .await,
        DaemonResponse::Ack
    );
    let _bob_saw_mute = recv_matching_event(
        &mut bob.events,
        Duration::from_secs(15),
        "bob sees alice muted",
        |evt| {
            matches!(
                evt,
                DaemonEvent::VoicePresenceChanged(snap)
                    if snap.group_id == group_id
                        && snap
                            .participants
                            .iter()
                            .any(|p| p.peer_id == alice_id.peer_id && p.muted)
                        && snap.participants.iter().any(|p| p.peer_id == bob_id.peer_id)
                        && snap.loopback_ws_url.is_some()
            )
        },
    )
    .await;

    // 6. Alice triggers a soundboard clip -> real Opus VoiceDatagramPacket encrypted under TCVM
    //    travels over `/truongchat/media/1` QUIC datagrams to Bob -> Bob decodes & emits AudioLevels!
    assert_eq!(
        alice
            .req(DaemonRequest::SetVoiceState {
                muted: false,
                deafened: false,
            })
            .await,
        DaemonResponse::Ack
    );
    assert_eq!(
        alice
            .req(DaemonRequest::PlaySoundboardClip {
                group_id: group_id.clone(),
                clip_id: "live-e2e-chime".into(),
            })
            .await,
        DaemonResponse::Ack
    );
    let _bob_levels = recv_matching_event(
        &mut bob.events,
        Duration::from_secs(15),
        "bob receives audible Alice AudioLevels from decoded TCVM Opus datagram",
        |evt| {
            matches!(
                evt,
                DaemonEvent::AudioLevels(levels)
                    if levels.iter().any(|l| l.peer_id == alice_id.peer_id && l.is_speaking && l.rms_db > -60.0)
            )
        },
    )
    .await;

    // 7. Alice starts screen share -> Bob sees LIVE via VoiceRosterUpdate -> Bob calls WatchStream
    //    -> Bob receives Alice's remote TCMV-encrypted GoP frames over `/truongchat/media/1` and
    //    sees a real `TCV1` keyframe arrive on BOB's own authenticated loopback WS!
    let mut bob_ws =
        connect_loopback_ws(&bob.ready.loopback_ws_url, &bob.ready.loopback_ws_token).await;

    assert_eq!(
        alice
            .req(DaemonRequest::StartScreenShareWithConfig {
                group_id: group_id.clone(),
                channel_id: voice_ch.id.clone(),
                config: ScreenShareConfig {
                    source_id: "display-1".into(),
                    include_app_audio: false,
                    target_fps: 60,
                    max_bitrate_kbps: 20_000,
                    preferred_codec: VideoCodec::Hevc,
                    hdr_to_sdr: false,
                },
            })
            .await,
        DaemonResponse::Ack
    );
    let _bob_saw_live = recv_matching_event(
        &mut bob.events,
        Duration::from_secs(15),
        "bob sees alice LIVE",
        |evt| {
            matches!(
                evt,
                DaemonEvent::VoicePresenceChanged(snap)
                    if snap.group_id == group_id
                        && snap.active_screen_sharer.as_ref() == Some(&alice_id.peer_id)
            )
        },
    )
    .await;

    assert_eq!(
        bob.req(DaemonRequest::WatchStream {
            group_id: group_id.clone(),
            channel_id: voice_ch.id.clone(),
            streamer_peer_id: alice_id.peer_id.clone(),
            capabilities: ViewerCodecCapabilities {
                supports_av1_hw: true,
                supports_hevc_hw: true,
                supports_h264_hw: true,
                max_width: 3840,
                max_height: 2160,
            },
        })
        .await,
        DaemonResponse::Ack
    );

    let remote_packet = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (opcode, payload) = read_server_ws_frame(&mut bob_ws).await;
            if opcode == 0x2
                && let Ok(pkt) = LoopbackVideoPacket::decode_ws_binary(&payload)
                && pkt.is_keyframe
            {
                return pkt;
            }
        }
    })
    .await
    .expect("Bob must receive remote TCV1 keyframe from Alice over /truongchat/media/1");
    assert!(remote_packet.is_keyframe);
    assert!(!remote_packet.payload.is_empty());

    // Verify StopWatchingStream cleanly unsubscribes Bob from Alice's relay tree.
    assert_eq!(
        bob.req(DaemonRequest::StopWatchingStream).await,
        DaemonResponse::Ack
    );
    let _alice_saw_unsub = recv_matching_event(
        &mut alice.events,
        Duration::from_secs(15),
        "alice removes bob from relay tree after StopWatchingStream",
        |evt| {
            matches!(
                evt,
                DaemonEvent::RelayTreeUpdated(tree)
                    if !tree.nodes.iter().any(|n| n.peer_id == bob_id.peer_id)
            )
        },
    )
    .await;

    // 8. Alice leaves voice -> Bob sees Alice removed from VoicePresenceChanged!
    assert_eq!(
        alice.req(DaemonRequest::LeaveVoiceChannel).await,
        DaemonResponse::Ack
    );
    let _bob_saw_leave = recv_matching_event(
        &mut bob.events,
        Duration::from_secs(15),
        "bob sees alice leave Lounge",
        |evt| {
            matches!(
                evt,
                DaemonEvent::VoicePresenceChanged(snap)
                    if snap.group_id == group_id
                        && snap.channel_id == voice_ch.id
                        && !snap.participants.iter().any(|p| p.peer_id == alice_id.peer_id)
                        && snap.participants.iter().any(|p| p.peer_id == bob_id.peer_id)
            )
        },
    )
    .await;

    alice.shutdown().await;
    bob.shutdown().await;
    let _ = std::fs::remove_dir_all(&alice_dir);
    let _ = std::fs::remove_dir_all(&bob_dir);
}

#[tokio::test]
async fn three_peer_multihop_video_relay_e2e() {
    let alice_dir = unique_temp_dir("relay-alice");
    let bob_dir = unique_temp_dir("relay-bob");
    let charlie_dir = unique_temp_dir("relay-charlie");

    let alice_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let bob_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let charlie_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());

    let mut alice = PeerHarness::start(alice_dir.clone(), Arc::clone(&alice_store), "alice").await;
    let mut bob = PeerHarness::start(bob_dir.clone(), Arc::clone(&bob_store), "bob").await;
    let charlie =
        PeerHarness::start(charlie_dir.clone(), Arc::clone(&charlie_store), "charlie").await;

    let DaemonResponse::Identity(alice_id) = alice.req(DaemonRequest::GetIdentity).await else {
        panic!("expected alice identity");
    };
    let DaemonResponse::Identity(bob_id) = bob.req(DaemonRequest::GetIdentity).await else {
        panic!("expected bob identity");
    };
    let DaemonResponse::Identity(charlie_id) = charlie.req(DaemonRequest::GetIdentity).await else {
        panic!("expected charlie identity");
    };

    // 1. Alice creates group; Bob joins via Alice's invite; Charlie joins via Bob's invite
    //    so Bob explicitly knows Alice AND Charlie explicitly knows Bob.
    let DaemonResponse::GroupCreated(group) = alice
        .req(DaemonRequest::CreateGroup {
            name: "MultiHop Relay Squad".into(),
            description: Some("3-peer k=2 relay E2E".into()),
        })
        .await
    else {
        panic!("expected GroupCreated");
    };
    let group_id = group.id.clone();
    let DaemonResponse::Channels(channels) = alice
        .req(DaemonRequest::ListChannels {
            group_id: group_id.clone(),
        })
        .await
    else {
        panic!("expected channels");
    };
    let voice_ch = channels
        .iter()
        .find(|c| c.kind == ChannelKind::Voice)
        .expect("default voice channel")
        .clone();

    let DaemonResponse::InviteTicket {
        ticket: alice_ticket,
        ..
    } = alice
        .req(DaemonRequest::CreateInviteTicket {
            group_id: group_id.clone(),
            ttl_secs: 300,
        })
        .await
    else {
        panic!("expected alice invite");
    };
    assert!(matches!(
        bob.req(DaemonRequest::JoinGroupByTicket {
            ticket: alice_ticket
        })
        .await,
        DaemonResponse::GroupCreated(_)
    ));

    // Wait for Bob to be promoted as active member before issuing Charlie's invite.
    wait_for(
        Duration::from_secs(15),
        "alice and bob see 2 members",
        || async {
            let a_ok = matches!(
                alice.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m) if m.len() == 2
            );
            let b_ok = matches!(
                bob.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m) if m.len() == 2
            );
            a_ok && b_ok
        },
    )
    .await;

    // Promote Bob to Admin so Bob can admit Charlie directly as Charlie's Level-1 bootstrap peer.
    assert_eq!(
        alice
            .req(DaemonRequest::SetMemberRole {
                group_id: group_id.clone(),
                target_peer: bob_id.peer_id.clone(),
                role: truongchat_protocol::MemberRole::Admin,
            })
            .await,
        DaemonResponse::Ack
    );
    wait_for(
        Duration::from_secs(15),
        "bob sees Admin role",
        || async {
            matches!(
                bob.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m)
                    if m.iter().any(|r| r.peer_id == bob_id.peer_id && r.role == truongchat_protocol::MemberRole::Admin)
            )
        },
    )
    .await;

    let DaemonResponse::InviteTicket {
        ticket: bob_ticket, ..
    } = bob
        .req(DaemonRequest::CreateInviteTicket {
            group_id: group_id.clone(),
            ttl_secs: 300,
        })
        .await
    else {
        panic!("expected bob invite");
    };
    assert!(matches!(
        charlie
            .req(DaemonRequest::JoinGroupByTicket { ticket: bob_ticket })
            .await,
        DaemonResponse::GroupCreated(_)
    ));

    wait_for(
        Duration::from_secs(15),
        "all 3 peers see 3 members",
        || async {
            let a_ok = matches!(
                alice.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m) if m.len() == 3
            );
            let b_ok = matches!(
                bob.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m) if m.len() == 3
            );
            let c_ok = matches!(
                charlie.req(DaemonRequest::ListMembers { group_id: group_id.clone() }).await,
                DaemonResponse::Members(ref m) if m.len() == 3
            );
            a_ok && b_ok && c_ok
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;

    // 2. All 3 join Lounge voice channel.
    for (name, p) in [("alice", &alice), ("bob", &bob), ("charlie", &charlie)] {
        assert!(
            matches!(
                p.req(DaemonRequest::JoinVoiceChannel {
                    group_id: group_id.clone(),
                    channel_id: voice_ch.id.clone(),
                })
                .await,
                DaemonResponse::VoiceJoined(_)
            ),
            "{name} failed to join Lounge"
        );
    }

    let caps = ViewerCodecCapabilities {
        supports_av1_hw: true,
        supports_hevc_hw: true,
        supports_h264_hw: true,
        max_width: 3840,
        max_height: 2160,
    };

    // 3. Alice starts streaming; Bob watches Alice directly and verifies Bob receives TCV1 keyframe.
    let mut bob_ws =
        connect_loopback_ws(&bob.ready.loopback_ws_url, &bob.ready.loopback_ws_token).await;
    let mut charlie_ws = connect_loopback_ws(
        &charlie.ready.loopback_ws_url,
        &charlie.ready.loopback_ws_token,
    )
    .await;

    assert_eq!(
        alice
            .req(DaemonRequest::StartScreenShareWithConfig {
                group_id: group_id.clone(),
                channel_id: voice_ch.id.clone(),
                config: ScreenShareConfig {
                    source_id: "display:0".into(),
                    include_app_audio: false,
                    target_fps: 30,
                    max_bitrate_kbps: 12_000,
                    preferred_codec: VideoCodec::Hevc,
                    hdr_to_sdr: false,
                },
            })
            .await,
        DaemonResponse::Ack
    );

    assert_eq!(
        bob.req(DaemonRequest::WatchStream {
            group_id: group_id.clone(),
            channel_id: voice_ch.id.clone(),
            streamer_peer_id: alice_id.peer_id.clone(),
            capabilities: caps.clone(),
        })
        .await,
        DaemonResponse::Ack
    );

    let bob_kf = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (opcode, payload) = read_server_ws_frame(&mut bob_ws).await;
            if opcode == 0x02
                && let Ok(pkt) = LoopbackVideoPacket::decode_ws_binary(&payload)
                && pkt.is_keyframe
            {
                return pkt;
            }
        }
    })
    .await
    .expect("Bob must receive Alice's TCV1 keyframe");
    assert!(bob_kf.is_keyframe);

    // 4. Charlie subscribes to Bob (Level-1 relay, NOT Alice!).
    //    Bob must accept Charlie as a Level-2 child, forward PliKeyframeRequest upstream to Alice,
    //    and relay Alice's TCMV GoP frames downstream to Charlie!
    assert_eq!(
        charlie
            .req(DaemonRequest::WatchStream {
                group_id: group_id.clone(),
                channel_id: voice_ch.id.clone(),
                streamer_peer_id: bob_id.peer_id.clone(),
                capabilities: caps,
            })
            .await,
        DaemonResponse::Ack
    );

    let _bob_added_charlie = recv_matching_event(
        &mut bob.events,
        Duration::from_secs(15),
        "bob registers charlie in relay tree",
        |evt| {
            matches!(
                evt,
                DaemonEvent::RelayTreeUpdated(tree)
                    if tree.nodes.iter().any(|n| n.peer_id == charlie_id.peer_id)
            )
        },
    )
    .await;

    let charlie_kf = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let (opcode, payload) = read_server_ws_frame(&mut charlie_ws).await;
            if opcode == 0x02
                && let Ok(pkt) = LoopbackVideoPacket::decode_ws_binary(&payload)
                && pkt.is_keyframe
            {
                return pkt;
            }
        }
    })
    .await
    .expect("Charlie must receive Alice's live TCV1 keyframe relayed via Bob");
    assert!(charlie_kf.is_keyframe);
    assert!(!charlie_kf.payload.is_empty());

    // 5. Charlie stops watching -> Bob cleanly unsubscribes Charlie from Bob's relay tree.
    assert_eq!(
        charlie.req(DaemonRequest::StopWatchingStream).await,
        DaemonResponse::Ack
    );
    let _bob_removed_charlie = recv_matching_event(
        &mut bob.events,
        Duration::from_secs(15),
        "bob removes charlie after StopWatchingStream",
        |evt| {
            matches!(
                evt,
                DaemonEvent::RelayTreeUpdated(tree)
                    if !tree.nodes.iter().any(|n| n.peer_id == charlie_id.peer_id)
            )
        },
    )
    .await;

    // 6. Bob stops watching -> Alice cleanly removes Bob from Alice's relay tree.
    assert_eq!(
        bob.req(DaemonRequest::StopWatchingStream).await,
        DaemonResponse::Ack
    );
    let _alice_removed_bob = recv_matching_event(
        &mut alice.events,
        Duration::from_secs(15),
        "alice removes bob after StopWatchingStream",
        |evt| {
            matches!(
                evt,
                DaemonEvent::RelayTreeUpdated(tree)
                    if !tree.nodes.iter().any(|n| n.peer_id == bob_id.peer_id)
            )
        },
    )
    .await;

    drop(charlie_ws);
    drop(bob_ws);
    charlie.shutdown().await;
    bob.shutdown().await;
    alice.shutdown().await;
    let _ = std::fs::remove_dir_all(&charlie_dir);
    let _ = std::fs::remove_dir_all(&bob_dir);
    let _ = std::fs::remove_dir_all(&alice_dir);
}

#[tokio::test]
async fn dos_bounds_reject_oversized_messages_names_and_excess_channels() {
    let dir = unique_temp_dir("dos-bounds");
    let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let peer = PeerHarness::start(dir.clone(), store, "dos-peer").await;

    // 1. Oversized group name (>64 chars) rejected cleanly.
    let bad_group = peer
        .req(DaemonRequest::CreateGroup {
            name: "g".repeat(truongchat_protocol::MAX_GROUP_NAME_LEN + 1),
            description: None,
        })
        .await;
    assert!(
        matches!(bad_group, DaemonResponse::Error { .. }),
        "oversized group name must be rejected, got {bad_group:?}"
    );

    let DaemonResponse::GroupCreated(group) = peer
        .req(DaemonRequest::CreateGroup {
            name: "Bounded Squad".into(),
            description: None,
        })
        .await
    else {
        panic!("expected GroupCreated");
    };
    let group_id = group.id.clone();

    let DaemonResponse::Channels(init_channels) = peer
        .req(DaemonRequest::ListChannels {
            group_id: group_id.clone(),
        })
        .await
    else {
        panic!("expected ListChannels");
    };
    let general_id = init_channels[0].id.clone();

    // 2. Oversized message body (> MAX_MESSAGE_BYTES) rejected cleanly.
    let big_msg = peer
        .req(DaemonRequest::SendMessage {
            group_id: group_id.clone(),
            channel_id: general_id.clone(),
            content: "x".repeat(truongchat_protocol::MAX_MESSAGE_BYTES + 1),
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
        })
        .await;
    assert!(
        matches!(big_msg, DaemonResponse::Error { ref code, .. } if code == "message_too_large"),
        "oversized message must be rejected, got {big_msg:?}"
    );

    // 3. Oversized channel name (>48 chars) rejected cleanly.
    let bad_channel = peer
        .req(DaemonRequest::CreateChannel {
            group_id: group_id.clone(),
            name: "c".repeat(truongchat_protocol::MAX_CHANNEL_NAME_LEN + 1),
            kind: ChannelKind::Text,
            topic: None,
        })
        .await;
    assert!(
        matches!(bad_channel, DaemonResponse::Error { .. }),
        "oversized channel name must be rejected, got {bad_channel:?}"
    );

    // 4. Create channels up to MAX_CHANNELS_PER_GROUP (50), then verify the 51st is rejected cleanly!
    let existing = init_channels.len();
    for i in existing..truongchat_protocol::MAX_CHANNELS_PER_GROUP {
        let resp = peer
            .req(DaemonRequest::CreateChannel {
                group_id: group_id.clone(),
                name: format!("ch-{i}"),
                kind: ChannelKind::Text,
                topic: None,
            })
            .await;
        assert!(
            matches!(resp, DaemonResponse::ChannelCreated(_)),
            "channel {i} within limit should succeed, got {resp:?}"
        );
    }
    let extra_ch = peer
        .req(DaemonRequest::CreateChannel {
            group_id,
            name: "one-too-many".into(),
            kind: ChannelKind::Text,
            topic: None,
        })
        .await;
    assert!(
        matches!(extra_ch, DaemonResponse::Error { ref code, .. } if code == "channel_limit_reached"),
        "51st channel must be rejected cleanly, got {extra_ch:?}"
    );

    peer.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
