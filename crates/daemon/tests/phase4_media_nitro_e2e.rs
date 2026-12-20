//! End-to-end integration tests for Phase 2/3/4 daemon wiring:
//! - Real `truongchat-audio-engine` (`VoiceEngine`) voice config, peer volume, PTT, audio devices,
//!   and soundboard (including automatic VC join sound playback).
//! - Real `truongchat-video-engine` + `truongchat-media-transport` (`RelayTreeController`,
//!   `negotiate_codec`, `DualRungEncoder`, `FramePacer`) streaming `TCV1` binary frames over the
//!   authenticated loopback WebSocket server.
//! - Real `StateDb::evict_lru_blobs` + `BlobManager` storage quota & cache clearing preserving
//!   pinned blobs and chat text history.
//! - Cryptographically signed multi-device pairing challenges & `DeviceRecord` verification.
//! - Strict SSRF-blocking sender-side link preview validation.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use truongchat_daemon::{
    DaemonConfig, P2pBackendOptions, link_preview::parse_opengraph_html,
    run_daemon_with_p2p_options,
};
use truongchat_ipc::{IpcClient, IpcEndpoint};
use truongchat_protocol::{
    ChannelKind, DaemonEvent, DaemonRequest, DaemonResponse, LoopbackVideoPacket,
    NoiseSuppressionMode, PeerId, ScreenShareConfig, VideoCodec, ViewerCodecCapabilities,
    VoiceConfig,
};
use truongchat_state_crdt::{now_ms, verify_device_record};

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

/// Connects an authenticated RFC 6455 client to the daemon's loopback WebSocket server.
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

