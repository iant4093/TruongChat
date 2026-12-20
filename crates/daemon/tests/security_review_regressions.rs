//! Round 1 security & performance regression tests for `P2pDaemonBackend`:
//! - `DaemonRequest::UploadBlob` JSON backward compatibility when `group_id` is omitted.
//! - Group-scoped `UploadBlob` stores `TCEB` ChaCha20-Poly1305 AEAD ciphertext (never plaintext).
//! - `VideoSessionManager` + `IrohMediaTransport` share fail-closed `PeerAccessControl` and
//!   `MediaEpochCipher`, syncing on `JoinVoiceChannel`, immediately revoking + rotating/zeroizing
//!   keys on `KickMember`, and clearing on `LeaveVoiceChannel`.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, watch};
use truongchat_daemon::{DaemonBackend, P2pDaemonBackend};
use truongchat_media_transport::{
    DEFAULT_GOP_TTL, IrohMediaConfig, IrohMediaTransport, MediaControlMessage, MediaTransport,
    ReceivedMediaEvent,
};
use truongchat_protocol::{ChannelKind, DaemonRequest, DaemonResponse, PeerId, StreamQualityRung};
use truongchat_state_crdt::{is_encrypted_blob, now_ms};

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tc-sec-reg-{tag}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create tmp dir");
    dir
}

#[test]
fn upload_blob_json_omitting_group_id_deserializes_for_ts_compat() {
    let legacy_json = r#"{"UploadBlob":{"file_path":"/tmp/a.png","mime_type":"image/png"}}"#;
    let decoded: DaemonRequest =
        serde_json::from_str(legacy_json).expect("legacy TS UploadBlob JSON must deserialize");
    assert!(matches!(
        decoded,
        DaemonRequest::UploadBlob {
            file_path,
            mime_type,
            group_id: None,
        } if file_path == "/tmp/a.png" && mime_type == "image/png"
    ));
}

