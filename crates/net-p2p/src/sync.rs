//! Custom `/truongchat/sync/1` direct QUIC RPC protocol for:
//! - `VersionHandshake` (detecting protocol version skew immediately)
//! - 1-RTT Loro CRDT anti-entropy `VersionVector` diff exchange
//! - Multi-peer `InviteTicket` onboarding (dialing any online bootstrap peer)
//! - Full group CRDT snapshot fetch

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};
use truongchat_protocol::{
    CapabilityMutation, ChatMessage, DaemonEvent, DeviceId, EpochId, EpochKeyBundle, GroupId,
    GroupSummary, MAX_GROUP_MEMBERS, MAX_IPC_FRAME_BYTES, MemberRecord, MemberRole,
    PROTOCOL_VERSION, PeerId, ShardKey, SignedCapability, UserProfile, X25519PublicKey,
};
use truongchat_state_crdt::{
    KnownPeerRecord, LocalIdentity, StateStore, create_epoch_key_bundle,
    decode_and_verify_invite_ticket, encrypt_crdt_delta, now_ms, sign_capability,
    verify_capability_signature, verify_epoch_key_bundle,
};

use crate::NetP2pError;
use crate::node::endpoint_id_to_peer_id;

/// Maximum time to wait for a peer to open and send a `/truongchat/sync/1` request frame.
const SYNC_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// ALPN identifier for TruongChat direct sync, version handshake, and invite onboarding streams.
pub const SYNC_ALPN: &[u8] = b"/truongchat/sync/1";

/// Payload size threshold above which `/truongchat/sync/1` frames are gzip-compressed.
pub const SYNC_COMPRESS_THRESHOLD_BYTES: usize = 4 * 1024;

/// 4-byte wire magic prefix marking a gzip-compressed `/truongchat/sync/1` frame payload.
/// Uncompressed `postcard` enum frames start with a small discriminant byte and never match this.
const COMPRESSED_FRAME_MAGIC: &[u8; 4] = b"TCGZ";

/// Encodes a serialized sync payload, transparently gzip-compressing payloads larger than
/// [`SYNC_COMPRESS_THRESHOLD_BYTES`] when compression reduces wire size.
pub fn encode_sync_payload(payload: &[u8]) -> Result<Vec<u8>, NetP2pError> {
    if payload.len() <= SYNC_COMPRESS_THRESHOLD_BYTES {
        return Ok(payload.to_vec());
    }
    let mut encoder = GzEncoder::new(Vec::with_capacity(payload.len() / 3), Compression::fast());
    encoder.write_all(payload)?;
    let compressed = encoder.finish()?;
    if compressed
        .len()
        .saturating_add(COMPRESSED_FRAME_MAGIC.len())
        < payload.len()
    {
        let mut out = Vec::with_capacity(COMPRESSED_FRAME_MAGIC.len() + compressed.len());
        out.extend_from_slice(COMPRESSED_FRAME_MAGIC);
        out.extend_from_slice(&compressed);
        Ok(out)
    } else {
        Ok(payload.to_vec())
    }
}

/// Decodes a `/truongchat/sync/1` frame payload, transparently decompressing frames prefixed
/// with [`COMPRESSED_FRAME_MAGIC`] while strictly capping decompressed output to
/// [`MAX_IPC_FRAME_BYTES`] to prevent zip-bomb OOM attacks. Backward-compatible with raw frames.
pub fn decode_sync_payload(raw: &[u8]) -> Result<Vec<u8>, NetP2pError> {
    if let Some(body) = raw.strip_prefix(COMPRESSED_FRAME_MAGIC) {
        if raw.len() > MAX_IPC_FRAME_BYTES {
            return Err(NetP2pError::FrameTooLarge {
                size: raw.len(),
                max: MAX_IPC_FRAME_BYTES,
            });
        }
        if body.is_empty() {
            return Err(NetP2pError::Codec("empty compressed sync frame".into()));
        }
        let mut decoder = GzDecoder::new(body).take((MAX_IPC_FRAME_BYTES as u64) + 1);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .map_err(|e| NetP2pError::Codec(format!("decompress sync frame: {e}")))?;
        if out.len() > MAX_IPC_FRAME_BYTES {
            return Err(NetP2pError::FrameTooLarge {
                size: out.len(),
                max: MAX_IPC_FRAME_BYTES,
            });
        }
        Ok(out)
    } else {
        if raw.len() > MAX_IPC_FRAME_BYTES {
            return Err(NetP2pError::FrameTooLarge {
                size: raw.len(),
                max: MAX_IPC_FRAME_BYTES,
            });
        }
        Ok(raw.to_vec())
    }
}

