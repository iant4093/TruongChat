//! End-to-end daemon security tests verifying zero-plaintext disk storage, hard passcode lock
//! across restarts, fail-closed RPC enforcement, progressive brute-force rate limiting,
//! Signal-style safety number RPCs, and HTTPS-only link previews over real `truongchat-ipc`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, watch};
use truongchat_daemon::{DaemonConfig, P2pBackendOptions, run_daemon_with_p2p_options};
use truongchat_ipc::{IpcClient, IpcEndpoint};
use truongchat_protocol::{
    ChannelKind, DaemonEvent, DaemonRequest, DaemonResponse, PeerId, UserProfile, UserStatus,
};
use truongchat_state_crdt::{MemorySecretStore, SecretStore, VaultKdfParams};

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tc-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn spawn_disk_daemon(
    dir: &Path,
    secret_store: Arc<dyn SecretStore>,
) -> (
    IpcEndpoint,
    String,
    watch::Sender<bool>,
    tokio::task::JoinHandle<Result<(), truongchat_daemon::DaemonError>>,
) {
    let endpoint = IpcEndpoint::for_dir(dir);
    let config = DaemonConfig {
        data_dir: dir.to_path_buf(),
        ipc_endpoint: endpoint.clone(),
    };
    let options = P2pBackendOptions::disk_without_keyring(dir.to_path_buf())
        .with_secret_store(secret_store)
        .with_vault_kdf(VaultKdfParams::for_tests());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = oneshot::channel();
    let task = tokio::spawn(run_daemon_with_p2p_options(
        config,
        options,
        shutdown_tx.clone(),
        shutdown_rx,
        Some(ready_tx),
    ));
    let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx)
        .await
        .expect("daemon ready timeout")
        .expect("daemon ready info");
    let token = ready
        .ipc_auth_token
        .expect("daemon must issue IPC auth token");
    (endpoint, token, shutdown_tx, task)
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

fn scan_dir_for_needles(dir: &Path, needles: &[&str]) -> (usize, u64, usize, Vec<String>) {
    let mut files = Vec::new();
    collect_files_recursive(dir, &mut files);
    let mut total_bytes = 0u64;
    let mut hits = 0usize;
    let mut details = Vec::new();

    for path in &files {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        total_bytes = total_bytes.saturating_add(bytes.len() as u64);
        for needle in needles {
            let needle_bytes = needle.as_bytes();
            let count = bytes
                .windows(needle_bytes.len())
                .filter(|w| *w == needle_bytes)
                .count();
            if count > 0 {
                hits += count;
                details.push(format!("{}: `{needle}` x{count}", path.display()));
            }
        }
    }
    (files.len(), total_bytes, hits, details)
}

async fn shutdown_daemon(
    client: IpcClient,
    task: tokio::task::JoinHandle<Result<(), truongchat_daemon::DaemonError>>,
) {
    let _ = client.request(DaemonRequest::Shutdown).await;
    client.close();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("daemon shutdown timeout")
        .expect("daemon join")
        .expect("daemon clean exit");
}