/// Reads a single unmasked server-to-client RFC 6455 WebSocket frame.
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
async fn phase4_voice_soundboard_screenshare_tcv1_quota_pairing_and_ssrf_e2e() {
    let dir = std::env::temp_dir().join(format!(
        "tc-phase4-e2e-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");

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
    assert_eq!(ready.loopback_ws_token.len(), 64);

    let client = IpcClient::with_auth_token(
        endpoint,
        ready
            .ipc_auth_token
            .expect("daemon must issue IPC auth token"),
    )
    .await
    .expect("connect daemon");
    let mut events = client.subscribe_events();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let DaemonResponse::Identity(initial_identity) = client
        .request(DaemonRequest::GetIdentity)
        .await
        .expect("GetIdentity")
    else {
        panic!("expected Identity");
    };

    // Create a group (provisions #general text + Lounge voice channels).
    let DaemonResponse::GroupCreated(group) = client
        .request(DaemonRequest::CreateGroup {
            name: "Phase 4 Nitro Crew".into(),
            description: Some("Full media + Nitro integration test".into()),
        })
        .await
        .expect("CreateGroup")
    else {
        panic!("expected GroupCreated");
    };

    let DaemonResponse::Channels(channels) = client
        .request(DaemonRequest::ListChannels {
            group_id: group.id.clone(),
        })
        .await
        .expect("ListChannels")
    else {
        panic!("expected Channels");
    };
    let text_ch = channels
        .iter()
        .find(|c| c.kind == ChannelKind::Text)
        .expect("default text channel")
        .clone();
    let voice_ch = channels
        .iter()
        .find(|c| c.kind == ChannelKind::Voice)
        .expect("default voice channel")
        .clone();

    // -----------------------------------------------------------------------
    // 1. Phase 2 Voice Engine: devices, config, peer volume, PTT & soundboard
    // -----------------------------------------------------------------------
    assert!(matches!(
        client
            .request(DaemonRequest::ListAudioDevices)
            .await
            .expect("ListAudioDevices"),
        DaemonResponse::AudioDevices(_)
    ));

    let desired_voice = VoiceConfig {
        input_device_id: Some("mic-studio".into()),
        output_device_id: Some("dac-headphones".into()),
        input_gain: 1.25,
        output_gain: 0.9,
        bitrate_kbps: 999, // must clamp cleanly to 512 kbps
        stereo_music_mode: true,
        noise_suppression: NoiseSuppressionMode::Studio,
        echo_cancellation: true,
        ptt_enabled: true,
        ptt_keybind: Some("V".into()),
        duck_screen_share_pct: 45,
    };
    let DaemonResponse::VoiceConfig(updated_voice) = client
        .request(DaemonRequest::UpdateVoiceConfig(desired_voice))
        .await
        .expect("UpdateVoiceConfig")
    else {
        panic!("expected VoiceConfig");
    };
    assert_eq!(updated_voice.bitrate_kbps, 512);
    assert_eq!(
        updated_voice.noise_suppression,
        NoiseSuppressionMode::Studio
    );
    assert!(updated_voice.stereo_music_mode);
    assert!(updated_voice.echo_cancellation);
    assert!(updated_voice.ptt_enabled);
    assert_eq!(updated_voice.ptt_keybind.as_deref(), Some("V"));
    assert_eq!(updated_voice.duck_screen_share_pct, 45);

    let DaemonResponse::VoiceConfig(fetched_voice) = client
        .request(DaemonRequest::GetVoiceConfig)
        .await
        .expect("GetVoiceConfig")
    else {
        panic!("expected VoiceConfig");
    };
    assert_eq!(fetched_voice, updated_voice);

    let remote_peer = PeerId::from_bytes([0x42; 32]);
    assert_eq!(
        client
            .request(DaemonRequest::SetPeerVolume {
                peer_id: remote_peer,
                volume: 1.75,
            })
            .await
            .expect("SetPeerVolume"),
        DaemonResponse::Ack
    );
    assert_eq!(
        client
            .request(DaemonRequest::SetPttActive(true))
            .await
            .expect("SetPttActive true"),
        DaemonResponse::Ack
    );
    assert_eq!(
        client
            .request(DaemonRequest::SetPttActive(false))
            .await
            .expect("SetPttActive false"),
        DaemonResponse::Ack
    );

    // Soundboard clips + automatic VC join sound trigger
    let DaemonResponse::SoundboardClips(clips) = client
        .request(DaemonRequest::AddSoundboardClip {
            group_id: group.id.clone(),
            name: "Entrance Chime".into(),
            file_path: "entrance.opus".into(),
            is_join_sound: true,
        })
        .await
        .expect("AddSoundboardClip join sound")
    else {
        panic!("expected SoundboardClips");
    };
    assert_eq!(clips.len(), 1);
    assert!(clips[0].is_join_sound);
    let join_clip_id = clips[0].id.clone();

    let DaemonResponse::SoundboardClips(clips2) = client
        .request(DaemonRequest::AddSoundboardClip {
            group_id: group.id.clone(),
            name: "Airhorn".into(),
            file_path: "airhorn.opus".into(),
            is_join_sound: false,
        })
        .await
        .expect("AddSoundboardClip normal")
    else {
        panic!("expected SoundboardClips");
    };
    assert_eq!(clips2.len(), 2);
    let airhorn_id = clips2[1].id.clone();

    assert_eq!(
        client
            .request(DaemonRequest::PlaySoundboardClip {
                group_id: group.id.clone(),
                clip_id: airhorn_id.clone(),
            })
            .await
            .expect("PlaySoundboardClip"),
        DaemonResponse::Ack
    );
    let _ = recv_matching_event(&mut events, |e| {
        matches!(
            e,
            DaemonEvent::SoundboardPlayed { group_id, clip_id, .. }
                if *group_id == group.id && *clip_id == airhorn_id
        )
    })
    .await;

    // Joining the voice channel must automatically trigger the group's join sound clip!
    let DaemonResponse::VoiceJoined(voice_snap) = client
        .request(DaemonRequest::JoinVoiceChannel {
            group_id: group.id.clone(),
            channel_id: voice_ch.id.clone(),
        })
        .await
        .expect("JoinVoiceChannel")
    else {
        panic!("expected VoiceJoined");
    };
    assert_eq!(
        voice_snap.loopback_ws_url.as_deref(),
        Some(ready.loopback_ws_url.as_str())
    );
    let _ = recv_matching_event(&mut events, |e| {
        matches!(
            e,
            DaemonEvent::SoundboardPlayed { group_id, clip_id, .. }
                if *group_id == group.id && *clip_id == join_clip_id
        )
    })
    .await;

    // -----------------------------------------------------------------------
    // 2. Phase 3 Screen Share + RelayTree + Codec Negotiation + Loopback TCV1
    // -----------------------------------------------------------------------
    assert!(matches!(
        client
            .request(DaemonRequest::ListCaptureSources)
            .await
            .expect("ListCaptureSources"),
        DaemonResponse::CaptureSources(_)
    ));

    let mut ws = connect_loopback_ws(&ready.loopback_ws_url, &ready.loopback_ws_token).await;

    assert_eq!(
        client
            .request(DaemonRequest::StartScreenShareWithConfig {
                group_id: group.id.clone(),
                channel_id: voice_ch.id.clone(),
                config: ScreenShareConfig {
                    source_id: "display:0".into(),
                    include_app_audio: true,
                    target_fps: 60,
                    max_bitrate_kbps: 20_000,
                    preferred_codec: VideoCodec::Av1,
                    hdr_to_sdr: true,
                },
            })
            .await
            .expect("StartScreenShareWithConfig"),
        DaemonResponse::Ack
    );

    let _ = recv_matching_event(&mut events, |e| {
        matches!(
            e,
            DaemonEvent::RelayTreeUpdated(tree)
                if tree.group_id == group.id && tree.streamer_peer_id == initial_identity.peer_id
        )
    })
    .await;

    let DaemonResponse::StreamStats(Some(initial_stats)) = client
        .request(DaemonRequest::GetStreamStats)
        .await
        .expect("GetStreamStats")
    else {
        panic!("expected Some(StreamStatsSnapshot)");
    };
    assert_eq!(initial_stats.codec, VideoCodec::Av1);
    assert_eq!(initial_stats.width, 3840);
    assert_eq!(initial_stats.height, 2160);

    // Watch with a viewer lacking AV1 & HEVC hardware decode -> negotiates down to H.264
    // and emits live TCV1 binary frames over the authenticated loopback WebSocket!
    assert_eq!(
        client
            .request(DaemonRequest::WatchStream {
                group_id: group.id.clone(),
                channel_id: voice_ch.id.clone(),
                streamer_peer_id: initial_identity.peer_id.clone(),
                capabilities: ViewerCodecCapabilities {
                    supports_av1_hw: false,
                    supports_hevc_hw: false,
                    supports_h264_hw: true,
                    max_width: 3840,
                    max_height: 2160,
                },
            })
            .await
            .expect("WatchStream"),
        DaemonResponse::Ack
    );

    let DaemonResponse::StreamStats(Some(negotiated_stats)) = client
        .request(DaemonRequest::GetStreamStats)
        .await
        .expect("GetStreamStats after WatchStream")
    else {
        panic!("expected Some(StreamStatsSnapshot)");
    };
    assert_eq!(negotiated_stats.codec, VideoCodec::H264);

    // Read frames from loopback WS until we observe the reconfigured H.264 TCV1 keyframe.
    let decoded_h264_frame = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (opcode, payload) = read_server_ws_frame(&mut ws).await;
            if opcode != 0x2 {
                continue;
            }
            let pkt = LoopbackVideoPacket::decode_ws_binary(&payload)
                .expect("valid TCV1 binary video packet");
            assert_eq!(pkt.width, 3840);
            assert_eq!(pkt.height, 2160);
            assert!(!pkt.payload.is_empty());
            if pkt.codec == VideoCodec::H264 && pkt.is_keyframe {
                return pkt;
            }
        }
    })
    .await
    .expect("timed out waiting for live H.264 TCV1 keyframe on loopback WS");
    assert_eq!(decoded_h264_frame.codec, VideoCodec::H264);
    assert!(decoded_h264_frame.is_keyframe);
    // Verify H.264 Annex-B start code prefix (`00 00 00 01`)
    assert!(decoded_h264_frame.payload.starts_with(&[0, 0, 0, 1]));

    assert_eq!(
        client
            .request(DaemonRequest::StopWatchingStream)
            .await
            .expect("StopWatchingStream"),
        DaemonResponse::Ack
    );
    assert_eq!(
        client
            .request(DaemonRequest::StopScreenShare)
            .await
            .expect("StopScreenShare"),
        DaemonResponse::Ack
    );
    assert_eq!(
        client
            .request(DaemonRequest::GetStreamStats)
            .await
            .expect("GetStreamStats after stop"),
        DaemonResponse::StreamStats(None)
    );
    assert_eq!(
        client
            .request(DaemonRequest::LeaveVoiceChannel)
            .await
            .expect("LeaveVoiceChannel"),
        DaemonResponse::Ack
    );
    drop(ws);

    // -----------------------------------------------------------------------
    // 3. Phase 4 Storage Quota & LRU Clear (preserving pinned blobs & text!)
    // -----------------------------------------------------------------------
    let unpinned_file = dir.join("ephemeral_clip.txt");
    let pinned_file = dir.join("pinned_spec.txt");
    let unpinned_bytes = b"ephemeral unpinned attachment payload 1234567890";
    let pinned_bytes = b"important pinned attachment payload";
    std::fs::write(&unpinned_file, unpinned_bytes).expect("write unpinned");
    std::fs::write(&pinned_file, pinned_bytes).expect("write pinned");

    let DaemonResponse::BlobUploaded(att_unpinned) = client
        .request(DaemonRequest::UploadBlob {
            file_path: unpinned_file.to_string_lossy().into_owned(),
            mime_type: "text/plain".into(),
            group_id: None,
        })
        .await
        .expect("UploadBlob unpinned")
    else {
        panic!("expected BlobUploaded");
    };
    let DaemonResponse::BlobUploaded(att_pinned) = client
        .request(DaemonRequest::UploadBlob {
            file_path: pinned_file.to_string_lossy().into_owned(),
            mime_type: "text/plain".into(),
            group_id: None,
        })
        .await
        .expect("UploadBlob pinned")
    else {
        panic!("expected BlobUploaded");
    };

    let DaemonResponse::MessageSent(msg_unpinned) = client
        .request(DaemonRequest::SendMessage {
            group_id: group.id.clone(),
            channel_id: text_ch.id.clone(),
            content: "Unpinned attachment message stays in history".into(),
            reply_to: None,
            attachments: vec![att_unpinned.clone()],
            link_preview: None,
        })
        .await
        .expect("SendMessage unpinned")
    else {
        panic!("expected MessageSent");
    };
    let DaemonResponse::MessageSent(msg_pinned) = client
        .request(DaemonRequest::SendMessage {
            group_id: group.id.clone(),
            channel_id: text_ch.id.clone(),
            content: "Pinned attachment message stays pinned".into(),
            reply_to: None,
            attachments: vec![att_pinned.clone()],
            link_preview: None,
        })
        .await
        .expect("SendMessage pinned")
    else {
        panic!("expected MessageSent");
    };

    assert_eq!(
        client
            .request(DaemonRequest::SetPinnedMessage {
                group_id: group.id.clone(),
                channel_id: text_ch.id.clone(),
                message_id: msg_pinned.id.clone(),
                pinned: true,
            })
            .await
            .expect("SetPinnedMessage"),
        DaemonResponse::Ack
    );

    let DaemonResponse::StorageQuota(quota_before) = client
        .request(DaemonRequest::GetStorageQuota {
            group_id: group.id.clone(),
        })
        .await
        .expect("GetStorageQuota before clear")
    else {
        panic!("expected StorageQuota");
    };
    assert_eq!(
        quota_before.used_cache_bytes,
        (unpinned_bytes.len() + pinned_bytes.len()) as u64
    );
    assert_eq!(quota_before.pinned_bytes, pinned_bytes.len() as u64);

    let DaemonResponse::StorageQuota(quota_updated) = client
        .request(DaemonRequest::UpdateStorageQuota {
            group_id: group.id.clone(),
            max_cache_bytes: 512 * 1024 * 1024,
            max_blob_age_days: 14,
        })
        .await
        .expect("UpdateStorageQuota")
    else {
        panic!("expected StorageQuota");
    };
    assert_eq!(quota_updated.max_cache_bytes, 512 * 1024 * 1024);
    assert_eq!(quota_updated.max_blob_age_days, 14);

    assert_eq!(
        client
            .request(DaemonRequest::ClearGroupBlobCache {
                group_id: group.id.clone(),
            })
            .await
            .expect("ClearGroupBlobCache"),
        DaemonResponse::Ack
    );

    let DaemonResponse::StorageQuota(quota_after) = client
        .request(DaemonRequest::GetStorageQuota {
            group_id: group.id.clone(),
        })
        .await
        .expect("GetStorageQuota after clear")
    else {
        panic!("expected StorageQuota");
    };
    assert_eq!(quota_after.used_cache_bytes, pinned_bytes.len() as u64);
    assert_eq!(quota_after.pinned_bytes, pinned_bytes.len() as u64);

    // Text history must remain 100% intact after clearing blob cache.
    let DaemonResponse::Messages { messages, .. } = client
        .request(DaemonRequest::GetMessages {
            group_id: group.id.clone(),
            channel_id: text_ch.id.clone(),
            before_timestamp_ms: None,
            limit: 50,
        })
        .await
        .expect("GetMessages after ClearGroupBlobCache")
    else {
        panic!("expected Messages");
    };
    assert!(messages.iter().any(|m| m.id == msg_unpinned.id));
    assert!(messages.iter().any(|m| m.id == msg_pinned.id && m.pinned));

    // -----------------------------------------------------------------------
    // 4. Phase 4 Multi-Device Pairing (signed challenge + signed DeviceRecord)
    // -----------------------------------------------------------------------
    let DaemonResponse::DevicePairing(challenge) = client
        .request(DaemonRequest::CreateDevicePairingChallenge)
        .await
        .expect("CreateDevicePairingChallenge")
    else {
        panic!("expected DevicePairing");
    };
    assert_eq!(challenge.code.len(), 6);
    assert!(challenge.expires_at_ms > now_ms());
    assert!(challenge.expires_at_ms <= now_ms() + 5 * 60 * 1000 + 2000);

    // Invalid code must be rejected.
    let bad_pair = client
        .request(DaemonRequest::CompleteDevicePairing {
            code: "000000-wrong".into(),
            device_name: "Rogue Device".into(),
        })
        .await
        .expect("CompleteDevicePairing bad code");
    assert!(matches!(
        bad_pair,
        DaemonResponse::Error { ref code, .. } if code == "invalid_pairing_code"
    ));

    // Valid code registers a root-signed DeviceRecord.
    assert_eq!(
        client
            .request(DaemonRequest::CompleteDevicePairing {
                code: challenge.code.clone(),
                device_name: "Workstation Secondary".into(),
            })
            .await
            .expect("CompleteDevicePairing valid"),
        DaemonResponse::Ack
    );

    // Replaying the same code must fail (single-use).
    let replay_pair = client
        .request(DaemonRequest::CompleteDevicePairing {
            code: challenge.code,
            device_name: "Replay Device".into(),
        })
        .await
        .expect("CompleteDevicePairing replay");
    assert!(matches!(
        replay_pair,
        DaemonResponse::Error { ref code, .. } if code == "invalid_pairing_code"
    ));

    let DaemonResponse::Identity(paired_identity) = client
        .request(DaemonRequest::GetIdentity)
        .await
        .expect("GetIdentity after pairing")
    else {
        panic!("expected Identity");
    };
    let paired_device = paired_identity
        .devices
        .iter()
        .find(|d| d.device_name == "Workstation Secondary")
        .expect("newly paired device must appear in identity.devices");
    verify_device_record(&paired_identity.peer_id, paired_device)
        .expect("paired DeviceRecord owner_signature must verify cryptographically");

    // -----------------------------------------------------------------------
    // 5. Phase 4 SSRF-Safe Sender-Side Link Preview Blocking + OG Parsing
    // -----------------------------------------------------------------------
    for blocked in [
        "https://127.0.0.1/admin",
        "https://10.0.0.1/internal",
        "https://172.16.0.1/internal",
        "https://192.168.1.1/router",
        "https://169.254.169.254/latest/meta-data/",
        "https://0.0.0.0/",
        "https://[::1]/",
        "https://[fc00::1]/",
        "https://[fe80::1]/",
        "https://localhost:8080/",
        "https://nas.local/",
    ] {
        let res = client
            .request(DaemonRequest::GenerateLinkPreview {
                url: blocked.to_owned(),
            })
            .await
            .expect("GenerateLinkPreview SSRF RPC");
        assert!(
            matches!(res, DaemonResponse::Error { ref code, .. } if code == "ssrf_blocked"),
            "expected ssrf_blocked for {blocked}, got {res:?}"
        );
    }

    for invalid in [
        "http://example.com/",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "ftp://example.com/",
    ] {
        let res = client
            .request(DaemonRequest::GenerateLinkPreview {
                url: invalid.to_owned(),
            })
            .await
            .expect("GenerateLinkPreview invalid scheme RPC");
        assert!(
            matches!(res, DaemonResponse::Error { ref code, .. } if code == "invalid_url"),
            "expected invalid_url for {invalid}, got {res:?}"
        );
    }

    let parsed = parse_opengraph_html(
        "https://example.com/demo",
        r#"<html><head><meta property="og:title" content="Demo Title"><meta property="og:description" content="Safe preview"></head></html>"#,
    )
    .expect("OG HTML parser");
    assert_eq!(parsed.title.as_deref(), Some("Demo Title"));
    assert_eq!(parsed.description.as_deref(), Some("Safe preview"));
    assert_eq!(parsed.thumb_data_url, None);

    // Clean shutdown
    assert_eq!(
        client.request(DaemonRequest::Shutdown).await.unwrap(),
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