/// Request envelope sent over a single bidirectional `/truongchat/sync/1` QUIC stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncRpcRequest {
    VersionHandshake {
        protocol_version: u32,
        peer_id: PeerId,
        device_id: DeviceId,
        app_version: String,
    },
    DeltaSync {
        group_id: GroupId,
        shard: ShardKey,
        requester_id: PeerId,
        remote_version_vector: Vec<u8>,
    },
    GroupSnapshotSync {
        group_id: GroupId,
        requester_id: PeerId,
    },
    InviteJoin {
        ticket_encoded: String,
        joiner_peer_id: PeerId,
        joiner_x25519_pubkey: X25519PublicKey,
        profile: UserProfile,
    },
}

/// Response envelope returned over `/truongchat/sync/1`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SyncRpcResponse {
    HandshakeAck {
        protocol_version: u32,
        peer_id: PeerId,
        device_id: DeviceId,
        compatible: bool,
    },
    DeltaSyncReply {
        epoch_id: EpochId,
        sender_id: PeerId,
        nonce: [u8; 12],
        encrypted_delta: Vec<u8>,
    },
    GroupSnapshotReply {
        snapshot: Vec<u8>,
        latest_epoch_bundle: Option<EpochKeyBundle>,
    },
    InviteAccepted {
        group_id: GroupId,
        group_snapshot: Vec<u8>,
        epoch_bundle: EpochKeyBundle,
        add_member_capability: Box<SignedCapability>,
    },
    Error {
        message: String,
    },
}

/// `iroh` [`ProtocolHandler`] serving `/truongchat/sync/1`.
#[derive(Clone)]
pub struct SyncProtocolHandler {
    identity: LocalIdentity,
    state: Arc<StateStore>,
    app_version: String,
    events: broadcast::Sender<DaemonEvent>,
    cap_tx: Option<mpsc::UnboundedSender<(GroupId, SignedCapability)>>,
}

impl std::fmt::Debug for SyncProtocolHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncProtocolHandler")
            .field("peer_id", &self.identity.peer_id())
            .field("app_version", &self.app_version)
            .finish()
    }
}

impl SyncProtocolHandler {
    pub fn new(
        identity: LocalIdentity,
        state: Arc<StateStore>,
        app_version: String,
        events: broadcast::Sender<DaemonEvent>,
    ) -> Self {
        Self::new_with_cap_broadcaster(identity, state, app_version, events, None)
    }

    pub fn new_with_cap_broadcaster(
        identity: LocalIdentity,
        state: Arc<StateStore>,
        app_version: String,
        events: broadcast::Sender<DaemonEvent>,
        cap_tx: Option<mpsc::UnboundedSender<(GroupId, SignedCapability)>>,
    ) -> Self {
        Self {
            identity,
            state,
            app_version,
            events,
            cap_tx,
        }
    }