#[tokio::test]
async fn daemon_zero_plaintext_disk_scan_and_restart_lock_flow() {
    let dir = unique_temp_dir("app-lock-e2e");
    let sound_file = dir.join("horn_input.bin");
    // Place test sound file outside data_dir scan root so we only scan daemon-managed files.
    let sound_input_dir = unique_temp_dir("sound-input");
    let sound_path = sound_input_dir.join("clip.wav");
    std::fs::write(&sound_path, b"RIFFfakewavdata0000").expect("write sound clip");
    let _ = std::fs::remove_file(&sound_file);

    let secret_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let passcode = "my-strong-pass";
    let secret_profile_name = "SecretAgentIan";
    let secret_group_name = "VaultGroup";
    let secret_msg = "DAEMON_DISK_SECRET_4491";
    let secret_sound = "SecretHorn";

    // ── Session 1: Populate sensitive state, enable passcode, lock app, scan every file ──
    let (endpoint, token, _shutdown_tx, task1) =
        spawn_disk_daemon(&dir, Arc::clone(&secret_store)).await;
    let client = IpcClient::with_auth_token(endpoint, token)
        .await
        .expect("connect session 1");
    let mut events = client.subscribe_events();
    tokio::time::sleep(Duration::from_millis(25)).await;

    // Default transparent mode is already encrypted at rest.
    let DaemonResponse::LockStatus(initial_lock) = client
        .request(DaemonRequest::GetLockStatus)
        .await
        .expect("GetLockStatus")
    else {
        panic!("expected LockStatus");
    };
    assert!(!initial_lock.enabled);
    assert!(!initial_lock.locked);
    assert!(initial_lock.storage_encrypted_at_rest);

    // Set sensitive profile display name.
    let DaemonResponse::Identity(updated_id) = client
        .request(DaemonRequest::UpdateProfile {
            profile: UserProfile {
                display_name: secret_profile_name.into(),
                status: UserStatus::Online,
                status_text: Some("Top secret status".into()),
                avatar_blob: None,
                banner_blob: None,
                group_nicknames: BTreeMap::new(),
            },
        })
        .await
        .expect("UpdateProfile")
    else {
        panic!("expected Identity");
    };
    assert_eq!(updated_id.profile.display_name, secret_profile_name);

    // Create group and send secret message.
    let DaemonResponse::GroupCreated(group) = client
        .request(DaemonRequest::CreateGroup {
            name: secret_group_name.into(),
            description: Some("Hidden vault description".into()),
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
    let general = channels
        .iter()
        .find(|c| c.kind == ChannelKind::Text)
        .expect("general text channel");

    let DaemonResponse::MessageSent(sent_msg) = client
        .request(DaemonRequest::SendMessage {
            group_id: group.id.clone(),
            channel_id: general.id.clone(),
            content: secret_msg.into(),
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
        })
        .await
        .expect("SendMessage")
    else {
        panic!("expected MessageSent");
    };
    assert_eq!(sent_msg.content, secret_msg);

    // Add soundboard clip with sensitive name.
    let DaemonResponse::SoundboardClips(clips) = client
        .request(DaemonRequest::AddSoundboardClip {
            group_id: group.id.clone(),
            name: secret_sound.into(),
            file_path: sound_path.to_string_lossy().into_owned(),
            is_join_sound: true,
        })
        .await
        .expect("AddSoundboardClip")
    else {
        panic!("expected SoundboardClips");
    };
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].name, secret_sound);

    // Reject too-short passcodes.
    let short_res = client
        .request(DaemonRequest::EnablePasscode {
            passcode: "123".into(),
            auto_lock_minutes: 15,
        })
        .await
        .expect("short passcode");
    assert!(matches!(short_res, DaemonResponse::Error { .. }));

    // Enable passcode lock and lock immediately.
    let DaemonResponse::LockStatus(enabled_status) = client
        .request(DaemonRequest::EnablePasscode {
            passcode: passcode.into(),
            auto_lock_minutes: 15,
        })
        .await
        .expect("EnablePasscode")
    else {
        panic!("expected LockStatus");
    };
    assert!(enabled_status.enabled);
    assert!(!enabled_status.locked);
    assert_eq!(enabled_status.auto_lock_minutes, 15);
    assert!(enabled_status.storage_encrypted_at_rest);

    let DaemonResponse::LockStatus(locked_status) = client
        .request(DaemonRequest::LockApp)
        .await
        .expect("LockApp")
    else {
        panic!("expected LockStatus");
    };
    assert!(locked_status.enabled);
    assert!(locked_status.locked);

    // Confirm DaemonEvent::AppLocked was emitted.
    let got_locked_evt = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(DaemonEvent::AppLocked) = events.recv().await {
                return true;
            }
        }
    })
    .await
    .expect("AppLocked event timeout");
    assert!(got_locked_evt);

    shutdown_daemon(client, task1).await;

    // ── Test 1: Recursively scan EVERY file in data_dir for ANY plaintext leakage ────────
    let needles = [
        secret_profile_name,
        secret_group_name,
        secret_msg,
        secret_sound,
        passcode,
    ];
    let (file_count, total_bytes, hits, details) = scan_dir_for_needles(&dir, &needles);
    println!(
        "DAEMON_DISK_SCAN_CLEAN files={file_count} total_bytes={total_bytes} plaintext_hits={hits}"
    );
    assert!(file_count > 0, "expected persisted files in data_dir");
    assert_eq!(
        hits,
        0,
        "plaintext secrets leaked to disk:\n{}",
        details.join("\n")
    );
    assert!(dir.join("vault.json").exists(), "vault.json must exist");
    assert!(dir.join("profile.json").exists(), "profile.json must exist");
    assert!(
        dir.join("soundboard.json").exists(),
        "soundboard.json must exist"
    );

    // ── Test 2: Restart on SAME data_dir -> starts locked, fail-closed, rate-limited, unlocks ─
    let (endpoint2, token2, _shutdown_tx2, task2) =
        spawn_disk_daemon(&dir, Arc::clone(&secret_store)).await;
    let client2 = IpcClient::with_auth_token(endpoint2, token2)
        .await
        .expect("connect session 2");
    let mut events2 = client2.subscribe_events();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let DaemonResponse::LockStatus(restarted_lock) = client2
        .request(DaemonRequest::GetLockStatus)
        .await
        .expect("GetLockStatus after restart")
    else {
        panic!("expected LockStatus");
    };
    assert!(restarted_lock.enabled);
    assert!(restarted_lock.locked);
    assert!(restarted_lock.storage_encrypted_at_rest);

    // Sanitized status leaks zero peer/group info while locked.
    let DaemonResponse::Status(locked_daemon_status) = client2
        .request(DaemonRequest::GetStatus)
        .await
        .expect("GetStatus while locked")
    else {
        panic!("expected Status");
    };
    assert_eq!(locked_daemon_status.active_groups, 0);
    assert_eq!(locked_daemon_status.connected_peers, 0);
    assert!(locked_daemon_status.peer_id.as_str().is_empty());

    // Fail-closed: ListGroups, GetMessages, SearchMessages, GetIdentity ALL return app_locked!
    for req in [
        DaemonRequest::ListGroups,
        DaemonRequest::GetMessages {
            group_id: group.id.clone(),
            channel_id: general.id.clone(),
            before_timestamp_ms: None,
            limit: 50,
        },
        DaemonRequest::SearchMessages {
            group_id: group.id.clone(),
            channel_id: None,
            query: secret_msg.into(),
            limit: 20,
        },
        DaemonRequest::GetIdentity,
    ] {
        let resp = client2.request(req).await.expect("locked request");
        assert!(
            matches!(&resp, DaemonResponse::Error { code, .. } if code == "app_locked"),
            "expected app_locked error while locked, got {resp:?}"
        );
    }

    // Wrong passcode 3 times triggers progressive brute-force backoff.
    for _ in 0..3 {
        let resp = client2
            .request(DaemonRequest::UnlockApp {
                passcode: "wrong-pass".into(),
            })
            .await
            .expect("wrong unlock");
        assert!(matches!(resp, DaemonResponse::Error { .. }));
    }
    let DaemonResponse::LockStatus(after_fails) = client2
        .request(DaemonRequest::GetLockStatus)
        .await
        .expect("GetLockStatus after failures")
    else {
        panic!("expected LockStatus");
    };
    assert_eq!(after_fails.failed_attempts, 3);
    assert!(
        after_fails.retry_after_ms > 0,
        "expected cooldown retry_after_ms > 0 after 3 failures"
    );

    // Immediate attempt during cooldown must be rate-limited even with the right passcode.
    let rate_limited_resp = client2
        .request(DaemonRequest::UnlockApp {
            passcode: passcode.into(),
        })
        .await
        .expect("rate-limited unlock");
    assert!(
        matches!(
            &rate_limited_resp,
            DaemonResponse::Error { code, .. } if code == "passcode_rate_limited"
        ),
        "expected passcode_rate_limited during cooldown, got {rate_limited_resp:?}"
    );

    // Wait out the 1s cooldown and unlock with the right passcode.
    tokio::time::sleep(Duration::from_millis(after_fails.retry_after_ms + 150)).await;
    let DaemonResponse::LockStatus(unlocked_status) = client2
        .request(DaemonRequest::UnlockApp {
            passcode: passcode.into(),
        })
        .await
        .expect("unlock with right passcode")
    else {
        panic!("expected LockStatus after unlock");
    };
    assert!(!unlocked_status.locked);
    assert_eq!(unlocked_status.failed_attempts, 0);
    assert_eq!(unlocked_status.retry_after_ms, 0);

    // Verify AppUnlocked event fired.
    let got_unlocked_evt = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(DaemonEvent::AppUnlocked(s)) = events2.recv().await
                && !s.locked
            {
                return true;
            }
        }
    })
    .await
    .expect("AppUnlocked event timeout");
    assert!(got_unlocked_evt);

    // Verify profile, messages, FTS5 search, and soundboard clips all reloaded intact!
    let DaemonResponse::Identity(reloaded_id) = client2
        .request(DaemonRequest::GetIdentity)
        .await
        .expect("GetIdentity after unlock")
    else {
        panic!("expected Identity");
    };
    assert_eq!(reloaded_id.profile.display_name, secret_profile_name);

    let DaemonResponse::Messages { messages, .. } = client2
        .request(DaemonRequest::GetMessages {
            group_id: group.id.clone(),
            channel_id: general.id.clone(),
            before_timestamp_ms: None,
            limit: 50,
        })
        .await
        .expect("GetMessages after unlock")
    else {
        panic!("expected Messages");
    };
    assert!(messages.iter().any(|m| m.content == secret_msg));

    let DaemonResponse::SearchResults(hits) = client2
        .request(DaemonRequest::SearchMessages {
            group_id: group.id.clone(),
            channel_id: None,
            query: secret_msg.into(),
            limit: 20,
        })
        .await
        .expect("SearchMessages after unlock")
    else {
        panic!("expected SearchResults");
    };
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message.content, secret_msg);

    let DaemonResponse::SoundboardClips(reloaded_clips) = client2
        .request(DaemonRequest::ListSoundboardClips { group_id: group.id })
        .await
        .expect("ListSoundboardClips after unlock")
    else {
        panic!("expected SoundboardClips");
    };
    assert_eq!(reloaded_clips.len(), 1);
    assert_eq!(reloaded_clips[0].name, secret_sound);

    shutdown_daemon(client2, task2).await;
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&sound_input_dir);
}

