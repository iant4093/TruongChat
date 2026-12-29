//! `iroh-gossip` group mesh topic management, deterministic `TopicId`,
//! epoch-encrypted delta broadcasting with revoked-peer drop, and strictly in-memory
//! TTL-bounded ephemeral state (typing indicators, presence heartbeats, voice roster).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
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
    EpochKey, KnownPeerRecord, LocalIdentity, StateStore, decrypt_delta_frame,
    decrypt_gossip_envelope, encrypt_gossip_envelope, is_encrypted_gossip_envelope, now_ms,
    peek_gossip_envelope_epoch,
};

use crate::NetP2pError;

/// Default TTL for ephemeral typing indicators.
pub const TYPING_TTL: Duration = Duration::from_secs(6);
/// Default TTL for ephemeral peer presence heartbeats.
pub const PRESENCE_TTL: Duration = Duration::from_secs(45);
/// Default TTL for ephemeral voice roster entries.
pub const VOICE_ROSTER_TTL: Duration = Duration::from_secs(30);
/// How often a peer in a voice channel re-announces itself, so its entry outlives
/// [`VOICE_ROSTER_TTL`] for as long as the call lasts.
pub const VOICE_ROSTER_REFRESH: Duration = Duration::from_secs(10);
/// Maximum active typing entries retained per `(group_id, channel_id)`.
pub const MAX_TYPING_ENTRIES_PER_CHANNEL: usize = 32;
/// Maximum active presence entries retained per group.
pub const MAX_PRESENCE_ENTRIES_PER_GROUP: usize = 64;
/// Maximum voice roster entries retained per group.
pub const MAX_VOICE_ROSTER_ENTRIES_PER_GROUP: usize = 64;
/// Maximum distinct groups tracked across ephemeral caches and rate limiters.
pub const MAX_EPHEMERAL_GROUPS: usize = 64;
/// Sliding window duration for per-peer incoming ephemeral gossip rate limiting.
pub const EPHEMERAL_RATE_WINDOW: Duration = Duration::from_secs(1);
/// Maximum incoming ephemeral gossip frames accepted per `(group_id, peer_id)` per window.
pub const MAX_EPHEMERAL_BURST_PER_PEER: u32 = 20;
/// Maximum tracked `(group_id, peer_id)` rate-limit buckets.
const MAX_RATE_BUCKETS: usize = 1024;
/// Maximum seen `TCGE` envelope `(epoch_id, nonce)` pairs retained per group for replay rejection.
pub const MAX_SEEN_NONCES_PER_GROUP: usize = 2_048;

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
struct NonceReplayCache {
    order: VecDeque<(EpochId, [u8; 12])>,
    seen: BTreeSet<(EpochId, [u8; 12])>,
}

impl NonceReplayCache {
    /// Returns `true` if `(epoch_id, nonce)` has NOT been seen and records it;
    /// returns `false` if it is an exact replay.
    fn record_if_fresh(&mut self, epoch_id: EpochId, nonce: [u8; 12]) -> bool {
        let key = (epoch_id, nonce);
        if !self.seen.insert(key) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > MAX_SEEN_NONCES_PER_GROUP {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
        true
    }
}

/// Who is in voice per group, each entry with the time it expires unless its peer refreshes it.
type VoiceRosters = BTreeMap<GroupId, Vec<(VoiceRosterEntry, Instant)>>;

#[derive(Debug, Default)]
struct EphemeralInner {
    typing: BTreeMap<(GroupId, ChannelId, PeerId), (bool, Instant)>,
    presence: BTreeMap<(GroupId, PeerId), (UserStatus, Option<String>, Instant)>,
    voice: VoiceRosters,
    rate_limits: BTreeMap<(GroupId, PeerId), (Instant, u32)>,
    seen_nonces: BTreeMap<GroupId, NonceReplayCache>,
}

impl EphemeralCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a verified `TCGE` envelope `(epoch_id, nonce)` in a bounded per-group FIFO replay
    /// cache. Returns `true` if fresh, or `false` if this exact envelope was already processed.
    pub fn record_envelope_nonce_if_fresh(
        &self,
        group_id: &GroupId,
        epoch_id: EpochId,
        nonce: [u8; 12],
    ) -> bool {
        let mut inner = self.inner.lock();
        if !inner.seen_nonces.contains_key(group_id)
            && inner.seen_nonces.len() >= MAX_EPHEMERAL_GROUPS
            && let Some(evict) = inner.seen_nonces.keys().next().cloned()
        {
            inner.seen_nonces.remove(&evict);
        }
        inner
            .seen_nonces
            .entry(group_id.clone())
            .or_default()
            .record_if_fresh(epoch_id, nonce)
    }

