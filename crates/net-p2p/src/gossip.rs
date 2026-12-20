//! `iroh-gossip` group mesh topic management, deterministic `TopicId`,
//! epoch-encrypted delta broadcasting with revoked-peer drop, and strictly in-memory
//! TTL-bounded ephemeral state (typing indicators, presence heartbeats, voice roster).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_lite::StreamExt;
use iroh::EndpointId;
use iroh_gossip::{Event, Gossip, GossipSender, TopicId};
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use truongchat_protocol::{
    ChannelId, DaemonEvent, EpochId, GossipFrame, GroupId, PROTOCOL_VERSION, PeerId, UserStatus,
    VoicePresenceSnapshot, VoiceRosterEntry,
};
use truongchat_state_crdt::{
    EpochKey, LocalIdentity, StateStore, decrypt_delta_frame, decrypt_gossip_envelope,
    encrypt_gossip_envelope, is_encrypted_gossip_envelope, peek_gossip_envelope_epoch,
};

use crate::NetP2pError;

/// Default TTL for ephemeral typing indicators.
pub const TYPING_TTL: Duration = Duration::from_secs(6);
/// Default TTL for ephemeral peer presence heartbeats.
pub const PRESENCE_TTL: Duration = Duration::from_secs(45);
/// Default TTL for ephemeral voice roster entries.
pub const VOICE_ROSTER_TTL: Duration = Duration::from_secs(30);

/// Deterministic `iroh-gossip` [`TopicId`] derived from a [`GroupId`] via BLAKE3.
pub fn group_topic_id(group_id: &GroupId) -> TopicId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"truongchat-gossip-topic-v1\0");
    hasher.update(group_id.as_str().as_bytes());
    TopicId::from_bytes(*hasher.finalize().as_bytes())
}

/// Strictly ephemeral in-memory cache (typing, presence, voice roster).
///
/// Design lock: NONE of these states are ever persisted to Loro CRDT or SQLite.
#[derive(Debug, Default, Clone)]
pub struct EphemeralCache {
    inner: Arc<Mutex<EphemeralInner>>,
}

#[derive(Debug, Default)]
struct EphemeralInner {
    typing: BTreeMap<(GroupId, ChannelId, PeerId), (bool, Instant)>,
    presence: BTreeMap<(GroupId, PeerId), (UserStatus, Option<String>, Instant)>,
    voice: BTreeMap<GroupId, (Vec<VoiceRosterEntry>, Instant)>,
}