#[tokio::test]
async fn group_scoped_upload_blob_encrypts_with_real_epoch_key_as_tceb() {
    let dir = tmp_dir("tceb-upload");
    let (events, _) = broadcast::channel(64);
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let backend = P2pDaemonBackend::start_ephemeral(events, shutdown_tx)
        .await
        .expect("start ephemeral p2p backend");

    let DaemonResponse::GroupCreated(group) = backend
        .handle_request(DaemonRequest::CreateGroup {
            name: "Encrypted Files".into(),
            description: None,
        })
        .await
    else {
        panic!("expected GroupCreated");
    };

    let sample_path = dir.join("secret_notes.txt");
    let plaintext = b"super-secret-group-attachment-payload-998877";
    std::fs::write(&sample_path, plaintext).expect("write sample");

    let DaemonResponse::BlobUploaded(meta) = backend
        .handle_request(DaemonRequest::UploadBlob {
            file_path: sample_path.to_string_lossy().into_owned(),
            mime_type: "text/plain".into(),
            group_id: Some(group.id.clone()),
        })
        .await
    else {
        panic!("expected BlobUploaded");
    };

    let host_service = backend.service().expect("unlocked");
    // Stored raw blob bytes in iroh-blobs MUST be TCEB ciphertext, never plaintext.
    let raw_stored = host_service
        .node()
        .blobs()
        .read_blob_bytes(&meta.blob_hash)
        .await
        .expect("read raw blob bytes");
    assert!(
        is_encrypted_blob(&raw_stored),
        "group UploadBlob MUST store TCEB-encrypted ciphertext"
    );
    assert_ne!(raw_stored, plaintext);

    // Decrypting with the group's real epoch key recovers the exact plaintext.
    let decrypted = host_service
        .node()
        .blobs()
        .read_decrypted_blob_bytes(&meta.blob_hash, &group.id, host_service.state())
        .await
        .expect("decrypt stored TCEB blob");
    assert_eq!(decrypted, plaintext);

    // Cache entry must be recorded under the real group_id (not "local").
    let entry = host_service
        .state()
        .db()
        .get_blob_cache_entry(&meta.blob_hash)
        .expect("query blob_cache")
        .expect("blob_cache entry present");
    assert_eq!(entry.group_id, group.id);

    backend.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn media_security_syncs_on_voice_join_and_revokes_and_rotates_on_kick() {
    let (events, _) = broadcast::channel(64);
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let backend = P2pDaemonBackend::start_ephemeral(events, shutdown_tx)
        .await
        .expect("start host backend");

    // Fail-closed defaults before joining any voice channel.
    let video = backend.video_session();
    assert!(video.access_control().is_enforced());
    assert!(video.media_cipher().require_encryption());
    assert!(!video.media_cipher().has_active_key());
    assert_eq!(video.access_control().allowed_count(), 0);

    // Attach a live IrohMediaTransport sharing the EXACT same security handles.
    let media_cfg = IrohMediaConfig {
        use_relays: false,
        gop_ttl: DEFAULT_GOP_TTL,
    };
    let host_media = Arc::new(
        IrohMediaTransport::start_with_security(
            iroh::SecretKey::from_bytes(&[0x42; 32]),
            media_cfg.clone(),
            video.access_control(),
            video.media_cipher(),
        )
        .await
        .expect("start host media transport"),
    );
    let mut host_events = host_media.take_event_rx().expect("host event rx");
    video.attach_media_transport(Arc::clone(&host_media));

    // Create a group (provisions #general + Voice Lounge).
    let DaemonResponse::GroupCreated(group) = backend
        .handle_request(DaemonRequest::CreateGroup {
            name: "Voice Sec".into(),
            description: None,
        })
        .await
    else {
        panic!("expected GroupCreated");
    };

    // Start a real second P2P backend for Bob and join via a real signed InviteTicket.
    let (bob_events, _) = broadcast::channel(64);
    let (bob_shutdown_tx, _bob_shutdown_rx) = watch::channel(false);
    let bob_backend = P2pDaemonBackend::start_ephemeral(bob_events, bob_shutdown_tx)
        .await
        .expect("start bob backend");
    let bob_service = bob_backend.service().expect("bob unlocked");
    let bob_secret = bob_service.node().endpoint().secret_key().clone();
    let bob_media = IrohMediaTransport::start(bob_secret, media_cfg)
        .await
        .expect("start bob media transport");
    let bob_peer: PeerId = bob_media.peer_id();
    assert_eq!(bob_peer, bob_service.identity_summary().peer_id);

    let host_service_id = backend
        .service()
        .expect("host unlocked")
        .identity_summary()
        .peer_id;
    let DaemonResponse::InviteTicket { ticket, .. } = backend
        .handle_request(DaemonRequest::CreateInviteTicket {
            group_id: group.id.clone(),
            ttl_secs: 600,
        })
        .await
    else {
        panic!("expected InviteTicket");
    };
    let bob_joined = bob_backend
        .handle_request(DaemonRequest::JoinGroupByTicket { ticket })
        .await;
    assert!(matches!(bob_joined, DaemonResponse::GroupCreated(_)));

    let DaemonResponse::Channels(channels) = backend
        .handle_request(DaemonRequest::ListChannels {
            group_id: group.id.clone(),
        })
        .await
    else {
        panic!("expected Channels");
    };
    let voice_ch = channels
        .into_iter()
        .find(|c| c.kind == ChannelKind::Voice)
        .expect("default voice channel");

    // Join voice channel -> syncs active members + active epoch key into media security.
    let joined = backend
        .handle_request(DaemonRequest::JoinVoiceChannel {
            group_id: group.id.clone(),
            channel_id: voice_ch.id.clone(),
        })
        .await;
    assert!(matches!(joined, DaemonResponse::VoiceJoined(_)));
    assert!(video.access_control().is_allowed(&host_service_id));
    assert!(video.access_control().is_allowed(&bob_peer));
    assert!(video.media_cipher().has_active_key());
    let epoch_before_kick = video.media_cipher().active_epoch_id();
    let (_, old_voice_ct) = video
        .media_cipher()
        .encrypt_voice_payload(&bob_peer, 1, b"epoch-1-audio")
        .expect("encrypt epoch 1 frame");

    // Bob (allowed member) can connect and deliver control messages.
    let host_pid = bob_media
        .connect_peer(host_media.endpoint_addr())
        .await
        .expect("allowed bob connects");
    bob_media
        .send_control_message(
            &host_pid,
            &MediaControlMessage::UnsubscribeTrack {
                rung: StreamQualityRung::Primary4k60,
            },
        )
        .await
        .expect("bob control message");
    let evt = tokio::time::timeout(Duration::from_secs(2), host_events.recv())
        .await
        .expect("host receives bob control event")
        .expect("event ok");
    assert!(matches!(
        evt,
        ReceivedMediaEvent::ControlMessage { ref from, .. } if from == &bob_peer
    ));

    // Kick Bob -> MUST immediately revoke Bob on PeerAccessControl, disconnect Bob's QUIC
    // connection, rotate MediaEpochCipher to epoch + 1, and zeroize the old epoch key!
    let kicked = backend
        .handle_request(DaemonRequest::KickMember {
            group_id: group.id.clone(),
            target_peer: bob_peer.clone(),
            reason: Some("test revocation".into()),
        })
        .await;
    assert_eq!(kicked, DaemonResponse::Ack);
    assert!(!video.access_control().is_allowed(&bob_peer));
    assert!(video.access_control().is_allowed(&host_service_id));
    assert!(video.media_cipher().active_epoch_id() > epoch_before_kick);
    assert!(
        video
            .media_cipher()
            .decrypt_voice_payload(&bob_peer, 1, &old_voice_ct)
            .is_err(),
        "old epoch voice ciphertext MUST fail decryption after KickMember rotation"
    );
    assert_eq!(host_media.cached_peer_count(), 0);

    // Leaving voice clears allowlist and zeroizes all media epoch keys.
    assert_eq!(
        backend
            .handle_request(DaemonRequest::LeaveVoiceChannel)
            .await,
        DaemonResponse::Ack
    );
    assert_eq!(video.access_control().allowed_count(), 0);
    assert!(!video.media_cipher().has_active_key());

    let _ = bob_media.shutdown().await;
    let _ = host_media.shutdown().await;
    bob_backend.shutdown().await;
    backend.shutdown().await;
}

#[tokio::test]
async fn import_recovery_bundle_returns_friendly_errors_and_round_trips() {
    let (events, _) = broadcast::channel(64);
    let (shutdown_tx, _shutdown_rx) = watch::channel(false);
    let backend = P2pDaemonBackend::start_ephemeral(events, shutdown_tx)
        .await
        .expect("start ephemeral p2p backend");

    let original_peer = match backend.handle_request(DaemonRequest::GetIdentity).await {
        DaemonResponse::Identity(id) => id.peer_id,
        other => panic!("expected Identity, got {other:?}"),
    };

    // 1. Export valid bundle using fast test params.
    let exporter =
        truongchat_state_crdt::LocalIdentity::generate(truongchat_protocol::DeviceId::generate());
    let valid_bundle = exporter
        .export_recovery_bundle_with_params("correct horse", 1_765_000_000_000, 1024, 1, 1)
        .expect("export bundle");

    // 2. Empty passphrase rejected with friendly plain-English error.
    match backend
        .handle_request(DaemonRequest::ImportRecoveryBundle {
            bundle: valid_bundle.clone(),
            passphrase: "   ".into(),
        })
        .await
    {
        DaemonResponse::Error { code, message } => {
            assert_eq!(code, "invalid_passphrase");
            assert!(message.to_lowercase().contains("passphrase"));
        }
        other => panic!("expected Error for empty passphrase, got {other:?}"),
    }

    // 3. Wrong passphrase rejected with friendly plain-English error (no raw crypto internals).
    match backend
        .handle_request(DaemonRequest::ImportRecoveryBundle {
            bundle: valid_bundle.clone(),
            passphrase: "wrong passphrase".into(),
        })
        .await
    {
        DaemonResponse::Error { code, message } => {
            assert_eq!(code, "invalid_recovery_bundle");
            assert!(message.contains("Couldn't unlock"));
        }
        other => panic!("expected Error for wrong passphrase, got {other:?}"),
    }

    // 4. Malformed/tampered bundle rejected with friendly plain-English error.
    let mut bad_bundle = valid_bundle.clone();
    bad_bundle.ciphertext[0] ^= 0xAA;
    match backend
        .handle_request(DaemonRequest::ImportRecoveryBundle {
            bundle: bad_bundle,
            passphrase: "correct horse".into(),
        })
        .await
    {
        DaemonResponse::Error { code, message } => {
            assert_eq!(code, "invalid_recovery_bundle");
            assert!(message.contains("Couldn't unlock"));
        }
        other => panic!("expected Error for tampered bundle, got {other:?}"),
    }

    // 5. Valid bundle succeeds and returns recovered peer_id.
    match backend
        .handle_request(DaemonRequest::ImportRecoveryBundle {
            bundle: valid_bundle,
            passphrase: "correct horse".into(),
        })
        .await
    {
        DaemonResponse::Identity(summary) => {
            assert_eq!(summary.peer_id, exporter.peer_id());
            assert_ne!(summary.peer_id, original_peer);
        }
        other => panic!("expected recovered Identity, got {other:?}"),
    }

    backend.shutdown().await;
}
