//! Custom `/truongchat/sync/1` direct QUIC RPC protocol for:
//! - `VersionHandshake` (detecting protocol version skew immediately)
//! - 1-RTT Loro CRDT anti-entropy `VersionVector` diff exchange
//! - Multi-peer `InviteTicket` onboarding (dialing any online bootstrap peer)
//! - Full group CRDT snapshot fetch

use std::sync::Arc;

use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::{Endpoint, EndpointAddr};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use truongchat_protocol::{
    CapabilityMutation, DaemonEvent, DeviceId, EpochId, EpochKeyBundle, GroupId,
    MAX_IPC_FRAME_BYTES, MemberRecord, MemberRole, PROTOCOL_VERSION, PeerId, ShardKey,
    SignedCapability, UserProfile, X25519PublicKey,
};
use truongchat_state_crdt::{
    LocalIdentity, StateStore, create_epoch_key_bundle, decode_and_verify_invite_ticket,
    encrypt_crdt_delta, now_ms, sign_capability,
};

use crate::NetP2pError;

/// ALPN identifier for TruongChat direct sync, version handshake, and invite onboarding streams.
pub const SYNC_ALPN: &[u8] = b"/truongchat/sync/1";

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
        Self {
            identity,
            state,
            app_version,
            events,
        }
    }

    async fn handle_request(&self, req: SyncRpcRequest) -> SyncRpcResponse {
        match req {
            SyncRpcRequest::VersionHandshake {
                protocol_version, ..
            } => SyncRpcResponse::HandshakeAck {
                protocol_version: PROTOCOL_VERSION,
                peer_id: self.identity.peer_id(),
                device_id: self.identity.device_id().clone(),
                compatible: protocol_version == PROTOCOL_VERSION,
            },
            SyncRpcRequest::DeltaSync {
                group_id,
                shard,
                requester_id,
                remote_version_vector,
            } => match self.handle_delta_sync(group_id, shard, requester_id, remote_version_vector)
            {
                Ok(resp) => resp,
                Err(e) => SyncRpcResponse::Error {
                    message: e.to_string(),
                },
            },
            SyncRpcRequest::GroupSnapshotSync {
                group_id,
                requester_id,
            } => match self.handle_group_snapshot(group_id, requester_id) {
                Ok(resp) => resp,
                Err(e) => SyncRpcResponse::Error {
                    message: e.to_string(),
                },
            },
            SyncRpcRequest::InviteJoin {
                ticket_encoded,
                joiner_peer_id,
                joiner_x25519_pubkey,
                profile,
            } => match self.handle_invite_join(
                &ticket_encoded,
                joiner_peer_id,
                joiner_x25519_pubkey,
                profile,
            ) {
                Ok(resp) => resp,
                Err(e) => SyncRpcResponse::Error {
                    message: e.to_string(),
                },
            },
        }
    }

    fn handle_delta_sync(
        &self,
        group_id: GroupId,
        shard: ShardKey,
        requester_id: PeerId,
        remote_vv: Vec<u8>,
    ) -> Result<SyncRpcResponse, NetP2pError> {
        let revoked = self.state.revoked_peers(&group_id)?;
        if revoked.contains(&requester_id) {
            return Err(NetP2pError::RevokedPeer(requester_id));
        }
        let (epoch_id, epoch_key) = self
            .state
            .current_epoch_key(&group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("no epoch key for group {group_id}")))?;
        let delta = self.state.export_shard_delta_since(&shard, &remote_vv)?;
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
        requester_id: PeerId,
    ) -> Result<SyncRpcResponse, NetP2pError> {
        let revoked = self.state.revoked_peers(&group_id)?;
        if revoked.contains(&requester_id) {
            return Err(NetP2pError::RevokedPeer(requester_id));
        }
        let doc = self
            .state
            .group_doc(&group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("group {group_id}")))?;
        Ok(SyncRpcResponse::GroupSnapshotReply {
            snapshot: doc.export_snapshot()?,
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
            .ok_or_else(|| NetP2pError::NotFound(format!("group {}", ticket.group_id)))?;
        let epoch_id = doc.current_epoch();
        let (_, epoch_key) = self
            .state
            .current_epoch_key(&ticket.group_id)?
            .ok_or_else(|| NetP2pError::NotFound("group epoch key".into()))?;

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

        let recipients: Vec<_> = doc
            .list_active_members()
            .into_iter()
            .map(|m| (m.peer_id, m.x25519_pubkey))
            .collect();
        let epoch_bundle = create_epoch_key_bundle(
            &self.identity,
            &ticket.group_id,
            epoch_id,
            &epoch_key,
            &recipients,
            ts,
        )?;
        let group_snapshot = doc.export_snapshot()?;

        let _ = self.events.send(DaemonEvent::MemberUpdated {
            group_id: ticket.group_id.clone(),
            member,
        });
        let _ = self
            .events
            .send(DaemonEvent::GroupUpdated(doc.group_summary()));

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
        let (mut send, mut recv) = connection.accept_bi().await?;
        let raw = read_frame(&mut recv)
            .await
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e.to_string())))?;
        let req: SyncRpcRequest = postcard::from_bytes(&raw)
            .map_err(|e| AcceptError::from_err(std::io::Error::other(e.to_string())))?;
        let resp = self.handle_request(req).await;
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
            Ok((peer_id, device_id))
        }
        SyncRpcResponse::Error { message } => Err(NetP2pError::Transport(message)),
        other => Err(NetP2pError::Transport(format!(
            "unexpected handshake reply: {other:?}"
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
    let remote_vv = state.export_shard_vv(&shard)?;
    let req = SyncRpcRequest::DeltaSync {
        group_id: shard.group_id.clone(),
        shard: shard.clone(),
        requester_id: local_identity.peer_id(),
        remote_version_vector: remote_vv,
    };
    match rpc_call(endpoint, remote_addr, &req).await? {
        SyncRpcResponse::DeltaSyncReply {
            epoch_id,
            sender_id,
            nonce,
            encrypted_delta,
        } => {
            let epoch_key = state
                .epoch_key(&shard.group_id, epoch_id)?
                .ok_or_else(|| NetP2pError::NotFound(format!("epoch key {epoch_id}")))?;
            let revoked = state.revoked_peers(&shard.group_id)?;
            let plain = truongchat_state_crdt::decrypt_crdt_delta(
                &epoch_key,
                &shard.group_id,
                epoch_id,
                &sender_id,
                &nonce,
                &encrypted_delta,
                &revoked,
            )?;
            let msgs = state.apply_remote_shard_delta(&shard, &plain)?;
            Ok(msgs.len())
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
    match rpc_call(endpoint, bootstrap_addr, &req).await? {
        SyncRpcResponse::InviteAccepted {
            group_id,
            group_snapshot,
            epoch_bundle,
            add_member_capability,
        } => Ok((
            group_id,
            group_snapshot,
            epoch_bundle,
            *add_member_capability,
        )),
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
    let len = (payload.len() as u32).to_be_bytes();
    send.write_all(&len)
        .await
        .map_err(|e| NetP2pError::Transport(format!("write len: {e}")))?;
    send.write_all(payload)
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
    Ok(buf)
}