#[tokio::test]
async fn safety_number_rpc_persists_and_emits_verification_event() {
    let dir = unique_temp_dir("safety-number-e2e");
    let secret_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let (endpoint, token, _shutdown_tx, task) = spawn_disk_daemon(&dir, secret_store).await;
    let client = IpcClient::with_auth_token(endpoint, token)
        .await
        .expect("connect");
    let mut events = client.subscribe_events();
    tokio::time::sleep(Duration::from_millis(25)).await;

    let remote_peer = PeerId::from_bytes([0xAB; 32]);
    let DaemonResponse::PeerSafetyNumber(sn) = client
        .request(DaemonRequest::GetPeerSafetyNumber {
            peer_id: remote_peer.clone(),
        })
        .await
        .expect("GetPeerSafetyNumber")
    else {
        panic!("expected PeerSafetyNumber");
    };
    assert_eq!(sn.formatted_groups.len(), 12);
    assert!(
        sn.formatted_groups
            .iter()
            .all(|g| g.len() == 5 && g.bytes().all(|b| b.is_ascii_digit()))
    );
    assert!(!sn.verified);

    let DaemonResponse::PeerSafetyNumber(verified_sn) = client
        .request(DaemonRequest::SetPeerVerified {
            peer_id: remote_peer.clone(),
            verified: true,
        })
        .await
        .expect("SetPeerVerified true")
    else {
        panic!("expected PeerSafetyNumber");
    };
    assert!(verified_sn.verified);
    assert!(verified_sn.verified_at_ms.is_some());
    assert_eq!(verified_sn.fingerprint, sn.fingerprint);

    let got_evt = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(DaemonEvent::PeerVerificationChanged { peer_id, verified }) =
                events.recv().await
                && peer_id == remote_peer
            {
                return verified;
            }
        }
    })
    .await
    .expect("PeerVerificationChanged event timeout");
    assert!(got_evt);

    // Query again to verify SQLite persistence.
    let DaemonResponse::PeerSafetyNumber(reloaded) = client
        .request(DaemonRequest::GetPeerSafetyNumber {
            peer_id: remote_peer,
        })
        .await
        .expect("GetPeerSafetyNumber reload")
    else {
        panic!("expected PeerSafetyNumber");
    };
    assert!(reloaded.verified);
    assert_eq!(reloaded.fingerprint, sn.fingerprint);

    shutdown_daemon(client, task).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn https_only_link_preview_rejects_http_and_blocks_private_ips() {
    let dir = unique_temp_dir("https-preview-e2e");
    let secret_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let (endpoint, token, _shutdown_tx, task) = spawn_disk_daemon(&dir, secret_store).await;
    let client = IpcClient::with_auth_token(endpoint, token)
        .await
        .expect("connect");

    let http_resp = client
        .request(DaemonRequest::GenerateLinkPreview {
            url: "http://example.com".into(),
        })
        .await
        .expect("http link preview");
    match http_resp {
        DaemonResponse::Error { code, message } => {
            assert_eq!(code, "invalid_url");
            assert_eq!(
                message,
                "Only HTTPS links support previews to protect your privacy."
            );
        }
        other => panic!("expected invalid_url error for http://, got {other:?}"),
    }

    let ssrf_resp = client
        .request(DaemonRequest::GenerateLinkPreview {
            url: "https://127.0.0.1/secret".into(),
        })
        .await
        .expect("ssrf link preview");
    assert!(
        matches!(&ssrf_resp, DaemonResponse::Error { code, .. } if code == "ssrf_blocked"),
        "expected ssrf_blocked for private IP, got {ssrf_resp:?}"
    );

    shutdown_daemon(client, task).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn locked_status_and_actions_leak_zero_sensitive_metadata_and_sanitize_voice_config() {
    use truongchat_daemon::voice_controller::sanitize_voice_config;
    use truongchat_daemon::{DaemonBackend, LocalDaemonBackend};
    use truongchat_protocol::{ConnectionHealth, VoiceConfig};

    // 1. Voice config sanitizer rejects NaN / Inf / -Inf / out-of-range ducking.
    let bad = sanitize_voice_config(VoiceConfig {
        input_gain: f32::NAN,
        output_gain: f32::INFINITY,
        duck_screen_share_pct: 255,
        bitrate_kbps: 9999,
        ..VoiceConfig::default()
    });
    assert!(bad.input_gain.is_finite() && (0.0..=2.0).contains(&bad.input_gain));
    assert!(bad.output_gain.is_finite() && (0.0..=2.0).contains(&bad.output_gain));
    assert_eq!(bad.duck_screen_share_pct, 100);
    assert!(bad.bitrate_kbps <= 512);

    // 2. P2pDaemonBackend locked GetStatus & voice/group actions leak zero secrets.
    let dir = unique_temp_dir("locked-zero-leak");
    let secret_store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let (endpoint, token, _shutdown_tx, task) = spawn_disk_daemon(&dir, secret_store.clone()).await;
    let client = IpcClient::with_auth_token(endpoint, token)
        .await
        .expect("connect");

    let real_peer_id = match client
        .request(DaemonRequest::GetIdentity)
        .await
        .expect("get identity")
    {
        DaemonResponse::Identity(id) => id.peer_id.as_str().to_owned(),
        other => panic!("expected Identity, got {other:?}"),
    };
    let secret_group_name = "SECRET_GROUP_ZERO_LEAK_R8";
    let secret_channel_name = "secret-voice-room-r8";
    let group_id = match client
        .request(DaemonRequest::CreateGroup {
            name: secret_group_name.into(),
            description: None,
        })
        .await
        .expect("create group")
    {
        DaemonResponse::GroupCreated(group) => group.id,
        other => panic!("expected GroupCreated, got {other:?}"),
    };
    let channel_id = match client
        .request(DaemonRequest::CreateChannel {
            group_id: group_id.clone(),
            name: secret_channel_name.into(),
            kind: ChannelKind::Voice,
            topic: None,
        })
        .await
        .expect("create voice channel")
    {
        DaemonResponse::ChannelCreated(ch) => ch.id,
        other => panic!("expected ChannelCreated, got {other:?}"),
    };
    let _ = client
        .request(DaemonRequest::JoinVoiceChannel {
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
        })
        .await
        .expect("join voice");
    let _ = client
        .request(DaemonRequest::EnablePasscode {
            passcode: "246810".into(),
            auto_lock_minutes: 5,
        })
        .await
        .expect("enable passcode");
    let _ = client
        .request(DaemonRequest::LockApp)
        .await
        .expect("lock app");

    let locked_status = match client
        .request(DaemonRequest::GetStatus)
        .await
        .expect("locked status")
    {
        DaemonResponse::Status(s) => s,
        other => panic!("expected Status, got {other:?}"),
    };
    assert!(locked_status.peer_id.as_str().is_empty());
    assert!(locked_status.device_id.as_str().is_empty());
    assert_eq!(locked_status.health, ConnectionHealth::Offline);
    assert_eq!(locked_status.connected_peers, 0);
    assert_eq!(locked_status.active_groups, 0);
    assert!(locked_status.relay_url.is_none());

    let json = serde_json::to_string(&locked_status).expect("serialize status");
    assert!(!json.contains(&real_peer_id));
    assert!(!json.contains(secret_group_name));
    assert!(!json.contains(secret_channel_name));
    assert!(!json.contains("loopback_ws_token"));
    assert!(!json.contains("unread"));

    for req in [
        DaemonRequest::LeaveVoiceChannel,
        DaemonRequest::SetVoiceState {
            muted: true,
            deafened: false,
        },
        DaemonRequest::StopScreenShare,
        DaemonRequest::ListGroups,
        DaemonRequest::GetIdentity,
    ] {
        let resp = client.request(req).await.expect("locked request");
        assert!(
            matches!(&resp, DaemonResponse::Error { code, .. } if code == "app_locked"),
            "expected app_locked, got {resp:?}"
        );
    }

    shutdown_daemon(client, task).await;
    let _ = std::fs::remove_dir_all(&dir);

    // 3. LocalDaemonBackend clears busy_reason (voice/transfers) and returns sanitized status on lock.
    let local_dir = unique_temp_dir("local-locked-zero-leak");
    let (evt_tx, _evt_rx) = tokio::sync::broadcast::channel(16);
    let (shut_tx, _shut_rx) = watch::channel(false);
    let local = LocalDaemonBackend::new(local_dir.clone(), evt_tx, shut_tx);
    let _ = local
        .handle_request(DaemonRequest::EnablePasscode {
            passcode: "135791".into(),
            auto_lock_minutes: 5,
        })
        .await;
    let _ = local.handle_request(DaemonRequest::LockApp).await;
    let st = local.status();
    assert!(st.peer_id.as_str().is_empty());
    assert!(st.device_id.as_str().is_empty());
    assert_eq!(st.active_groups, 0);
    assert_eq!(st.health, ConnectionHealth::Offline);
    assert!(local.busy_reason().is_none());
    let _ = std::fs::remove_dir_all(&local_dir);
}