    async fn handle_request(&self, req: SyncRpcRequest, remote_peer: &PeerId) -> SyncRpcResponse {
        match req {
            SyncRpcRequest::VersionHandshake {
                protocol_version,
                peer_id,
                ..
            } => {
                if &peer_id != remote_peer {
                    return SyncRpcResponse::Error {
                        message: "unauthorized: handshake peer_id does not match authenticated remote peer".into(),
                    };
                }
                SyncRpcResponse::HandshakeAck {
                    protocol_version: PROTOCOL_VERSION,
                    peer_id: self.identity.peer_id(),
                    device_id: self.identity.device_id().clone(),
                    compatible: protocol_version == PROTOCOL_VERSION,
                }
            }
            SyncRpcRequest::DeltaSync {
                group_id,
                shard,
                requester_id,
                remote_version_vector,
            } => {
                if &requester_id != remote_peer {
                    return SyncRpcResponse::Error {
                        message:
                            "unauthorized: requester_id does not match authenticated remote peer"
                                .into(),
                    };
                }
                match self.handle_delta_sync(group_id, shard, remote_peer, remote_version_vector) {
                    Ok(resp) => resp,
                    Err(e) => SyncRpcResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
            SyncRpcRequest::GroupSnapshotSync {
                group_id,
                requester_id,
            } => {
                if &requester_id != remote_peer {
                    return SyncRpcResponse::Error {
                        message:
                            "unauthorized: requester_id does not match authenticated remote peer"
                                .into(),
                    };
                }
                match self.handle_group_snapshot(group_id, remote_peer) {
                    Ok(resp) => resp,
                    Err(e) => SyncRpcResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
            SyncRpcRequest::InviteJoin {
                ticket_encoded,
                joiner_peer_id,
                joiner_x25519_pubkey,
                profile,
            } => {
                if &joiner_peer_id != remote_peer {
                    return SyncRpcResponse::Error {
                        message:
                            "unauthorized: joiner_peer_id does not match authenticated remote peer"
                                .into(),
                    };
                }
                match self.handle_invite_join(
                    &ticket_encoded,
                    remote_peer.clone(),
                    joiner_x25519_pubkey,
                    profile,
                ) {
                    Ok(resp) => resp,
                    Err(e) => SyncRpcResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
        }
    }

    fn require_active_member(
        &self,
        group_id: &GroupId,
        remote_peer: &PeerId,
    ) -> Result<(), NetP2pError> {
        let doc = self
            .state
            .group_doc(group_id)?
            .ok_or_else(|| NetP2pError::Unauthorized("access denied".into()))?;
        let Some(member) = doc.get_member(remote_peer) else {
            return Err(NetP2pError::Unauthorized(
                "peer is not a group member".into(),
            ));
        };
        if member.revoked {
            return Err(NetP2pError::RevokedPeer(remote_peer.clone()));
        }
        Ok(())
    }

    fn handle_delta_sync(
        &self,
        group_id: GroupId,
        shard: ShardKey,
        remote_peer: &PeerId,
        remote_vv: Vec<u8>,
    ) -> Result<SyncRpcResponse, NetP2pError> {
        if shard.group_id != group_id {
            return Err(NetP2pError::Unauthorized("shard group_id mismatch".into()));
        }
        self.require_active_member(&group_id, remote_peer)?;
        let (epoch_id, epoch_key) = self
            .state
            .current_epoch_key(&group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("no epoch key for group {group_id}")))?;
        let delta = self.state.export_shard_delta_since(&shard, &remote_vv)?;
        let _ = self.state.db().upsert_known_peer(&KnownPeerRecord {
            group_id: group_id.clone(),
            peer_id: remote_peer.clone(),
            relay_url: None,
            direct_addrs: Vec::new(),
            last_seen_ms: now_ms(),
        });
        let sender_id = self.identity.peer_id();
        let (nonce, encrypted_delta) =
            encrypt_crdt_delta(&epoch_key, &group_id, epoch_id, &sender_id, &delta)?;
        Ok(SyncRpcResponse::DeltaSyncReply {
            epoch_id,
            sender_id,
            nonce,
            encrypted_delta,
        })
    }

    fn handle_group_snapshot(
        &self,
        group_id: GroupId,
        remote_peer: &PeerId,
    ) -> Result<SyncRpcResponse, NetP2pError> {
        self.require_active_member(&group_id, remote_peer)?;
        let doc = self
            .state
            .group_doc(&group_id)?
            .ok_or_else(|| NetP2pError::Unauthorized("access denied".into()))?;
        let latest_epoch_bundle = self.state.latest_epoch_key_bundle(&group_id)?.filter(|b| {
            b.group_id == group_id
                && b.epoch_id >= doc.current_epoch()
                && doc
                    .get_member(&b.issuer_peer_id)
                    .is_some_and(|m| !m.revoked && m.role.can_create_invite())
                && b.wrapped_keys
                    .iter()
                    .any(|w| &w.recipient_peer_id == remote_peer)
        });
        let _ = self.state.db().upsert_known_peer(&KnownPeerRecord {
            group_id,
            peer_id: remote_peer.clone(),
            relay_url: None,
            direct_addrs: Vec::new(),
            last_seen_ms: now_ms(),
        });
        Ok(SyncRpcResponse::GroupSnapshotReply {
            snapshot: doc.export_snapshot()?,
            latest_epoch_bundle,
        })
    }

    fn handle_invite_join(
        &self,
        ticket_encoded: &str,
        joiner_peer_id: PeerId,
        joiner_x25519_pubkey: X25519PublicKey,
        profile: UserProfile,
    ) -> Result<SyncRpcResponse, NetP2pError> {
        let ts = now_ms();
        let ticket = decode_and_verify_invite_ticket(ticket_encoded, ts)?;
        let doc = self
            .state
            .group_doc(&ticket.group_id)?
            .ok_or_else(|| NetP2pError::Unauthorized("invite rejected: unknown group".into()))?;

        // Verify the ticket signer is an active, non-revoked Owner or Admin of this group.
        let Some(inviter) = doc.get_member(&ticket.inviter_peer_id) else {
            return Err(NetP2pError::InviteRejected(
                "inviter is not a member of this group".into(),
            ));
        };
        if inviter.revoked {
            return Err(NetP2pError::InviteRejected(
                "inviter has been revoked".into(),
            ));
        }
        if !inviter.role.can_create_invite() {
            return Err(NetP2pError::InviteRejected(
                "inviter role is not authorized to invite members".into(),
            ));
        }

        // Verify the local responder is also authorized to admit members.
        let my_peer = self.identity.peer_id();
        let Some(responder) = doc.get_member(&my_peer) else {
            return Err(NetP2pError::InviteRejected(
                "responder is not a member of this group".into(),
            ));
        };
        if responder.revoked || !responder.role.can_create_invite() {
            return Err(NetP2pError::InviteRejected(
                "responder is not authorized to admit members".into(),
            ));
        }

        // Constant-time verification of the presented invite secret against issued ticket digests.
        if !self
            .state
            .verify_invite_secret(&ticket.group_id, &ticket.invite_secret, ts)?
        {
            return Err(NetP2pError::InviteRejected(
                "invalid or unknown invite secret".into(),
            ));
        }

        // Explicitly reject previously kicked/revoked members attempting to reuse a ticket.
        if doc.is_revoked(&joiner_peer_id) {
            return Err(NetP2pError::RevokedPeer(joiner_peer_id));
        }

        // Enforce MAX_GROUP_MEMBERS before signing the AddMember capability.
        let already_active = doc.get_member(&joiner_peer_id).is_some_and(|m| !m.revoked);
        if !already_active && doc.active_member_count() >= MAX_GROUP_MEMBERS {
            return Err(NetP2pError::InviteRejected(format!(
                "group member limit reached (max {MAX_GROUP_MEMBERS})"
            )));
        }

        let epoch_id = doc.current_epoch();
        let (_, epoch_key) = self
            .state
            .current_epoch_key(&ticket.group_id)?
            .ok_or_else(|| NetP2pError::NotFound("group epoch key".into()))?;

        // Validate joiner's X25519 key and build the bundle before mutating CRDT state.
        let mut recipients: Vec<_> = doc
            .list_active_members()
            .into_iter()
            .map(|m| (m.peer_id, m.x25519_pubkey))
            .collect();
        if !already_active {
            recipients.push((joiner_peer_id.clone(), joiner_x25519_pubkey.clone()));
        }
        let epoch_bundle = create_epoch_key_bundle(
            &self.identity,
            &ticket.group_id,
            epoch_id,
            &epoch_key,
            &recipients,
            ts,
        )?;

        let member = MemberRecord {
            peer_id: joiner_peer_id.clone(),
            x25519_pubkey: joiner_x25519_pubkey,
            role: MemberRole::Member,
            profile,
            joined_at_ms: ts,
            revoked: false,
            revoked_at_ms: None,
            devices: Vec::new(),
        };

        let cap = sign_capability(
            &self.identity,
            uuid::Uuid::now_v7().to_string(),
            ticket.group_id.clone(),
            epoch_id,
            ts,
            CapabilityMutation::AddMember {
                member: member.clone(),
            },
        )?;
        self.state.apply_capability(&cap)?;
        let _ = self.state.db().upsert_known_peer(&KnownPeerRecord {
            group_id: ticket.group_id.clone(),
            peer_id: joiner_peer_id,
            relay_url: None,
            direct_addrs: Vec::new(),
            last_seen_ms: ts,
        });

        let group_snapshot = doc.export_snapshot()?;

        let _ = self.events.send(DaemonEvent::MemberUpdated {
            group_id: ticket.group_id.clone(),
            member,
        });
        let _ = self
            .events
            .send(DaemonEvent::GroupUpdated(doc.group_summary()));
        if let Some(ref tx) = self.cap_tx {
            let _ = tx.send((ticket.group_id.clone(), cap.clone()));
        }

        Ok(SyncRpcResponse::InviteAccepted {
            group_id: ticket.group_id,
            group_snapshot,
            epoch_bundle,
            add_member_capability: Box::new(cap),
        })
    }
}

impl ProtocolHandler for SyncProtocolHandler {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote_peer = endpoint_id_to_peer_id(&connection.remote_id());
        let (mut send, mut recv) = tokio::time::timeout(SYNC_READ_TIMEOUT, connection.accept_bi())
            .await
            .map_err(|_| {
                AcceptError::from_err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "accept_bi timeout",
                ))
            })??;
        let raw = tokio::time::timeout(SYNC_READ_TIMEOUT, read_frame(&mut recv))
            .await
            .map_err(|_| {
                AcceptError::from_err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "read_frame timeout",
                ))
            })?
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e.to_string())))?;
        let req: SyncRpcRequest = postcard::from_bytes(&raw)
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e.to_string())))?;
        let resp = self.handle_request(req, &remote_peer).await;
        let out = postcard::to_allocvec(&resp)
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e.to_string())))?;
        write_frame(&mut send, &out)
            .await
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e.to_string())))?;
        let _ = send.finish();
        connection.closed().await;
        Ok(())
    }
}