impl EphemeralCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_typing(
        &self,
        group_id: GroupId,
        channel_id: ChannelId,
        peer_id: PeerId,
        is_typing: bool,
    ) {
        let mut inner = self.inner.lock();
        if is_typing {
            inner.typing.insert(
                (group_id, channel_id, peer_id),
                (true, Instant::now() + TYPING_TTL),
            );
        } else {
            inner.typing.remove(&(group_id, channel_id, peer_id));
        }
    }

    pub fn active_typers(&self, group_id: &GroupId, channel_id: &ChannelId) -> Vec<PeerId> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.typing.retain(|_, (_, exp)| *exp > now);
        inner
            .typing
            .iter()
            .filter_map(|((g, c, p), (active, _))| {
                if *active && g == group_id && c == channel_id {
                    Some(p.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn record_presence(
        &self,
        group_id: GroupId,
        peer_id: PeerId,
        status: UserStatus,
        status_text: Option<String>,
    ) {
        self.inner.lock().presence.insert(
            (group_id, peer_id),
            (status, status_text, Instant::now() + PRESENCE_TTL),
        );
    }

    pub fn active_presence(&self, group_id: &GroupId) -> Vec<(PeerId, UserStatus, Option<String>)> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.presence.retain(|_, (_, _, exp)| *exp > now);
        inner
            .presence
            .iter()
            .filter_map(|((g, p), (status, text, _))| {
                if g == group_id {
                    Some((p.clone(), *status, text.clone()))
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn record_voice_roster(&self, group_id: GroupId, entries: Vec<VoiceRosterEntry>) {
        self.inner
            .lock()
            .voice
            .insert(group_id, (entries, Instant::now() + VOICE_ROSTER_TTL));
    }

    pub fn active_voice_roster(&self, group_id: &GroupId) -> Vec<VoiceRosterEntry> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.voice.retain(|_, (_, exp)| *exp > now);
        inner
            .voice
            .get(group_id)
            .map(|(entries, _)| entries.clone())
            .unwrap_or_default()
    }
}

/// Active gossip subscription handle for a single group.
pub struct GroupGossipHandle {
    pub group_id: GroupId,
    pub topic_id: TopicId,
    sender: GossipSender,
    recv_task: JoinHandle<()>,
}

impl GroupGossipHandle {
    /// Returns a cloned [`GossipSender`] so callers don't hold locks across `.await`.
    pub fn sender_clone(&self) -> GossipSender {
        self.sender.clone()
    }

    /// Broadcasts a serialized [`GossipFrame`] wrapped in an E2EE + Ed25519-signed `TCGE`
    /// envelope so outsiders joining the topic see zero plaintext metadata or activity.
    pub async fn broadcast_encrypted_frame(
        &self,
        identity: &LocalIdentity,
        epoch_id: EpochId,
        epoch_key: &EpochKey,
        frame: &GossipFrame,
    ) -> Result<(), NetP2pError> {
        let envelope =
            encrypt_gossip_envelope(identity, epoch_key, &self.group_id, epoch_id, frame)?;
        self.sender
            .broadcast(Bytes::from(envelope))
            .await
            .map_err(|e| NetP2pError::Gossip(format!("broadcast failed: {e}")))?;
        Ok(())
    }

    /// Broadcasts a serialized [`GossipFrame`] to all peers subscribed to this group topic.
    ///
    /// Prefer [`Self::broadcast_encrypted_frame`]; receivers strictly reject unencrypted frames.
    pub async fn broadcast_frame(&self, frame: &GossipFrame) -> Result<(), NetP2pError> {
        let bytes = postcard::to_allocvec(frame).map_err(|e| NetP2pError::Codec(e.to_string()))?;
        self.sender
            .broadcast(Bytes::from(bytes))
            .await
            .map_err(|e| NetP2pError::Gossip(format!("broadcast failed: {e}")))?;
        Ok(())
    }

    /// Joins additional bootstrap endpoints into an existing topic subscription.
    pub async fn join_peers(&self, peers: Vec<EndpointId>) -> Result<(), NetP2pError> {
        self.sender
            .join_peers(peers)
            .await
            .map_err(|e| NetP2pError::Gossip(format!("join_peers failed: {e}")))
    }

    /// Aborts the background receiver loop for this group topic.
    pub fn leave(self) {
        self.recv_task.abort();
    }
}

/// Joins a group's deterministic gossip topic and spawns a verified receiver task that:
/// - strictly requires `TCGE` AEAD-encrypted, Ed25519-signed envelopes (zero plaintext downgrade),
/// - rejects frames from non-members and revoked `PeerId`s,
/// - rejects outdated epochs after `KickAndRevoke` (except `EpochRotation` transition bundles),
/// - binds inner frame sender fields to the verified envelope signer (zero spoofing),
/// - keeps ephemeral frames strictly in [`EphemeralCache`], and
/// - emits [`DaemonEvent`] updates on `events`.
pub async fn join_group_topic(
    gossip: &Gossip,
    group_id: GroupId,
    bootstrap: Vec<EndpointId>,
    local_identity: LocalIdentity,
    state: Arc<StateStore>,
    ephemeral: EphemeralCache,
    events: broadcast::Sender<DaemonEvent>,
) -> Result<GroupGossipHandle, NetP2pError> {
    let topic_id = group_topic_id(&group_id);
    let topic = gossip
        .subscribe(topic_id, bootstrap)
        .await
        .map_err(|e| NetP2pError::Gossip(format!("subscribe failed: {e}")))?;
    let (sender, mut receiver) = topic.split();

    let gid = group_id.clone();
    let recv_task = tokio::spawn(async move {
        while let Some(item) = receiver.next().await {
            match item {
                Ok(Event::Received(msg)) => {
                    if let Err(err) = handle_incoming_frame(
                        &gid,
                        &msg.content,
                        &local_identity,
                        &state,
                        &ephemeral,
                        &events,
                    ) {
                        tracing::debug!(group = %gid, error = %err, "dropped gossip frame");
                    }
                }
                Ok(Event::NeighborUp(peer)) => {
                    tracing::debug!(group = %gid, neighbor = %peer, "gossip neighbor up");
                }
                Ok(Event::NeighborDown(peer)) => {
                    tracing::debug!(group = %gid, neighbor = %peer, "gossip neighbor down");
                }
                Ok(Event::Lagged) => {
                    tracing::warn!(group = %gid, "gossip receiver lagged");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(group = %gid, error = %err, "gossip stream error");
                    break;
                }
            }
        }
    });

    Ok(GroupGossipHandle {
        group_id,
        topic_id,
        sender,
        recv_task,
    })
}

/// Verifies, decrypts, and dispatches a single incoming `iroh-gossip` payload for `group_id`.
///
/// Enforces:
/// 1. Mandatory `TCGE` AEAD envelope (plaintext frames are rejected).
/// 2. Ed25519 signature verification over `(group_id, epoch_id, nonce, frame_bytes)`.
/// 3. Active, non-revoked group membership for the verified signer.
/// 4. Rejection of outdated epochs after `KickAndRevoke` (allowing `EpochRotation` transition
///    bundles issued by an active Owner/Admin to advance members to the next epoch).
/// 5. Exact binding between the authenticated signer and every frame's sender/issuer field.
pub fn process_incoming_gossip_frame(
    group_id: &GroupId,
    payload: &[u8],
    local_identity: &LocalIdentity,
    state: &StateStore,
    ephemeral: &EphemeralCache,
    events: &broadcast::Sender<DaemonEvent>,
) -> Result<(), NetP2pError> {
    handle_incoming_frame(group_id, payload, local_identity, state, ephemeral, events)
}

fn handle_incoming_frame(
    group_id: &GroupId,
    payload: &[u8],
    local_identity: &LocalIdentity,
    state: &StateStore,
    ephemeral: &EphemeralCache,
    events: &broadcast::Sender<DaemonEvent>,
) -> Result<(), NetP2pError> {
    if !is_encrypted_gossip_envelope(payload) {
        return Err(NetP2pError::Unauthorized(
            "rejected unencrypted gossip frame".into(),
        ));
    }
    let envelope_epoch = peek_gossip_envelope_epoch(payload)
        .ok_or_else(|| NetP2pError::Gossip("invalid TCGE gossip envelope header".into()))?;
    let epoch_key = state
        .epoch_key(group_id, envelope_epoch)?
        .ok_or_else(|| NetP2pError::NotFound(format!("unknown epoch {envelope_epoch}")))?;
    let revoked = state.revoked_peers(group_id)?;
    let (verified_epoch, authenticated_sender, frame) =
        decrypt_gossip_envelope(&epoch_key, group_id, payload, &revoked)?;

    let doc = state
        .group_doc(group_id)?
        .ok_or_else(|| NetP2pError::NotFound(format!("group {group_id}")))?;
    let Some(sender_member) = doc.get_member(&authenticated_sender) else {
        return Err(NetP2pError::Unauthorized(
            "gossip sender is not a group member".into(),
        ));
    };
    if sender_member.revoked {
        return Err(NetP2pError::RevokedPeer(authenticated_sender));
    }

    let current_epoch = doc.current_epoch();
    let is_epoch_rotation_transition = matches!(
        &frame,
        GossipFrame::EpochRotation { bundle }
            if &bundle.group_id == group_id
                && bundle.epoch_id >= current_epoch
                && bundle.issuer_peer_id == authenticated_sender
                && sender_member.role.can_create_invite()
    );
    if verified_epoch < current_epoch && !is_epoch_rotation_transition {
        return Err(NetP2pError::Unauthorized(format!(
            "rejected gossip frame from outdated epoch {verified_epoch} (current {current_epoch})"
        )));
    }

    match &frame {
        GossipFrame::VersionHandshake {
            protocol_version,
            peer_id,
            ..
        } => {
            if peer_id != &authenticated_sender {
                return Err(NetP2pError::Unauthorized(
                    "handshake peer_id does not match authenticated sender".into(),
                ));
            }
            if *protocol_version != PROTOCOL_VERSION {
                tracing::warn!(
                    peer = %peer_id,
                    remote_version = protocol_version,
                    local_version = PROTOCOL_VERSION,
                    "protocol version skew detected on gossip"
                );
                return Err(NetP2pError::VersionSkew {
                    remote: *protocol_version,
                    local: PROTOCOL_VERSION,
                });
            }
        }
        GossipFrame::EncryptedCrdtDelta {
            group_id: frame_group,
            epoch_id,
            sender_id,
            ..
        }
        | GossipFrame::SyncResponse {
            group_id: frame_group,
            epoch_id,
            sender_id,
            ..
        } => {
            if frame_group != group_id {
                return Err(NetP2pError::Gossip("group_id topic mismatch".into()));
            }
            if sender_id != &authenticated_sender {
                return Err(NetP2pError::Unauthorized(
                    "delta sender_id does not match authenticated envelope sender".into(),
                ));
            }
            if *epoch_id != verified_epoch {
                return Err(NetP2pError::Unauthorized(
                    "delta epoch_id does not match gossip envelope epoch".into(),
                ));
            }
            if revoked.contains(sender_id) {
                return Err(NetP2pError::RevokedPeer(sender_id.clone()));
            }
            let (shard, delta) = decrypt_delta_frame(&frame, &epoch_key, &revoked)?;
            let updated_msgs = state.apply_remote_shard_delta(&shard, &delta)?;
            for msg in updated_msgs {
                if msg.deleted {
                    let _ = events.send(DaemonEvent::MessageDeleted {
                        group_id: msg.group_id,
                        channel_id: msg.channel_id,
                        message_id: msg.id,
                    });
                } else if msg.edited_at_ms.is_some() {
                    let _ = events.send(DaemonEvent::MessageEdited(msg));
                } else {
                    let _ = events.send(DaemonEvent::MessageReceived(msg));
                }
            }
        }
        GossipFrame::CapabilityBroadcast { capability } => {
            if &capability.group_id != group_id {
                return Err(NetP2pError::Gossip("capability group_id mismatch".into()));
            }
            if capability.issuer_peer_id != authenticated_sender {
                return Err(NetP2pError::Unauthorized(
                    "capability issuer does not match authenticated envelope sender".into(),
                ));
            }
            if revoked.contains(&capability.issuer_peer_id) {
                return Err(NetP2pError::RevokedPeer(capability.issuer_peer_id.clone()));
            }
            if state.apply_capability(capability)?
                && let Some(doc) = state.group_doc(group_id)?
            {
                let _ = events.send(DaemonEvent::GroupUpdated(doc.group_summary()));
            }
        }
        GossipFrame::EpochRotation { bundle } => {
            if &bundle.group_id != group_id {
                return Err(NetP2pError::Gossip("epoch bundle group_id mismatch".into()));
            }
            if bundle.issuer_peer_id != authenticated_sender {
                return Err(NetP2pError::Unauthorized(
                    "epoch bundle issuer does not match authenticated envelope sender".into(),
                ));
            }
            if bundle.epoch_id < current_epoch {
                return Err(NetP2pError::Unauthorized(format!(
                    "rejected outdated epoch rotation bundle {}",
                    bundle.epoch_id
                )));
            }
            if revoked.contains(&bundle.issuer_peer_id) {
                return Err(NetP2pError::RevokedPeer(bundle.issuer_peer_id.clone()));
            }
            if !sender_member.role.can_create_invite() {
                return Err(NetP2pError::Unauthorized(
                    "sender role cannot issue epoch rotations".into(),
                ));
            }
            let _ = state.accept_epoch_key_bundle(local_identity, bundle)?;
            let _ = events.send(DaemonEvent::EpochRotated {
                group_id: bundle.group_id.clone(),
                epoch_id: bundle.epoch_id,
            });
        }
        GossipFrame::TypingIndicator {
            group_id: frame_group,
            channel_id,
            peer_id,
            is_typing,
            ..
        } => {
            if frame_group != group_id {
                return Err(NetP2pError::Gossip("typing group_id mismatch".into()));
            }
            if peer_id != &authenticated_sender {
                return Err(NetP2pError::Unauthorized(
                    "typing peer_id does not match authenticated envelope sender".into(),
                ));
            }
            if revoked.contains(peer_id) {
                return Err(NetP2pError::RevokedPeer(peer_id.clone()));
            }
            ephemeral.record_typing(
                frame_group.clone(),
                channel_id.clone(),
                peer_id.clone(),
                *is_typing,
            );
            let _ = events.send(DaemonEvent::TypingChanged {
                group_id: frame_group.clone(),
                channel_id: channel_id.clone(),
                peer_id: peer_id.clone(),
                is_typing: *is_typing,
            });
        }
        GossipFrame::PresenceHeartbeat {
            group_id: frame_group,
            peer_id,
            status,
            status_text,
            ..
        } => {
            if frame_group != group_id {
                return Err(NetP2pError::Gossip("presence group_id mismatch".into()));
            }
            if peer_id != &authenticated_sender {
                return Err(NetP2pError::Unauthorized(
                    "presence peer_id does not match authenticated envelope sender".into(),
                ));
            }
            if revoked.contains(peer_id) {
                return Err(NetP2pError::RevokedPeer(peer_id.clone()));
            }
            ephemeral.record_presence(
                frame_group.clone(),
                peer_id.clone(),
                *status,
                status_text.clone(),
            );
            let _ = events.send(DaemonEvent::PresenceChanged {
                group_id: frame_group.clone(),
                peer_id: peer_id.clone(),
                status: *status,
                status_text: status_text.clone(),
            });
        }
        GossipFrame::VoiceRosterUpdate {
            group_id: frame_group,
            entries,
            ..
        } => {
            if frame_group != group_id {
                return Err(NetP2pError::Gossip("voice roster group_id mismatch".into()));
            }
            let filtered: Vec<VoiceRosterEntry> = entries
                .iter()
                .filter(|e| {
                    !revoked.contains(&e.peer_id)
                        && doc.get_member(&e.peer_id).is_some_and(|m| !m.revoked)
                })
                .cloned()
                .collect();
            ephemeral.record_voice_roster(frame_group.clone(), filtered.clone());
            if let Some(first) = filtered.first() {
                let sharer = filtered
                    .iter()
                    .find(|e| e.screen_sharing)
                    .map(|e| e.peer_id.clone());
                let _ = events.send(DaemonEvent::VoicePresenceChanged(VoicePresenceSnapshot {
                    group_id: frame_group.clone(),
                    channel_id: first.channel_id.clone(),
                    participants: filtered,
                    active_screen_sharer: sharer,
                    loopback_ws_url: None,
                    loopback_ws_token: None,
                }));
            }
        }
        GossipFrame::SyncRequest {
            group_id: frame_group,
            requester_id,
            ..
        } => {
            if frame_group != group_id || requester_id != &authenticated_sender {
                return Err(NetP2pError::Unauthorized(
                    "sync request sender mismatch".into(),
                ));
            }
            // Direct 1-RTT sync requests are served on `/truongchat/sync/1`.
        }
    }

    Ok(())
}
