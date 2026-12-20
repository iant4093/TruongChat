//! Shared protocol contracts for TruongChat.
//!
//! Defines strongly-typed identifiers, identity/profile records, group/channel/member schemas,
//! chat messages & attachments, signed capability mutations, epoch key bundles, invite tickets,
//! gossip wire frames, and daemon <-> UI IPC contracts.

pub mod group;
pub mod identity;
pub mod ids;
pub mod ipc;
pub mod media;
pub mod message;
pub mod security;

pub use group::{ChannelKind, ChannelMeta, GroupSummary, MemberRecord, MemberRole};
pub use identity::{
    DeviceRecord, IdentityRecoveryBundle, LocalIdentitySummary, UserProfile, UserStatus,
};
pub use ids::{
    BlobHash, ChannelId, DeviceId, EpochId, GroupId, MessageId, PeerId, ShardKey, SignatureHex,
    X25519PublicKey, decode_hex_array, encode_hex, validate_year_month,
};
pub use ipc::{
    BlobTransferDirection, BlobTransferProgress, BlobTransferState, ConnectionHealth, DaemonEvent,
    DaemonRequest, DaemonResponse, DaemonStatus, IpcRequestFrame, IpcResponseFrame, IpcWireMessage,
    PeerNetworkMetrics, SearchResult, VoicePresenceSnapshot,
};
pub use media::{
    AudioDeviceInfo, CaptureSourceInfo, CaptureSourceKind, DevicePairingChallenge,
    EncodedVideoFrame, LOOPBACK_CODEC_AV1, LOOPBACK_CODEC_H264, LOOPBACK_CODEC_HEVC,
    LOOPBACK_FLAG_FALLBACK_1080P, LOOPBACK_FLAG_KEYFRAME, LOOPBACK_VIDEO_HEADER_BYTES,
    LOOPBACK_VIDEO_MAGIC, LOOPBACK_VIDEO_VERSION, LoopbackVideoPacket, NoiseSuppressionMode,
    PeerAudioLevel, RelayTelemetry, RelayTreeNode, RelayTreeSnapshot, ScreenShareConfig,
    SoundboardClip, StorageQuotaConfig, StreamQualityRung, StreamStatsSnapshot,
    VOICE_DATAGRAM_HEADER_BYTES, VOICE_DATAGRAM_MAGIC, VOICE_DATAGRAM_VERSION,
    VOICE_FLAG_APP_AUDIO, VOICE_FLAG_DTX, VOICE_FLAG_STEREO, VideoCodec, ViewerCodecCapabilities,
    VoiceConfig, VoiceDatagramPacket,
};
pub use message::{
    AttachmentMeta, ChatMessage, CustomEmote, LinkPreview, ReactionSummary, ReactionUpdate,
};
pub use security::{
    AppLockStatus, BootstrapPeer, CapabilityMutation, EpochKeyBundle, GossipFrame,
    INVITE_TICKET_PREFIX, InviteTicket, PeerSafetyNumber, SignedCapability, VoiceRosterEntry,
    WrappedEpochKey,
};

use thiserror::Error;

/// Current wire and IPC protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum number of active members supported in a single tight-knit P2P mesh group.
pub const MAX_GROUP_MEMBERS: usize = 10;

/// Maximum UTF-8 byte length of a single chat message body.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// Maximum number of attachments allowed on a single chat message.
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

/// Maximum length of a custom emote shortcode name (excluding colons).
pub const MAX_EMOTE_NAME_LEN: usize = 32;

/// Maximum character length of a group name.
pub const MAX_GROUP_NAME_LEN: usize = 64;

/// Maximum character length of a channel name.
pub const MAX_CHANNEL_NAME_LEN: usize = 48;

/// Maximum number of channels allowed in a single group.
pub const MAX_CHANNELS_PER_GROUP: usize = 50;

/// Maximum number of custom emotes allowed in a single group.
pub const MAX_EMOTES_PER_GROUP: usize = 100;