/// Dials a peer on [`SYNC_ALPN`] and performs a protocol `VersionHandshake`.
pub async fn perform_version_handshake(
    endpoint: &Endpoint,
    remote_addr: EndpointAddr,
    local_identity: &LocalIdentity,
    app_version: &str,
) -> Result<(PeerId, DeviceId), NetP2pError> {
    let req = SyncRpcRequest::VersionHandshake {
        protocol_version: PROTOCOL_VERSION,
        peer_id: local_identity.peer_id(),
        device_id: local_identity.device_id().clone(),
        app_version: app_version.to_owned(),
    };
    let expected_remote_peer = endpoint_id_to_peer_id(&remote_addr.id);
    match rpc_call(endpoint, remote_addr, &req).await? {
        SyncRpcResponse::HandshakeAck {
            protocol_version,
            peer_id,
            device_id,
            compatible,
        } => {
            if !compatible || protocol_version != PROTOCOL_VERSION {
                return Err(NetP2pError::VersionSkew {
                    remote: protocol_version,
                    local: PROTOCOL_VERSION,
                });
            }
            if peer_id != expected_remote_peer {
                return Err(NetP2pError::Unauthorized(
                    "handshake response peer_id does not match authenticated remote peer".into(),
                ));
            }
            Ok((peer_id, device_id))
        }
        SyncRpcResponse::Error { message } => Err(NetP2pError::Transport(message)),
        other => Err(NetP2pError::Transport(format!(
            "unexpected handshake reply: {other:?}"
        ))),
    }
}