    /// Lightweight per-peer sliding-window rate limiter for incoming ephemeral gossip bursts.
    /// Returns `true` if the frame is within quota, or `false` if the peer exceeded
    /// [`MAX_EPHEMERAL_BURST_PER_PEER`] inside [`EPHEMERAL_RATE_WINDOW`].
    pub fn allow_ephemeral_from(&self, group_id: &GroupId, peer_id: &PeerId) -> bool {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        if inner.rate_limits.len() >= MAX_RATE_BUCKETS {
            inner
                .rate_limits
                .retain(|_, (win_start, _)| now.duration_since(*win_start) < EPHEMERAL_RATE_WINDOW);
        }
        let key = (group_id.clone(), peer_id.clone());
        if let Some((win_start, count)) = inner.rate_limits.get_mut(&key) {
            if now.duration_since(*win_start) >= EPHEMERAL_RATE_WINDOW {
                *win_start = now;
                *count = 1;
                return true;
            }
            if *count >= MAX_EPHEMERAL_BURST_PER_PEER {
                return false;
            }
            *count += 1;
            return true;
        }
        if inner.rate_limits.len() >= MAX_RATE_BUCKETS
            && let Some(oldest_key) = inner
                .rate_limits
                .iter()
                .min_by_key(|(_, (win_start, _))| *win_start)
                .map(|(k, _)| k.clone())
        {
            inner.rate_limits.remove(&oldest_key);
        }
        inner.rate_limits.insert(key, (now, 1));
        true
    }