/// Maximum number of soundboard clips allowed in a single group.
pub const MAX_SOUNDBOARD_CLIPS_PER_GROUP: usize = 50;

/// Maximum byte size of a sender-generated `data:image/...` link preview thumbnail.
pub const MAX_LINK_PREVIEW_THUMB_BYTES: usize = 64 * 1024;

/// Maximum single IPC frame payload size (16 MiB).
pub const MAX_IPC_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Protocol validation and codec errors.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("{label} expected {expected_hex_len} hex characters, got {actual_hex_len}")]
    InvalidHexLength {
        label: &'static str,
        expected_hex_len: usize,
        actual_hex_len: usize,
    },
    #[error("{label} contains non-hexadecimal character")]
    InvalidHexChar { label: &'static str },
    #[error("invalid shard year_month `{0}` (expected YYYY-MM)")]
    InvalidYearMonth(String),
    #[error("group member count {count} exceeds maximum {max}")]
    GroupMemberLimitExceeded { count: usize, max: usize },
    #[error("epoch key bundle must contain at least one wrapped key")]
    EmptyEpochBundle,
    #[error("duplicate recipient `{0}` in epoch key bundle")]
    DuplicateRecipient(PeerId),
    #[error("unsupported protocol version {found} (expected {expected})")]
    UnsupportedProtocolVersion { found: u32, expected: u32 },
    #[error("invalid invite ticket: {0}")]
    InvalidInviteTicket(String),
    #[error("codec error: {0}")]
    Codec(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_peer(seed: u8) -> PeerId {
        PeerId::from_bytes([seed; 32])
    }

    fn sample_x25519(seed: u8) -> X25519PublicKey {
        X25519PublicKey::from_bytes([seed.wrapping_add(1); 32])
    }

    fn sample_sig(seed: u8) -> SignatureHex {
        SignatureHex::from_bytes([seed.wrapping_add(2); 64])
    }

    fn sample_blob(seed: u8) -> BlobHash {
        BlobHash::from_bytes([seed.wrapping_add(3); 32])
    }

    fn assert_round_trip<T>(value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let bin = postcard::to_allocvec(value).expect("postcard serialize");
        let from_bin: T = postcard::from_bytes(&bin).expect("postcard deserialize");
        assert_eq!(&from_bin, value, "postcard round-trip mismatch");

        let json = serde_json::to_string(value).expect("serde_json serialize");
        let from_json: T = serde_json::from_str(&json).expect("serde_json deserialize");
        assert_eq!(&from_json, value, "serde_json round-trip mismatch");
    }

    #[test]
    fn constants_and_id_encodings_hold() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(MAX_GROUP_MEMBERS, 10);

        let peer = sample_peer(0xab);
        assert_eq!(peer.as_str().len(), 64);
        assert_eq!(peer.to_bytes().unwrap(), [0xab; 32]);

        let blob = sample_blob(0x10);
        assert_eq!(blob.to_bytes().unwrap(), [0x13; 32]);

        let shard = ShardKey::new(GroupId::new("g1"), ChannelId::new("c1"), "2026-12").unwrap();
        assert_eq!(shard.storage_key(), "g1_c1_2026-12");
        assert!(ShardKey::new(GroupId::new("g1"), ChannelId::new("c1"), "2026-13").is_err());
        assert!(ShardKey::new(GroupId::new("g1"), ChannelId::new("c1"), "26-12").is_err());
    }

    #[test]
    fn max_group_members_invariant_enforced_in_epoch_bundle() {
        let make_keys = |count: usize| -> Vec<WrappedEpochKey> {
            (0..count)
                .map(|i| WrappedEpochKey {
                    recipient_peer_id: sample_peer(i as u8),
                    recipient_x25519_pubkey: sample_x25519(i as u8),
                    ephemeral_x25519_pubkey: sample_x25519(200),
                    nonce: [7u8; 12],
                    wrapped_key_ciphertext: vec![1, 2, 3, 4],
                })
                .collect()
        };

        let ok_bundle = EpochKeyBundle {
            group_id: GroupId::generate(),
            epoch_id: EpochId::INITIAL,
            issuer_peer_id: sample_peer(0),
            issued_at_ms: 1_700_000_000_000,
            wrapped_keys: make_keys(MAX_GROUP_MEMBERS),
            signature: sample_sig(1),
        };
        assert!(ok_bundle.validate().is_ok());
        assert_round_trip(&ok_bundle);

        let too_many = EpochKeyBundle {
            wrapped_keys: make_keys(MAX_GROUP_MEMBERS + 1),
            ..ok_bundle.clone()
        };
        assert_eq!(
            too_many.validate(),
            Err(ProtocolError::GroupMemberLimitExceeded { count: 11, max: 10 })
        );

        let empty = EpochKeyBundle {
            wrapped_keys: vec![],
            ..ok_bundle.clone()
        };
        assert_eq!(empty.validate(), Err(ProtocolError::EmptyEpochBundle));

        let mut dup = ok_bundle.clone();
        dup.wrapped_keys[1].recipient_peer_id = dup.wrapped_keys[0].recipient_peer_id.clone();
        assert!(matches!(
            dup.validate(),
            Err(ProtocolError::DuplicateRecipient(_))
        ));
    }

    #[test]
    fn invite_ticket_encode_decode_and_expiry() {
        let ticket = InviteTicket {
            version: PROTOCOL_VERSION,
            group_id: GroupId::generate(),
            group_name: "Squad Night".into(),
            invite_secret: [0x55; 32],
            expires_at_ms: 1_800_000_000_000,
            inviter_peer_id: sample_peer(1),
            admin_sig: sample_sig(2),
            bootstrap_peers: vec![BootstrapPeer {
                peer_id: sample_peer(1),
                relay_url: Some("https://relay.example.net".into()),
                direct_addrs: vec!["192.168.1.10:41234".into()],
            }],
        };

        assert_round_trip(&ticket);
        let encoded = ticket.encode_ticket().unwrap();
        assert!(encoded.starts_with(INVITE_TICKET_PREFIX));
        let decoded = InviteTicket::decode_ticket(&encoded).unwrap();
        assert_eq!(decoded, ticket);
        assert!(!ticket.is_expired(1_799_999_999_999));
        assert!(ticket.is_expired(1_800_000_000_000));
    }

    #[test]
    fn gossip_frames_and_capabilities_round_trip() {
        let group_id = GroupId::generate();
        let channel_id = ChannelId::generate();
        let shard = ShardKey::new(group_id.clone(), channel_id.clone(), "2026-12").unwrap();

        let cap = SignedCapability {
            id: "cap-1".into(),
            group_id: group_id.clone(),
            epoch_id: EpochId::INITIAL,
            issuer_peer_id: sample_peer(1),
            issued_at_ms: 1_700_000_001_000,
            mutation: CapabilityMutation::KickAndRevoke {
                target_peer: sample_peer(9),
                next_epoch: EpochId::INITIAL.next(),
                reason: Some("inactive".into()),
            },
            signature: sample_sig(3),
        };

        let frames = vec![
            GossipFrame::VersionHandshake {
                protocol_version: PROTOCOL_VERSION,
                peer_id: sample_peer(1),
                device_id: DeviceId::generate(),
                app_version: "1.0.0".into(),
            },
            GossipFrame::EncryptedCrdtDelta {
                group_id: group_id.clone(),
                shard: shard.clone(),
                epoch_id: EpochId::INITIAL,
                sender_id: sample_peer(1),
                nonce: [9u8; 12],
                ciphertext: vec![0xde, 0xad, 0xbe, 0xef],
            },
            GossipFrame::CapabilityBroadcast { capability: cap },
            GossipFrame::TypingIndicator {
                group_id: group_id.clone(),
                channel_id: channel_id.clone(),
                peer_id: sample_peer(2),
                is_typing: true,
                timestamp_ms: 1_700_000_002_000,
            },
            GossipFrame::PresenceHeartbeat {
                group_id: group_id.clone(),
                peer_id: sample_peer(2),
                status: UserStatus::DoNotDisturb,
                status_text: Some("In raid".into()),
                timestamp_ms: 1_700_000_003_000,
            },
            GossipFrame::VoiceRosterUpdate {
                group_id: group_id.clone(),
                entries: vec![VoiceRosterEntry {
                    peer_id: sample_peer(1),
                    channel_id: channel_id.clone(),
                    muted: false,
                    deafened: false,
                    speaking: true,
                    screen_sharing: true,
                    screen_fps: Some(60),
                    screen_resolution: Some("3840x2160".into()),
                    joined_at_ms: 1_700_000_000_500,
                }],
                timestamp_ms: 1_700_000_004_000,
            },
            GossipFrame::SyncRequest {
                group_id: group_id.clone(),
                shard: shard.clone(),
                requester_id: sample_peer(3),
                version_vector: vec![1, 2, 3],
            },
            GossipFrame::SyncResponse {
                group_id,
                shard,
                epoch_id: EpochId::INITIAL,
                sender_id: sample_peer(1),
                nonce: [4u8; 12],
                encrypted_delta: vec![4, 5, 6],
            },
        ];

        for frame in &frames {
            assert_round_trip(frame);
        }
    }

    #[test]
    fn ipc_wire_messages_round_trip_postcard_and_json() {
        let group_id = GroupId::generate();
        let channel_id = ChannelId::generate();
        let msg_id = MessageId::generate();

        let mut nicknames = BTreeMap::new();
        nicknames.insert(group_id.clone(), "Ian".into());
        let profile = UserProfile {
            display_name: "Ian Truong".into(),
            status: UserStatus::Online,
            status_text: Some("Building TruongChat".into()),
            avatar_blob: Some(sample_blob(1)),
            banner_blob: None,
            group_nicknames: nicknames,
        };
        assert_eq!(profile.effective_name(&group_id), "Ian");

        let msg = ChatMessage {
            id: msg_id.clone(),
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
            author_id: sample_peer(1),
            timestamp_ms: 1_700_000_010_000,
            content: "Hello P2P mesh!".into(),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: vec![AttachmentMeta {
                blob_hash: sample_blob(5),
                filename: "clip.mp4".into(),
                mime_type: "video/mp4".into(),
                size_bytes: 12_345_678,
                width: Some(3840),
                height: Some(2160),
                blurhash: Some("LEHV6nWB2yk8pyo0adR*.7kCMdnj".into()),
                thumb_blob_hash: Some(sample_blob(6)),
                seeder_count: 3,
            }],
            link_preview: Some(LinkPreview {
                url: "https://example.com".into(),
                title: Some("Example".into()),
                description: Some("Sender-generated preview".into()),
                site_name: Some("example.com".into()),
                thumb_data_url: Some("data:image/webp;base64,UklGRh4=".into()),
            }),
            reactions: vec![ReactionSummary {
                emoji: "🔥".into(),
                emote_id: None,
                reactors: vec![sample_peer(1), sample_peer(2)],
            }],
            pinned: false,
        };

        let wire_messages = vec![
            IpcWireMessage::Request(IpcRequestFrame {
                request_id: 1,
                request: DaemonRequest::SendMessage {
                    group_id: group_id.clone(),
                    channel_id: channel_id.clone(),
                    content: msg.content.clone(),
                    reply_to: None,
                    attachments: msg.attachments.clone(),
                    link_preview: msg.link_preview.clone(),
                },
            }),
            IpcWireMessage::Request(IpcRequestFrame {
                request_id: 2,
                request: DaemonRequest::UpdateProfile { profile },
            }),
            IpcWireMessage::Response(IpcResponseFrame {
                request_id: 1,
                response: DaemonResponse::MessageSent(msg.clone()),
            }),
            IpcWireMessage::Response(IpcResponseFrame {
                request_id: 3,
                response: DaemonResponse::SearchResults(vec![SearchResult {
                    message: msg.clone(),
                    snippet: "Hello <b>P2P</b> mesh!".into(),
                    rank: -1.25,
                }]),
            }),
            IpcWireMessage::Event(DaemonEvent::MessageReceived(msg)),
            IpcWireMessage::Event(DaemonEvent::BlobProgress(BlobTransferProgress {
                blob_hash: sample_blob(5),
                filename: "clip.mp4".into(),
                direction: BlobTransferDirection::Download,
                state: BlobTransferState::Transferring,
                bytes_transferred: 4_000_000,
                total_bytes: 12_345_678,
                seeder_count: 3,
                error: None,
            })),
            IpcWireMessage::Event(DaemonEvent::VoicePresenceChanged(VoicePresenceSnapshot {
                group_id,
                channel_id,
                participants: vec![],
                active_screen_sharer: None,
                loopback_ws_url: Some("ws://127.0.0.1:54321".into()),
                loopback_ws_token: Some("session-token-hex".into()),
            })),
        ];

        for wire in &wire_messages {
            assert_round_trip(wire);
        }
    }

    #[test]
    fn loopback_video_packet_tcv1_binary_wire_round_trip() {
        let packet = LoopbackVideoPacket {
            version: LOOPBACK_VIDEO_VERSION,
            codec: VideoCodec::Hevc,
            is_keyframe: true,
            is_fallback_1080p: false,
            width: 3840,
            height: 2160,
            gop_id: 42,
            pts_us: 1_234_567_890,
            audio_clock_offset_us: -18_500,
            payload: vec![0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xaf, 0xfe],
        };

        let encoded = packet.encode_ws_binary();
        assert_eq!(
            encoded.len(),
            LOOPBACK_VIDEO_HEADER_BYTES + packet.payload.len()
        );
        assert_eq!(&encoded[0..4], &LOOPBACK_VIDEO_MAGIC);
        assert_eq!(encoded[4], LOOPBACK_VIDEO_VERSION);
        assert_eq!(encoded[5], LOOPBACK_CODEC_HEVC);
        assert_eq!(encoded[6], LOOPBACK_FLAG_KEYFRAME);
        assert_eq!(encoded[7], 0);
        assert_eq!(u16::from_le_bytes([encoded[8], encoded[9]]), 3840);
        assert_eq!(u16::from_le_bytes([encoded[10], encoded[11]]), 2160);
        assert_eq!(
            u32::from_le_bytes([encoded[12], encoded[13], encoded[14], encoded[15]]),
            42
        );
        assert_eq!(
            u64::from_le_bytes(encoded[16..24].try_into().unwrap()),
            1_234_567_890
        );
        assert_eq!(
            i64::from_le_bytes(encoded[24..32].try_into().unwrap()),
            -18_500
        );

        let decoded = LoopbackVideoPacket::decode_ws_binary(&encoded).expect("decode TCV1");
        assert_eq!(decoded, packet);

        // Fallback 1080p AV1 delta frame
        let frame = EncodedVideoFrame {
            track_rung: StreamQualityRung::Fallback1080p60,
            gop_id: 99,
            frame_index: 5,
            is_keyframe: false,
            codec: VideoCodec::Av1,
            width: 1920,
            height: 1080,
            pts_us: 9_876_543,
            data: vec![0x12, 0x00, 0x0a, 0x0b],
        };
        let fallback_pkt = LoopbackVideoPacket::from_encoded_frame(&frame, 420);
        let fallback_bin = fallback_pkt.encode_ws_binary();
        assert_eq!(fallback_bin[5], LOOPBACK_CODEC_AV1);
        assert_eq!(fallback_bin[6], LOOPBACK_FLAG_FALLBACK_1080P);
        assert_eq!(
            LoopbackVideoPacket::decode_ws_binary(&fallback_bin).unwrap(),
            fallback_pkt
        );

        // Reject truncated and bad-magic frames
        assert!(LoopbackVideoPacket::decode_ws_binary(&encoded[..16]).is_err());
        let mut bad_magic = encoded.clone();
        bad_magic[0] = b'X';
        assert!(LoopbackVideoPacket::decode_ws_binary(&bad_magic).is_err());
    }

    #[test]
    fn voice_datagram_and_phase234_ipc_contracts_round_trip() {
        let datagram = VoiceDatagramPacket {
            version: VOICE_DATAGRAM_VERSION,
            flags: VOICE_FLAG_STEREO | VOICE_FLAG_APP_AUDIO,
            sequence: 512,
            timestamp_samples: 48_000 * 10,
            epoch_id: 3,
            sender_ssrc: 0xdead_beef,
            opus_payload: vec![0xfc, 0x01, 0x02, 0x03],
        };
        let encoded_dgram = datagram.encode_datagram();
        assert_eq!(
            encoded_dgram.len(),
            VOICE_DATAGRAM_HEADER_BYTES + datagram.opus_payload.len()
        );
        assert_eq!(
            VoiceDatagramPacket::decode_datagram(&encoded_dgram).unwrap(),
            datagram
        );
        assert_round_trip(&datagram);

        let group_id = GroupId::generate();
        let channel_id = ChannelId::generate();
        let peer_a = sample_peer(1);
        let peer_b = sample_peer(2);

        let config = ScreenShareConfig {
            source_id: "display:0".into(),
            include_app_audio: true,
            target_fps: 60,
            max_bitrate_kbps: 20_000,
            preferred_codec: VideoCodec::Hevc,
            hdr_to_sdr: true,
        };
        let relay_tree = RelayTreeSnapshot {
            streamer_peer_id: peer_a.clone(),
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
            nodes: vec![
                RelayTreeNode {
                    peer_id: peer_a.clone(),
                    parent_peer_id: None,
                    backup_parent_id: None,
                    hop_depth: 0,
                    is_leaf_pinned: false,
                    active_rung: StreamQualityRung::Primary4k60,
                },
                RelayTreeNode {
                    peer_id: peer_b.clone(),
                    parent_peer_id: Some(peer_a.clone()),
                    backup_parent_id: None,
                    hop_depth: 1,
                    is_leaf_pinned: true,
                    active_rung: StreamQualityRung::Fallback1080p60,
                },
            ],
            generation: 7,
        };
        let stats = StreamStatsSnapshot {
            codec: VideoCodec::Hevc,
            width: 3840,
            height: 2160,
            fps: 59.94,
            bitrate_kbps: 18_400,
            hop_depth: 1,
            rtt_ms: 14,
            packet_loss_pct: 0.2,
            jitter_ms: 1.5,
            dropped_gops: 0,
            active_rung: StreamQualityRung::Primary4k60,
            decoder_backend: "VideoToolbox/WebCodecs".into(),
        };

        let wire_messages = vec![
            IpcWireMessage::Request(IpcRequestFrame {
                request_id: 10,
                request: DaemonRequest::UpdateVoiceConfig(VoiceConfig::default()),
            }),
            IpcWireMessage::Request(IpcRequestFrame {
                request_id: 11,
                request: DaemonRequest::StartScreenShareWithConfig {
                    group_id: group_id.clone(),
                    channel_id: channel_id.clone(),
                    config,
                },
            }),
            IpcWireMessage::Request(IpcRequestFrame {
                request_id: 12,
                request: DaemonRequest::WatchStream {
                    group_id: group_id.clone(),
                    channel_id: channel_id.clone(),
                    streamer_peer_id: peer_a.clone(),
                    capabilities: ViewerCodecCapabilities::default(),
                },
            }),
            IpcWireMessage::Response(IpcResponseFrame {
                request_id: 10,
                response: DaemonResponse::VoiceConfig(VoiceConfig::default()),
            }),
            IpcWireMessage::Response(IpcResponseFrame {
                request_id: 12,
                response: DaemonResponse::RelayTree(Some(relay_tree.clone())),
            }),
            IpcWireMessage::Response(IpcResponseFrame {
                request_id: 13,
                response: DaemonResponse::StreamStats(Some(stats.clone())),
            }),
            IpcWireMessage::Response(IpcResponseFrame {
                request_id: 14,
                response: DaemonResponse::StorageQuota(StorageQuotaConfig::default()),
            }),
            IpcWireMessage::Event(DaemonEvent::AudioLevels(vec![PeerAudioLevel {
                peer_id: peer_a.clone(),
                rms_db: -24.5,
                is_speaking: true,
            }])),
            IpcWireMessage::Event(DaemonEvent::RelayTreeUpdated(relay_tree)),
            IpcWireMessage::Event(DaemonEvent::StreamStatsUpdated(stats)),
            IpcWireMessage::Event(DaemonEvent::SoundboardPlayed {
                group_id,
                clip_id: "clip-1".into(),
                played_by: peer_b,
            }),
        ];

        for wire in &wire_messages {
            assert_round_trip(wire);
        }
    }

    #[test]
    fn security_lock_and_safety_number_ipc_contracts_round_trip() {
        let peer = sample_peer(0x42);
        let lock_status = AppLockStatus {
            enabled: true,
            locked: false,
            auto_lock_minutes: 15,
            failed_attempts: 1,
            retry_after_ms: 5_000,
            storage_encrypted_at_rest: true,
        };
        let safety_number = PeerSafetyNumber {
            peer_id: peer.clone(),
            fingerprint: "a1b2c3d4e5f6".into(),
            formatted_groups: vec![
                "12345".into(),
                "67890".into(),
                "24680".into(),
                "13579".into(),
            ],
            verified: true,
            verified_at_ms: Some(1_766_219_121_000),
        };

        assert_round_trip(&lock_status);
        assert_round_trip(&safety_number);

        let requests = vec![
            DaemonRequest::GetLockStatus,
            DaemonRequest::EnablePasscode {
                passcode: "correct horse battery staple".into(),
                auto_lock_minutes: 15,
            },
            DaemonRequest::ChangePasscode {
                current_passcode: "old-passcode".into(),
                new_passcode: "new-passcode".into(),
            },
            DaemonRequest::DisablePasscode {
                current_passcode: "new-passcode".into(),
            },
            DaemonRequest::SetAutoLockMinutes { minutes: 30 },
            DaemonRequest::LockApp,
            DaemonRequest::UnlockApp {
                passcode: "new-passcode".into(),
            },
            DaemonRequest::TouchActivity,
            DaemonRequest::GetPeerSafetyNumber {
                peer_id: peer.clone(),
            },
            DaemonRequest::SetPeerVerified {
                peer_id: peer.clone(),
                verified: true,
            },
        ];
        for (i, request) in requests.into_iter().enumerate() {
            assert_round_trip(&IpcWireMessage::Request(IpcRequestFrame {
                request_id: 100 + i as u64,
                request,
            }));
        }

        let responses = vec![
            DaemonResponse::LockStatus(lock_status.clone()),
            DaemonResponse::PeerSafetyNumber(safety_number),
        ];
        for (i, response) in responses.into_iter().enumerate() {
            assert_round_trip(&IpcWireMessage::Response(IpcResponseFrame {
                request_id: 200 + i as u64,
                response,
            }));
        }

        let events = vec![
            DaemonEvent::AppLocked,
            DaemonEvent::AppUnlocked(lock_status),
            DaemonEvent::PeerVerificationChanged {
                peer_id: peer,
                verified: true,
            },
        ];
        for event in events {
            assert_round_trip(&IpcWireMessage::Event(event));
        }
    }
}