/// Fetches and merges the latest group CRDT snapshot (and any newer wrapped epoch key bundle
/// for this active member) from a remote peer on `/truongchat/sync/1`.
pub async fn sync_group_snapshot_with_peer(
    endpoint: &Endpoint,
    remote_addr: EndpointAddr,
    local_identity: &LocalIdentity,
    state: &StateStore,
    group_id: &GroupId,
) -> Result<GroupSummary, NetP2pError> {
    sync_group_snapshot_with_peer_inner(endpoint, remote_addr, local_identity, state, group_id)
        .await
        .map(|(summary, _)| summary)
}

/// Same as [`sync_group_snapshot_with_peer`], also returning `Some(new_epoch_id)` when a newer
/// epoch key bundle was verified, unwrapped, and persisted during catch-up.
pub(crate) async fn sync_group_snapshot_with_peer_inner(
    endpoint: &Endpoint,
    remote_addr: EndpointAddr,
    local_identity: &LocalIdentity,
    state: &StateStore,
    group_id: &GroupId,
) -> Result<(GroupSummary, Option<EpochId>), NetP2pError> {
    let req = SyncRpcRequest::GroupSnapshotSync {
        group_id: group_id.clone(),
        requester_id: local_identity.peer_id(),
    };
    match rpc_call(endpoint, remote_addr, &req).await? {
        SyncRpcResponse::GroupSnapshotReply {
            snapshot,
            latest_epoch_bundle,
        } => {
            let prior_epoch = state.current_epoch_key(group_id)?.map(|(e, _)| e);
            let summary = state.import_group_delta(group_id, &snapshot)?;
            let mut rotated_epoch = None;
            if let Some(bundle) = latest_epoch_bundle {
                if bundle.group_id != *group_id {
                    return Err(NetP2pError::Unauthorized(
                        "group snapshot epoch bundle group_id mismatch".into(),
                    ));
                }
                let min_allowed_epoch =
                    prior_epoch.map_or(summary.current_epoch, |p| p.max(summary.current_epoch));
                if bundle.epoch_id < min_allowed_epoch {
                    return Err(NetP2pError::Unauthorized(format!(
                        "rejected outdated epoch bundle {} (minimum allowed epoch {})",
                        bundle.epoch_id, min_allowed_epoch
                    )));
                }
                let already_have = state.epoch_key(group_id, bundle.epoch_id)?.is_some();
                if !already_have {
                    verify_epoch_key_bundle(&bundle)?;
                    state.accept_epoch_key_bundle(local_identity, &bundle)?;
                    if prior_epoch.is_none_or(|p| bundle.epoch_id > p) {
                        rotated_epoch = Some(bundle.epoch_id);
                    }
                }
            }
            Ok((summary, rotated_epoch))
        }
        SyncRpcResponse::Error { message } => Err(NetP2pError::Transport(message)),
        other => Err(NetP2pError::Transport(format!(
            "unexpected group snapshot reply: {other:?}"
        ))),
    }
}