    pub fn record_typing(
        &self,
        group_id: GroupId,
        channel_id: ChannelId,
        peer_id: PeerId,
        is_typing: bool,
    ) {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.typing.retain(|_, (_, exp)| *exp > now);
        let key = (group_id, channel_id, peer_id);
        if is_typing {
            if !inner.typing.contains_key(&key) {
                let channel_count = inner
                    .typing
                    .keys()
                    .filter(|(g, c, _)| g == &key.0 && c == &key.1)
                    .count();
                if channel_count >= MAX_TYPING_ENTRIES_PER_CHANNEL
                    && let Some(evict) = inner
                        .typing
                        .iter()
                        .filter(|((g, c, _), _)| g == &key.0 && c == &key.1)
                        .min_by_key(|(_, (_, exp))| *exp)
                        .map(|(k, _)| k.clone())
                {
                    inner.typing.remove(&evict);
                }
                let global_cap = MAX_EPHEMERAL_GROUPS * MAX_TYPING_ENTRIES_PER_CHANNEL;
                if inner.typing.len() >= global_cap
                    && let Some(evict) = inner
                        .typing
                        .iter()
                        .min_by_key(|(_, (_, exp))| *exp)
                        .map(|(k, _)| k.clone())
                {
                    inner.typing.remove(&evict);
                }
            }
            inner.typing.insert(key, (true, now + TYPING_TTL));
        } else {
            inner.typing.remove(&key);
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
        let now = Instant::now();
        let mut inner = self.inner.lock();
        inner.presence.retain(|_, (_, _, exp)| *exp > now);
        let key = (group_id, peer_id);
        if !inner.presence.contains_key(&key) {
            let group_count = inner.presence.keys().filter(|(g, _)| g == &key.0).count();
            if group_count >= MAX_PRESENCE_ENTRIES_PER_GROUP
                && let Some(evict) = inner
                    .presence
                    .iter()
                    .filter(|((g, _), _)| g == &key.0)
                    .min_by_key(|(_, (_, _, exp))| *exp)
                    .map(|(k, _)| k.clone())
            {
                inner.presence.remove(&evict);
            }
            let global_cap = MAX_EPHEMERAL_GROUPS * MAX_PRESENCE_ENTRIES_PER_GROUP;
            if inner.presence.len() >= global_cap
                && let Some(evict) = inner
                    .presence
                    .iter()
                    .min_by_key(|(_, (_, _, exp))| *exp)
                    .map(|(k, _)| k.clone())
            {
                inner.presence.remove(&evict);
            }
        }
        inner
            .presence
            .insert(key, (status, status_text, now + PRESENCE_TTL));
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

    pub fn record_voice_roster(&self, group_id: GroupId, mut entries: Vec<VoiceRosterEntry>) {
        let now = Instant::now();
        entries.truncate(MAX_VOICE_ROSTER_ENTRIES_PER_GROUP);
        let mut inner = self.inner.lock();
        prune_voice(&mut inner.voice, now);
        if !inner.voice.contains_key(&group_id)
            && inner.voice.len() >= MAX_EPHEMERAL_GROUPS
            && let Some(evict) = inner
                .voice
                .iter()
                .min_by_key(|(_, entries)| entries.iter().map(|(_, exp)| *exp).max())
                .map(|(k, _)| k.clone())
        {
            inner.voice.remove(&evict);
        }
        let expires = now + VOICE_ROSTER_TTL;
        inner.voice.insert(
            group_id,
            entries.into_iter().map(|e| (e, expires)).collect(),
        );
    }

    /// Merges an authenticated sender's [`VoiceRosterEntry`] update into the group's ephemeral
    /// roster without clobbering other active peers.
    ///
    /// Returns the channel whose participants changed, or `None` when the update only refreshed an
    /// entry that was already known.
    pub fn merge_voice_roster_update(
        &self,
        group_id: GroupId,
        sender_peer_id: &PeerId,
        filtered_entries: Vec<VoiceRosterEntry>,
    ) -> Option<ChannelId> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        prune_voice(&mut inner.voice, now);

        let mut merged = inner.voice.get(&group_id).cloned().unwrap_or_default();
        let previous = merged
            .iter()
            .find(|(e, _)| &e.peer_id == sender_peer_id)
            .map(|(e, _)| e.clone());

        // Remove any stale entry for the sender (handles leave, mute/deafen/LIVE update, or channel switch).
        merged.retain(|(e, _)| &e.peer_id != sender_peer_id);

        // Defense-in-depth: a sender may only ever insert or update its own entry.
        let current = filtered_entries
            .into_iter()
            .rfind(|e| &e.peer_id == sender_peer_id);
        let affected_channel = if current == previous {
            None
        } else {
            current
                .as_ref()
                .or(previous.as_ref())
                .map(|e| e.channel_id.clone())
        };
        if let Some(entry) = current {
            merged.push((entry, now + VOICE_ROSTER_TTL));
        }
        let max_entries =
            truongchat_protocol::MAX_GROUP_MEMBERS.min(MAX_VOICE_ROSTER_ENTRIES_PER_GROUP);
        merged.truncate(max_entries);

        if merged.is_empty() {
            inner.voice.remove(&group_id);
        } else {
            if !inner.voice.contains_key(&group_id)
                && inner.voice.len() >= MAX_EPHEMERAL_GROUPS
                && let Some(evict) = inner
                    .voice
                    .iter()
                    .min_by_key(|(_, entries)| entries.iter().map(|(_, exp)| *exp).max())
                    .map(|(k, _)| k.clone())
            {
                inner.voice.remove(&evict);
            }
            inner.voice.insert(group_id, merged);
        }

        affected_channel
    }

    pub fn active_voice_roster(&self, group_id: &GroupId) -> Vec<VoiceRosterEntry> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        prune_voice(&mut inner.voice, now);
        inner
            .voice
            .get(group_id)
            .map(|entries| entries.iter().map(|(e, _)| e.clone()).collect())
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn typing_len(&self) -> usize {
        self.inner.lock().typing.len()
    }

    #[cfg(test)]
    fn presence_len(&self) -> usize {
        self.inner.lock().presence.len()
    }
}

/// Drops voice entries whose peer stopped refreshing them, then groups with nobody left.
fn prune_voice(voice: &mut VoiceRosters, now: Instant) {
    voice.retain(|_, entries| {
        entries.retain(|(_, exp)| *exp > now);
        !entries.is_empty()
    });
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
                    let peer_id = crate::node::endpoint_id_to_peer_id(&peer);
                    if state.is_active_member(&gid, &peer_id).unwrap_or(false) {
                        let _ = state.db().upsert_known_peer(&KnownPeerRecord {
                            group_id: gid.clone(),
                            peer_id,
                            relay_url: None,
                            direct_addrs: Vec::new(),
                            last_seen_ms: now_ms(),
                        });
                    }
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

    // Reject exact duplicate `TCGE` envelope replays (checked AFTER AEAD/signature/membership
    // verification so unauthenticated garbage can never poison the replay cache).
    let mut envelope_nonce = [0u8; 12];
    envelope_nonce.copy_from_slice(&payload[12..24]);
    if !ephemeral.record_envelope_nonce_if_fresh(group_id, verified_epoch, envelope_nonce) {
        return Err(NetP2pError::Unauthorized(
            "rejected replayed TCGE gossip envelope".into(),
        ));
    }

    // Record authenticated peer sighting without clobbering stored relay/direct addresses.
    let _ = state.db().upsert_known_peer(&KnownPeerRecord {
        group_id: group_id.clone(),
        peer_id: authenticated_sender.clone(),
        relay_url: None,
        direct_addrs: Vec::new(),
        last_seen_ms: now_ms(),
    });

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
            if !ephemeral.allow_ephemeral_from(frame_group, peer_id) {
                return Err(NetP2pError::Gossip(
                    "ephemeral typing burst rate limit exceeded".into(),
                ));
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
            if !ephemeral.allow_ephemeral_from(frame_group, peer_id) {
                return Err(NetP2pError::Gossip(
                    "ephemeral presence burst rate limit exceeded".into(),
                ));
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
            if !ephemeral.allow_ephemeral_from(frame_group, &authenticated_sender) {
                return Err(NetP2pError::Gossip(
                    "ephemeral voice roster burst rate limit exceeded".into(),
                ));
            }
            let filtered: Vec<VoiceRosterEntry> = entries
                .iter()
                .filter(|e| {
                    e.peer_id == authenticated_sender
                        && !revoked.contains(&e.peer_id)
                        && doc.get_member(&e.peer_id).is_some_and(|m| !m.revoked)
                })
                .cloned()
                .collect();
            let affected_channel = ephemeral.merge_voice_roster_update(
                frame_group.clone(),
                &authenticated_sender,
                filtered,
            );
            if let Some(channel_id) = affected_channel {
                let participants: Vec<VoiceRosterEntry> = ephemeral
                    .active_voice_roster(frame_group)
                    .into_iter()
                    .filter(|e| e.channel_id == channel_id)
                    .collect();
                let sharer = participants
                    .iter()
                    .find(|e| e.screen_sharing)
                    .map(|e| e.peer_id.clone());
                let _ = events.send(DaemonEvent::VoicePresenceChanged(VoicePresenceSnapshot {
                    group_id: frame_group.clone(),
                    channel_id,
                    participants,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_cache_bounds_typing_presence_and_voice_roster() {
        let cache = EphemeralCache::new();
        let gid = GroupId::new("grp-bound");
        let cid = ChannelId::new("ch-bound");

        // Flood typing indicators well past MAX_TYPING_ENTRIES_PER_CHANNEL.
        for i in 0..(MAX_TYPING_ENTRIES_PER_CHANNEL * 3) {
            cache.record_typing(gid.clone(), cid.clone(), PeerId(format!("peer-{i}")), true);
        }
        assert_eq!(cache.typing_len(), MAX_TYPING_ENTRIES_PER_CHANNEL);
        assert_eq!(
            cache.active_typers(&gid, &cid).len(),
            MAX_TYPING_ENTRIES_PER_CHANNEL
        );

        // Flood presence entries well past MAX_PRESENCE_ENTRIES_PER_GROUP.
        for i in 0..(MAX_PRESENCE_ENTRIES_PER_GROUP * 3) {
            cache.record_presence(
                gid.clone(),
                PeerId(format!("peer-{i}")),
                UserStatus::Online,
                None,
            );
        }
        assert_eq!(cache.presence_len(), MAX_PRESENCE_ENTRIES_PER_GROUP);
        assert_eq!(
            cache.active_presence(&gid).len(),
            MAX_PRESENCE_ENTRIES_PER_GROUP
        );

        // Oversized voice roster is truncated to MAX_VOICE_ROSTER_ENTRIES_PER_GROUP.
        let roster: Vec<VoiceRosterEntry> = (0..(MAX_VOICE_ROSTER_ENTRIES_PER_GROUP + 50))
            .map(|i| VoiceRosterEntry {
                peer_id: PeerId(format!("vpeer-{i}")),
                channel_id: cid.clone(),
                muted: false,
                deafened: false,
                speaking: false,
                screen_sharing: false,
                screen_fps: None,
                screen_resolution: None,
                joined_at_ms: i as u64,
            })
            .collect();
        cache.record_voice_roster(gid.clone(), roster);
        assert_eq!(
            cache.active_voice_roster(&gid).len(),
            MAX_VOICE_ROSTER_ENTRIES_PER_GROUP
        );
    }

    #[test]
    fn voice_entries_expire_one_by_one() {
        let now = Instant::now();
        let gid = GroupId::new("grp-voice-ttl");
        let mk = |peer: &str| VoiceRosterEntry {
            peer_id: PeerId(peer.into()),
            channel_id: ChannelId::new("ch-voice"),
            muted: false,
            deafened: false,
            speaking: false,
            screen_sharing: false,
            screen_fps: None,
            screen_resolution: None,
            joined_at_ms: 1,
        };
        let mut voice = VoiceRosters::new();
        voice.insert(
            gid.clone(),
            vec![
                (mk("peer-gone"), now + Duration::from_secs(5)),
                (mk("peer-here"), now + Duration::from_secs(25)),
            ],
        );
        prune_voice(&mut voice, now + Duration::from_secs(10));
        assert_eq!(voice[&gid].len(), 1, "a refresh must not keep others alive");
        assert_eq!(voice[&gid][0].0.peer_id, PeerId("peer-here".into()));
        prune_voice(&mut voice, now + Duration::from_secs(30));
        assert!(voice.is_empty());
    }

    #[test]
    fn ephemeral_cache_merge_voice_roster_blocks_spoofing_and_bounds_size() {
        let cache = EphemeralCache::new();
        let gid = GroupId::new("grp-voice-sec");
        let cid = ChannelId::new("ch-voice");
        let alice = PeerId("peer-alice".into());
        let mallory = PeerId("peer-mallory".into());
        let mk = |peer: PeerId, muted: bool| VoiceRosterEntry {
            peer_id: peer,
            channel_id: cid.clone(),
            muted,
            deafened: false,
            speaking: false,
            screen_sharing: false,
            screen_fps: None,
            screen_resolution: None,
            joined_at_ms: 1,
        };

        cache.merge_voice_roster_update(gid.clone(), &alice, vec![mk(alice.clone(), false)]);
        // Mallory attaches a spoofed Alice entry alongside her own entry.
        cache.merge_voice_roster_update(
            gid.clone(),
            &mallory,
            vec![mk(mallory.clone(), false), mk(alice.clone(), true)],
        );
        let roster = cache.active_voice_roster(&gid);
        assert_eq!(roster.len(), 2);
        assert!(
            roster.iter().any(|e| e.peer_id == alice && !e.muted),
            "spoofed entry must not overwrite Alice"
        );
        assert!(roster.iter().any(|e| e.peer_id == mallory));

        // Repeating the same entry only keeps it alive; a real change names the channel.
        assert_eq!(
            cache.merge_voice_roster_update(gid.clone(), &alice, vec![mk(alice.clone(), false)]),
            None
        );
        assert_eq!(
            cache.merge_voice_roster_update(gid.clone(), &alice, vec![mk(alice.clone(), true)]),
            Some(cid.clone())
        );
        assert_eq!(
            cache.merge_voice_roster_update(gid.clone(), &alice, Vec::new()),
            Some(cid.clone())
        );

        // Bound enforced at MAX_GROUP_MEMBERS even across many distinct senders.
        for i in 0..(truongchat_protocol::MAX_GROUP_MEMBERS + 5) {
            let p = PeerId(format!("member-{i}"));
            cache.merge_voice_roster_update(gid.clone(), &p, vec![mk(p.clone(), false)]);
        }
        assert!(cache.active_voice_roster(&gid).len() <= truongchat_protocol::MAX_GROUP_MEMBERS);
    }

    #[test]
    fn ephemeral_cache_rate_limits_per_peer_bursts_independently() {
        let cache = EphemeralCache::new();
        let gid = GroupId::new("grp-rl");
        let noisy = PeerId("peer-noisy".into());
        let quiet = PeerId("peer-quiet".into());

        for _ in 0..MAX_EPHEMERAL_BURST_PER_PEER {
            assert!(cache.allow_ephemeral_from(&gid, &noisy));
        }
        assert!(
            !cache.allow_ephemeral_from(&gid, &noisy),
            "burst above MAX_EPHEMERAL_BURST_PER_PEER must be throttled"
        );
        // Unrelated peer must NOT be affected by noisy peer's burst.
        assert!(cache.allow_ephemeral_from(&gid, &quiet));
    }

    #[test]
    fn gossip_replay_cache_rejects_duplicate_tcge_envelope_and_bounds_fifo() {
        let state_dir =
            std::env::temp_dir().join(format!("truongchat-r11-gossip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&state_dir).unwrap();
        let owner = LocalIdentity::generate(truongchat_protocol::DeviceId::generate());
        let state = StateStore::open(&state_dir, owner.peer_id()).unwrap();
        let profile = truongchat_protocol::UserProfile {
            display_name: "Owner".into(),
            status: UserStatus::Online,
            status_text: None,
            avatar_blob: None,
            banner_blob: None,
            group_nicknames: BTreeMap::new(),
        };
        let (group, channel, bundle) = state
            .create_group(&owner, "Replay Test".into(), None, profile)
            .unwrap();
        let gid = group.id;
        let cid = channel.id;
        let epoch = bundle.epoch_id;
        let epoch_key = state.epoch_key(&gid, epoch).unwrap().unwrap();

        let frame = GossipFrame::TypingIndicator {
            group_id: gid.clone(),
            channel_id: cid,
            peer_id: owner.peer_id(),
            is_typing: true,
            timestamp_ms: 1_765_000_000_100,
        };
        let captured = encrypt_gossip_envelope(&owner, &epoch_key, &gid, epoch, &frame).unwrap();

        let ephemeral = EphemeralCache::new();
        let (ev_tx, mut ev_rx) = broadcast::channel(8);

        // First delivery of a valid TCGE envelope succeeds and emits event.
        process_incoming_gossip_frame(&gid, &captured, &owner, &state, &ephemeral, &ev_tx)
            .expect("first delivery should succeed");
        assert!(ev_rx.try_recv().is_ok());

        // Replaying the exact same captured TCGE envelope must be rejected cleanly.
        let err =
            process_incoming_gossip_frame(&gid, &captured, &owner, &state, &ephemeral, &ev_tx)
                .expect_err("replayed TCGE envelope must be rejected");
        assert!(
            err.to_string().to_lowercase().contains("replay"),
            "expected replay rejection error, got: {err}"
        );
        assert!(
            ev_rx.try_recv().is_err(),
            "replay must not emit duplicate event"
        );

        // Fresh envelope (new nonce) for the same frame succeeds.
        let fresh = encrypt_gossip_envelope(&owner, &epoch_key, &gid, epoch, &frame).unwrap();
        process_incoming_gossip_frame(&gid, &fresh, &owner, &state, &ephemeral, &ev_tx)
            .expect("fresh nonce envelope should succeed");

        // Verify FIFO bound eviction works cleanly at MAX_SEEN_NONCES_PER_GROUP.
        let cache = EphemeralCache::new();
        let first_nonce = [0u8; 12];
        assert!(cache.record_envelope_nonce_if_fresh(&gid, EpochId(1), first_nonce));
        assert!(!cache.record_envelope_nonce_if_fresh(&gid, EpochId(1), first_nonce));
        for i in 1..=MAX_SEEN_NONCES_PER_GROUP {
            let mut n = [0u8; 12];
            n[..8].copy_from_slice(&(i as u64).to_le_bytes());
            assert!(cache.record_envelope_nonce_if_fresh(&gid, EpochId(1), n));
        }
        // `first_nonce` has now been evicted from the bounded FIFO window.
        assert!(cache.record_envelope_nonce_if_fresh(&gid, EpochId(1), first_nonce));

        // Forged/corrupt TCGE envelope must NOT poison the replay cache.
        let mut forged = encrypt_gossip_envelope(&owner, &epoch_key, &gid, epoch, &frame).unwrap();
        let mut forged_nonce = [0u8; 12];
        forged_nonce.copy_from_slice(&forged[12..24]);
        *forged.last_mut().unwrap() ^= 0xFF;
        assert!(
            process_incoming_gossip_frame(&gid, &forged, &owner, &state, &ephemeral, &ev_tx)
                .is_err()
        );
        assert!(
            ephemeral.record_envelope_nonce_if_fresh(&gid, epoch, forged_nonce),
            "forged envelope nonce must not have been recorded"
        );

        // Total tracked groups in replay cache must remain bounded by MAX_EPHEMERAL_GROUPS.
        for g in 0..(MAX_EPHEMERAL_GROUPS + 10) {
            let group = GroupId::new(format!("grp-bound-{g:03}"));
            assert!(cache.record_envelope_nonce_if_fresh(&group, EpochId(1), [1u8; 12]));
        }
        assert!(cache.inner.lock().seen_nonces.len() <= MAX_EPHEMERAL_GROUPS);

        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