/// Performs 1-RTT Loro CRDT anti-entropy `VersionVector` diff sync with a remote peer.
pub async fn sync_shard_with_peer(
    endpoint: &Endpoint,
    remote_addr: EndpointAddr,
    local_identity: &LocalIdentity,
    state: &StateStore,
    shard: ShardKey,
) -> Result<usize, NetP2pError> {
    sync_shard_with_peer_messages(endpoint, remote_addr, local_identity, state, shard)
        .await
        .map(|msgs| msgs.len())
}

/// Performs 1-RTT Loro CRDT anti-entropy `VersionVector` diff sync and returns the resulting
/// messages in the synchronized shard.
pub async fn sync_shard_with_peer_messages(
    endpoint: &Endpoint,
    remote_addr: EndpointAddr,
    local_identity: &LocalIdentity,
    state: &StateStore,
    shard: ShardKey,
) -> Result<Vec<ChatMessage>, NetP2pError> {
    let ours = state.export_shard_vv(&shard)?;
    let plain = fetch_shard(
        endpoint,
        remote_addr.clone(),
        local_identity,
        state,
        &shard,
        ours,
    )
    .await?;
    if let Ok(msgs) = state.apply_remote_shard_delta(&shard, &plain) {
        return Ok(msgs);
    }
    // One side archived this month, so its changes no longer fit: take the month whole instead.
    let full = fetch_shard(
        endpoint,
        remote_addr,
        local_identity,
        state,
        &shard,
        Vec::new(),
    )
    .await?;
    Ok(state.apply_full_shard(&shard, &full)?)
}

/// Asks a peer for everything in `shard` that `remote_version_vector` lacks, decrypted.
async fn fetch_shard(
    endpoint: &Endpoint,
    remote_addr: EndpointAddr,
    local_identity: &LocalIdentity,
    state: &StateStore,
    shard: &ShardKey,
    remote_version_vector: Vec<u8>,
) -> Result<Vec<u8>, NetP2pError> {
    let req = SyncRpcRequest::DeltaSync {
        group_id: shard.group_id.clone(),
        shard: shard.clone(),
        requester_id: local_identity.peer_id(),
        remote_version_vector,
    };
    let expected_remote_peer = endpoint_id_to_peer_id(&remote_addr.id);
    match rpc_call(endpoint, remote_addr, &req).await? {
        SyncRpcResponse::DeltaSyncReply {
            epoch_id,
            sender_id,
            nonce,
            encrypted_delta,
        } => {
            if sender_id != expected_remote_peer {
                return Err(NetP2pError::Unauthorized(
                    "delta sync sender_id does not match authenticated remote peer".into(),
                ));
            }
            if let Some(doc) = state.group_doc(&shard.group_id)?
                && epoch_id < doc.current_epoch()
            {
                return Err(NetP2pError::Unauthorized(format!(
                    "rejected delta from outdated epoch {epoch_id}"
                )));
            }
            let epoch_key = state
                .epoch_key(&shard.group_id, epoch_id)?
                .ok_or_else(|| NetP2pError::NotFound(format!("epoch key {epoch_id}")))?;
            let revoked = state.revoked_peers(&shard.group_id)?;
            Ok(truongchat_state_crdt::decrypt_crdt_delta(
                &epoch_key,
                &shard.group_id,
                epoch_id,
                &sender_id,
                &nonce,
                &encrypted_delta,
                &revoked,
            )?)
        }
        SyncRpcResponse::Error { message } => Err(NetP2pError::Transport(message)),
        other => Err(NetP2pError::Transport(format!(
            "unexpected delta sync reply: {other:?}"
        ))),
    }
}

/// Dials a bootstrap peer on [`SYNC_ALPN`] to redeem a signed [`truongchat_protocol::InviteTicket`].
pub async fn join_via_bootstrap_peer(
    endpoint: &Endpoint,
    bootstrap_addr: EndpointAddr,
    ticket_encoded: &str,
    local_identity: &LocalIdentity,
    profile: UserProfile,
) -> Result<(GroupId, Vec<u8>, EpochKeyBundle, SignedCapability), NetP2pError> {
    let req = SyncRpcRequest::InviteJoin {
        ticket_encoded: ticket_encoded.to_owned(),
        joiner_peer_id: local_identity.peer_id(),
        joiner_x25519_pubkey: local_identity.x25519_pubkey(),
        profile,
    };
    let expected_bootstrap_peer = endpoint_id_to_peer_id(&bootstrap_addr.id);
    match rpc_call(endpoint, bootstrap_addr, &req).await? {
        SyncRpcResponse::InviteAccepted {
            group_id,
            group_snapshot,
            epoch_bundle,
            add_member_capability,
        } => {
            if epoch_bundle.group_id != group_id || add_member_capability.group_id != group_id {
                return Err(NetP2pError::InviteRejected(
                    "invite response group_id mismatch".into(),
                ));
            }
            if epoch_bundle.issuer_peer_id != expected_bootstrap_peer
                || add_member_capability.issuer_peer_id != expected_bootstrap_peer
            {
                return Err(NetP2pError::InviteRejected(
                    "invite response issuer does not match authenticated bootstrap peer".into(),
                ));
            }
            verify_epoch_key_bundle(&epoch_bundle)?;
            verify_capability_signature(&add_member_capability)?;
            Ok((
                group_id,
                group_snapshot,
                epoch_bundle,
                *add_member_capability,
            ))
        }
        SyncRpcResponse::Error { message } => Err(NetP2pError::InviteRejected(message)),
        other => Err(NetP2pError::Transport(format!(
            "unexpected invite reply: {other:?}"
        ))),
    }
}

async fn rpc_call(
    endpoint: &Endpoint,
    remote_addr: EndpointAddr,
    request: &SyncRpcRequest,
) -> Result<SyncRpcResponse, NetP2pError> {
    let conn = endpoint
        .connect(remote_addr, SYNC_ALPN)
        .await
        .map_err(|e| NetP2pError::Transport(format!("connect failed: {e}")))?;
    let (mut send, mut recv) = conn
        .open_bi()
        .await
        .map_err(|e| NetP2pError::Transport(format!("open_bi failed: {e}")))?;
    let bytes = postcard::to_allocvec(request).map_err(|e| NetP2pError::Codec(e.to_string()))?;
    write_frame(&mut send, &bytes).await?;
    send.finish()
        .map_err(|e| NetP2pError::Transport(format!("finish failed: {e}")))?;
    let raw = read_frame(&mut recv).await?;
    let resp: SyncRpcResponse =
        postcard::from_bytes(&raw).map_err(|e| NetP2pError::Codec(e.to_string()))?;
    conn.close(0u32.into(), b"done");
    Ok(resp)
}

async fn write_frame(send: &mut SendStream, payload: &[u8]) -> Result<(), NetP2pError> {
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(NetP2pError::FrameTooLarge {
            size: payload.len(),
            max: MAX_IPC_FRAME_BYTES,
        });
    }
    let wire = encode_sync_payload(payload)?;
    if wire.len() > MAX_IPC_FRAME_BYTES {
        return Err(NetP2pError::FrameTooLarge {
            size: wire.len(),
            max: MAX_IPC_FRAME_BYTES,
        });
    }
    let len = (wire.len() as u32).to_be_bytes();
    send.write_all(&len)
        .await
        .map_err(|e| NetP2pError::Transport(format!("write len: {e}")))?;
    send.write_all(&wire)
        .await
        .map_err(|e| NetP2pError::Transport(format!("write body: {e}")))?;
    Ok(())
}

async fn read_frame(recv: &mut RecvStream) -> Result<Vec<u8>, NetP2pError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| NetP2pError::Transport(format!("read len: {e}")))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(NetP2pError::FrameTooLarge {
            size: len,
            max: MAX_IPC_FRAME_BYTES,
        });
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| NetP2pError::Transport(format!("read body: {e}")))?;
    decode_sync_payload(&buf)
}
