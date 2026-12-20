//! High-level `TruongP2pService` facade uniting `StateStore` (`state-crdt`) and `P2pNode` (`net-p2p`)
//! with clean async methods matching `truongchat_protocol::DaemonRequest` for daemon integration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::{EndpointAddr, EndpointId};
use parking_lot::Mutex;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use truongchat_media_transport::{
    IrohMediaConfig, IrohMediaTransport, MediaEpochCipher, PeerAccessControl,
};
use truongchat_protocol::{
    AttachmentMeta, BlobHash, CapabilityMutation, ChannelId, ChannelKind, ChannelMeta, ChatMessage,
    ConnectionHealth, CustomEmote, DaemonEvent, DaemonStatus, GossipFrame, GroupId, GroupSummary,
    IdentityRecoveryBundle, LinkPreview, LocalIdentitySummary, MemberRecord, MemberRole, MessageId,
    PROTOCOL_VERSION, PeerId, ReactionUpdate, SearchResult, ShardKey, UserProfile, UserStatus,
};
use truongchat_state_crdt::{
    EpochKey, LocalIdentity, StateStore, create_epoch_key_bundle, create_invite_ticket,
    decode_and_verify_invite_ticket, decrypt_blob_bytes, encrypt_delta_frame,
    encrypt_gossip_envelope, is_encrypted_blob, now_ms, peek_blob_epoch, sign_capability,
    year_month_from_timestamp_ms,
};

use crate::NetP2pError;
use crate::blobs::BlobTransferCallback;
use crate::gossip::{EphemeralCache, GroupGossipHandle, join_group_topic};
use crate::node::{
    P2pConfig, P2pNode, endpoint_addr_to_known_peer, known_peer_to_bootstrap_peer,
    known_peer_to_endpoint_addr, peer_id_to_endpoint_id,
};
use crate::sync::{
    join_via_bootstrap_peer, perform_version_handshake, sync_group_snapshot_with_peer_inner,
    sync_shard_with_peer_messages,
};

/// Default interval between background LRU blob quota GC and SQLite maintenance checkpoints.
pub const DEFAULT_GC_INTERVAL: Duration = Duration::from_secs(300);
/// Default per-group unpinned blob cache quota (1 GiB).
pub const DEFAULT_BLOB_QUOTA_BYTES_PER_GROUP: u64 = 1024 * 1024 * 1024;
/// Default maximum age for unpinned cached blobs before GC eviction (14 days).
pub const DEFAULT_BLOB_MAX_AGE_MS: u64 = 14 * 24 * 60 * 60 * 1000;

/// Configuration for automatic periodic LRU blob quota GC and SQLite WAL/FTS5 maintenance.
#[derive(Debug, Clone)]
pub struct MaintenanceConfig {
    /// Enable the background periodic GC and checkpoint task.
    pub enabled: bool,
    /// Interval between background maintenance sweeps.
    pub gc_interval: Duration,
    /// Maximum unpinned cached blob bytes allowed per group.
    pub max_blob_bytes_per_group: u64,
    /// Optional maximum age in milliseconds for unpinned cached blobs.
    pub max_blob_age_ms: Option<u64>,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            gc_interval: DEFAULT_GC_INTERVAL,
            max_blob_bytes_per_group: DEFAULT_BLOB_QUOTA_BYTES_PER_GROUP,
            max_blob_age_ms: Some(DEFAULT_BLOB_MAX_AGE_MS),
        }
    }
}

/// Unified P2P + CRDT + SQLite WAL/FTS5 service facade ready to plug into `truongchat-daemon`.
pub struct TruongP2pService {
    identity: LocalIdentity,
    profile: Mutex<UserProfile>,
    state: Arc<StateStore>,
    node: P2pNode,
    ephemeral: EphemeralCache,
    topics: Arc<Mutex<BTreeMap<GroupId, GroupGossipHandle>>>,
    events: broadcast::Sender<DaemonEvent>,
    started_at: Instant,
    maintenance: MaintenanceConfig,
    gc_shutdown: watch::Sender<bool>,
    gc_task: Mutex<Option<JoinHandle<()>>>,
    catchup_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    cap_broadcast_task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for TruongP2pService {
    fn drop(&mut self) {
        let _ = self.gc_shutdown.send(true);
        if let Some(handle) = self.gc_task.lock().take() {
            handle.abort();
        }
        if let Some(handle) = self.catchup_task.lock().take() {
            handle.abort();
        }
        if let Some(handle) = self.cap_broadcast_task.lock().take() {
            handle.abort();
        }
    }
}

impl TruongP2pService {
    /// Starts a persistent `TruongP2pService` backed by SQLite WAL/FTS5 and `iroh`,
    /// using default background blob GC and WAL/FTS5 maintenance settings.
    pub async fn start(
        identity: LocalIdentity,
        profile: UserProfile,
        state: Arc<StateStore>,
        config: P2pConfig,
    ) -> Result<Self, NetP2pError> {
        Self::start_with_maintenance(
            identity,
            profile,
            state,
            config,
            MaintenanceConfig::default(),
        )
        .await
    }

    /// Starts a persistent `TruongP2pService` with custom periodic blob GC and checkpoint settings.
    pub async fn start_with_maintenance(
        identity: LocalIdentity,
        profile: UserProfile,
        state: Arc<StateStore>,
        config: P2pConfig,
        maintenance: MaintenanceConfig,
    ) -> Result<Self, NetP2pError> {
        let (events, _) = broadcast::channel(512);
        let node = P2pNode::start(&identity, config, Arc::clone(&state), events.clone()).await?;
        Self::finish_start_with_node(identity, profile, state, node, events, maintenance).await
    }

    /// Starts a persistent `TruongP2pService` and an [`IrohMediaTransport`] sharing the exact
    /// same bound `iroh::Endpoint`, `MemoryLookup`, and `iroh::protocol::Router`
    /// (`/truongchat/media/1` alongside gossip, blobs, and `/truongchat/sync/1`).
    pub async fn start_with_shared_media(
        identity: LocalIdentity,
        profile: UserProfile,
        state: Arc<StateStore>,
        config: P2pConfig,
        media_config: IrohMediaConfig,
        access: Arc<PeerAccessControl>,
        cipher: Arc<MediaEpochCipher>,
    ) -> Result<(Self, IrohMediaTransport), NetP2pError> {
        Self::start_with_maintenance_and_shared_media(
            identity,
            profile,
            state,
            config,
            MaintenanceConfig::default(),
            media_config,
            access,
            cipher,
        )
        .await
    }

    /// Starts a persistent `TruongP2pService` with custom maintenance settings and a shared
    /// [`IrohMediaTransport`] registered on `/truongchat/media/1`.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_with_maintenance_and_shared_media(
        identity: LocalIdentity,
        profile: UserProfile,
        state: Arc<StateStore>,
        config: P2pConfig,
        maintenance: MaintenanceConfig,
        media_config: IrohMediaConfig,
        access: Arc<PeerAccessControl>,
        cipher: Arc<MediaEpochCipher>,
    ) -> Result<(Self, IrohMediaTransport), NetP2pError> {
        let (events, _) = broadcast::channel(512);
        let (node, media_transport) = P2pNode::start_with_shared_media(
            &identity,
            config,
            Arc::clone(&state),
            events.clone(),
            media_config,
            access,
            cipher,
        )
        .await?;
        let svc = Self::finish_start_with_node(identity, profile, state, node, events, maintenance)
            .await?;
        Ok((svc, media_transport))
    }

    async fn finish_start_with_node(
        identity: LocalIdentity,
        profile: UserProfile,
        state: Arc<StateStore>,
        node: P2pNode,
        events: broadcast::Sender<DaemonEvent>,
        maintenance: MaintenanceConfig,
    ) -> Result<Self, NetP2pError> {
        let (gc_shutdown, gc_rx) = watch::channel(false);
        let catchup_task: Arc<Mutex<Option<JoinHandle<()>>>> = Arc::new(Mutex::new(None));

        let gc_task = if maintenance.enabled && !maintenance.gc_interval.is_zero() {
            let task_state = Arc::clone(&state);
            let task_node = node.clone();
            let task_identity = identity.clone();
            let task_events = events.clone();
            let task_catchup = Arc::clone(&catchup_task);
            let task_cfg = maintenance.clone();
            Some(spawn_maintenance_task(
                task_state,
                task_node,
                task_identity,
                task_events,
                task_catchup,
                task_cfg,
                gc_rx,
            ))
        } else {
            None
        };

        let cap_rx = node.take_admitted_cap_rx();
        let svc = Self {
            identity,
            profile: Mutex::new(profile),
            state,
            node,
            ephemeral: EphemeralCache::new(),
            topics: Arc::new(Mutex::new(BTreeMap::new())),
            events,
            started_at: Instant::now(),
            maintenance,
            gc_shutdown,
            gc_task: Mutex::new(gc_task),
            catchup_task,
            cap_broadcast_task: Mutex::new(None),
        };
        if let Some(mut rx) = cap_rx {
            let task_identity = svc.identity.clone();
            let task_state = Arc::clone(&svc.state);
            let task_topics = Arc::clone(&svc.topics);
            let mut shutdown_rx = svc.gc_shutdown.subscribe();
            let handle = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        maybe_cap = rx.recv() => {
                            let Some((group_id, capability)) = maybe_cap else {
                                break;
                            };
                            let Ok(Some((epoch_id, epoch_key))) = task_state.current_epoch_key(&group_id) else {
                                continue;
                            };
                            let tx = task_topics.lock().get(&group_id).map(GroupGossipHandle::sender_clone);
                            if let Some(tx) = tx {
                                let frame = GossipFrame::CapabilityBroadcast { capability };
                                if let Ok(bytes) = encrypt_gossip_envelope(
                                    &task_identity,
                                    &epoch_key,
                                    &group_id,
                                    epoch_id,
                                    &frame,
                                ) {
                                    let _ = tx.broadcast(bytes::Bytes::from(bytes)).await;
                                }
                            }
                        }
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            });
            *svc.cap_broadcast_task.lock() = Some(handle);
        }

        // Re-subscribe to previously known groups immediately using persisted peer addresses,
        // then kick off non-blocking 1-RTT anti-entropy catch-up in the background.
        let persisted_groups = svc.state.list_groups()?;
        let mut catchup_targets: Vec<(GroupId, Vec<EndpointAddr>)> = Vec::new();
        for group in persisted_groups {
            let addrs = svc.load_known_peer_addrs(&group.id)?;
            let bootstrap_ids: Vec<EndpointId> = addrs.iter().map(|a| a.id).collect();
            if let Err(err) = svc.ensure_group_topic(&group.id, bootstrap_ids).await {
                tracing::warn!(group = %group.id, error = %err, "failed to rejoin group topic");
            }
            if !addrs.is_empty() {
                catchup_targets.push((group.id, addrs));
            }
        }
        if !catchup_targets.is_empty() {
            let node = svc.node.clone();
            let identity = svc.identity.clone();
            let state = Arc::clone(&svc.state);
            let events = svc.events.clone();
            let shutdown_rx = svc.gc_shutdown.subscribe();
            spawn_catchup_if_idle(
                &svc.catchup_task,
                node,
                identity,
                state,
                events,
                catchup_targets,
                shutdown_rx,
            );
        }
        Ok(svc)
    }

    /// Re-joins gossip topics for every persisted group using `known_peers` from SQLite and
    /// performs a 1-RTT anti-entropy `sync_group_and_active_shards` catch-up against online peers.
    /// Also notifies the `iroh` endpoint of potential network changes (sleep/wake, Wi-Fi switch).
    /// Returns the total number of messages fetched/synced across all groups.
    pub async fn reconnect_persisted_groups(&self) -> Result<usize, NetP2pError> {
        self.node.endpoint().network_change().await;
        let mut total_synced = 0usize;
        for group in self.state.list_groups()? {
            let addrs = self.load_known_peer_addrs(&group.id)?;
            let bootstrap_ids: Vec<EndpointId> = addrs.iter().map(|a| a.id).collect();
            if let Err(err) = self.ensure_group_topic(&group.id, bootstrap_ids).await {
                tracing::warn!(group = %group.id, error = %err, "failed to rejoin group topic");
            }
            for addr in addrs {
                match self.sync_group_and_active_shards(&group.id, addr).await {
                    Ok(count) => total_synced += count,
                    Err(err) => {
                        tracing::debug!(
                            group = %group.id,
                            error = %err,
                            "reconnect catch-up skipped unreachable peer"
                        );
                    }
                }
            }
        }
        Ok(total_synced)
    }

    /// Performs a group snapshot sync followed by 1-RTT delta anti-entropy catch-up on all
    /// locally known and active current-month shards against `peer_addr`.
    /// Returns the number of newly synced/updated messages.
    pub async fn sync_group_and_active_shards(
        &self,
        group_id: &GroupId,
        peer_addr: EndpointAddr,
    ) -> Result<usize, NetP2pError> {
        self.node.add_peer_addr(peer_addr.clone());
        sync_group_and_shards_with_peer(
            &self.node,
            &self.identity,
            &self.state,
            &self.events,
            group_id,
            peer_addr,
        )
        .await
    }

    /// Adds `addr` to `MemoryLookup` and persists it in SQLite `known_peers` for `group_id`.
    pub fn record_known_peer_addr(
        &self,
        group_id: &GroupId,
        addr: &EndpointAddr,
    ) -> Result<(), NetP2pError> {
        self.node.add_peer_addr(addr.clone());
        let record = endpoint_addr_to_known_peer(group_id.clone(), addr, now_ms());
        self.state.db().upsert_known_peer(&record)?;
        Ok(())
    }

    /// Looks up a known peer's reachable [`EndpointAddr`] for `group_id` from SQLite,
    /// falling back to an address-less [`EndpointAddr`] so `MemoryLookup` can resolve it.
    pub fn known_peer_addr(&self, group_id: &GroupId, peer_id: &PeerId) -> Option<EndpointAddr> {
        if let Ok(records) = self.state.db().list_known_peers(group_id)
            && let Some(rec) = records.into_iter().find(|r| &r.peer_id == peer_id)
            && let Some(addr) = known_peer_to_endpoint_addr(&rec)
        {
            self.node.add_peer_addr(addr.clone());
            return Some(addr);
        }
        peer_id_to_endpoint_id(peer_id).ok().map(EndpointAddr::new)
    }

    fn load_known_peer_addrs(&self, group_id: &GroupId) -> Result<Vec<EndpointAddr>, NetP2pError> {
        let my_peer = self.identity.peer_id();
        let revoked = self.state.revoked_peers(group_id).unwrap_or_default();
        let records = self.state.db().list_known_peers(group_id)?;
        let bootstrap_peers: Vec<_> = records
            .into_iter()
            .filter(|r| r.peer_id != my_peer && !revoked.contains(&r.peer_id))
            .map(|r| known_peer_to_bootstrap_peer(&r))
            .collect();
        if bootstrap_peers.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.node.add_bootstrap_peers(&bootstrap_peers))
    }

    /// Executes one per-group LRU blob quota GC sweep followed by a SQLite WAL/FTS5 maintenance
    /// checkpoint, refreshes `iroh` network paths (sleep/wake & Wi-Fi switch recovery), and
    /// schedules non-blocking anti-entropy catch-up when persisted groups have known remote peers.
    /// Returns the total number of evicted blobs.
    pub async fn run_maintenance_cycle(&self) -> Result<usize, NetP2pError> {
        let evicted =
            run_maintenance_sweep(&self.state, self.node.blobs(), &self.maintenance).await?;
        self.node.endpoint().network_change().await;
        let targets = load_all_catchup_targets(&self.state, &self.node, &self.identity);
        if !targets.is_empty() {
            let shutdown_rx = self.gc_shutdown.subscribe();
            spawn_catchup_if_idle(
                &self.catchup_task,
                self.node.clone(),
                self.identity.clone(),
                Arc::clone(&self.state),
                self.events.clone(),
                targets,
                shutdown_rx,
            );
        }
        Ok(evicted)
    }

    pub fn node(&self) -> &P2pNode {
        &self.node
    }

    pub fn state(&self) -> &Arc<StateStore> {
        &self.state
    }

    pub fn ephemeral(&self) -> &EphemeralCache {
        &self.ephemeral
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events.subscribe()
    }

    pub fn status(&self) -> DaemonStatus {
        let relay_url = self
            .node
            .endpoint_addr()
            .relay_urls()
            .next()
            .map(ToString::to_string);
        let active_groups = self.topics.lock().len() as u32;
        let health = if relay_url.is_some() {
            ConnectionHealth::Relayed
        } else {
            ConnectionHealth::DirectMesh
        };
        DaemonStatus {
            running: true,
            protocol_version: PROTOCOL_VERSION,
            peer_id: self.identity.peer_id(),
            device_id: self.identity.device_id().clone(),
            health,
            connected_peers: 0,
            active_groups,
            uptime_secs: self.started_at.elapsed().as_secs(),
            relay_url,
        }
    }

    pub fn identity_summary(&self) -> LocalIdentitySummary {
        LocalIdentitySummary {
            peer_id: self.identity.peer_id(),
            device_id: self.identity.device_id().clone(),
            x25519_pubkey: self.identity.x25519_pubkey(),
            profile: self.profile.lock().clone(),
            devices: Vec::new(),
        }
    }

    pub fn update_profile(&self, profile: UserProfile) {
        *self.profile.lock() = profile;
    }

    pub fn export_recovery_bundle(
        &self,
        passphrase: &str,
    ) -> Result<IdentityRecoveryBundle, NetP2pError> {
        Ok(self.identity.export_recovery_bundle(passphrase, now_ms())?)
    }

    pub fn list_groups(&self) -> Result<Vec<GroupSummary>, NetP2pError> {
        Ok(self.state.list_groups()?)
    }

    pub async fn create_group(
        &self,
        name: String,
        description: Option<String>,
    ) -> Result<GroupSummary, NetP2pError> {
        let profile = self.profile.lock().clone();
        let (summary, default_channel, _bundle) =
            self.state
                .create_group(&self.identity, name, description, profile)?;
        self.ensure_group_topic(&summary.id, Vec::new()).await?;
        let _ = self.events.send(DaemonEvent::GroupUpdated(summary.clone()));
        let _ = self
            .events
            .send(DaemonEvent::ChannelUpdated(default_channel));
        Ok(summary)
    }

    pub fn create_invite_ticket(
        &self,
        group_id: &GroupId,
        ttl_secs: u64,
    ) -> Result<(String, u64), NetP2pError> {
        let doc = self
            .state
            .group_doc(group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("group {group_id}")))?;
        let summary = doc.group_summary();
        let expires_at_ms = now_ms().saturating_add(ttl_secs.saturating_mul(1000));
        let ticket = create_invite_ticket(
            &self.identity,
            group_id.clone(),
            summary.name,
            expires_at_ms,
            vec![self.node.local_bootstrap_peer()],
        )?;
        self.state
            .register_invite_secret(group_id, &ticket.invite_secret, expires_at_ms)?;
        Ok((ticket.encode_ticket()?, expires_at_ms))
    }

    /// Redeems a signed multi-peer `truongchat://invite/...` ticket by dialing any online
    /// bootstrap peer embedded in the ticket.
    pub async fn join_group_by_ticket(
        &self,
        ticket_encoded: &str,
    ) -> Result<GroupSummary, NetP2pError> {
        let ticket = decode_and_verify_invite_ticket(ticket_encoded, now_ms())?;
        let addrs = self.node.add_bootstrap_peers(&ticket.bootstrap_peers);
        if addrs.is_empty() {
            return Err(NetP2pError::InviteRejected(
                "invite ticket contains no valid bootstrap peers".into(),
            ));
        }

        let profile = self.profile.lock().clone();
        let mut last_err = None;
        let mut joined = None;
        for addr in &addrs {
            match join_via_bootstrap_peer(
                self.node.endpoint(),
                addr.clone(),
                ticket_encoded,
                &self.identity,
                profile.clone(),
            )
            .await
            {
                Ok(res) => {
                    joined = Some(res);
                    break;
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        let (group_id, group_snapshot, epoch_bundle, _cap) = joined.ok_or_else(|| {
            last_err.unwrap_or_else(|| {
                NetP2pError::InviteRejected("all bootstrap peers unreachable".into())
            })
        })?;

        let summary = self.state.import_group_delta(&group_id, &group_snapshot)?;
        if group_id != ticket.group_id {
            return Err(NetP2pError::InviteRejected(
                "imported snapshot group_id does not match invite ticket".into(),
            ));
        }
        if let Some(doc) = self.state.group_doc(&group_id)? {
            let inviter_ok = doc
                .get_member(&ticket.inviter_peer_id)
                .is_some_and(|m| !m.revoked && m.role.can_create_invite());
            if !inviter_ok {
                return Err(NetP2pError::InviteRejected(
                    "invite signer is not an active Owner or Admin in group state".into(),
                ));
            }
        }
        self.state
            .accept_epoch_key_bundle(&self.identity, &epoch_bundle)?;
        // Persist bootstrap peer endpoint addresses so restarts rejoin gossip and catch up automatically.
        let ts = now_ms();
        for addr in &addrs {
            let record = endpoint_addr_to_known_peer(group_id.clone(), addr, ts);
            let _ = self.state.db().upsert_known_peer(&record);
        }
        let bootstrap_ids = addrs.iter().map(|a| a.id).collect();
        self.ensure_group_topic(&group_id, bootstrap_ids).await?;
        let _ = self.events.send(DaemonEvent::GroupUpdated(summary.clone()));
        Ok(summary)
    }

    pub async fn leave_group(&self, group_id: &GroupId) -> Result<(), NetP2pError> {
        if let Some(handle) = self.topics.lock().remove(group_id) {
            handle.leave();
        }
        let purged_blobs = self.state.purge_group(group_id)?;
        for hash in &purged_blobs {
            self.node.blobs().remove_blob_tag(hash).await;
        }
        let _ = self.events.send(DaemonEvent::GroupRemoved {
            group_id: group_id.clone(),
        });
        Ok(())
    }

    pub fn list_channels(&self, group_id: &GroupId) -> Result<Vec<ChannelMeta>, NetP2pError> {
        Ok(self.state.list_channels(group_id)?)
    }

    pub async fn create_channel(
        &self,
        group_id: &GroupId,
        name: String,
        kind: ChannelKind,
        topic: Option<String>,
    ) -> Result<ChannelMeta, NetP2pError> {
        let doc = self
            .state
            .group_doc(group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("group {group_id}")))?;
        let position = doc.list_channels().len() as u32;
        let ts = now_ms();
        let channel = ChannelMeta {
            id: ChannelId::generate(),
            group_id: group_id.clone(),
            name,
            topic,
            kind,
            position,
            created_at_ms: ts,
            archived: false,
        };
        let cap = sign_capability(
            &self.identity,
            uuid::Uuid::now_v7().to_string(),
            group_id.clone(),
            doc.current_epoch(),
            ts,
            CapabilityMutation::CreateChannel {
                channel: channel.clone(),
            },
        )?;
        self.state.apply_capability(&cap)?;
        self.broadcast_frame(
            group_id,
            &GossipFrame::CapabilityBroadcast { capability: cap },
        )
        .await;
        let _ = self
            .events
            .send(DaemonEvent::ChannelUpdated(channel.clone()));
        Ok(channel)
    }

    pub async fn delete_channel(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
    ) -> Result<(), NetP2pError> {
        let doc = self
            .state
            .group_doc(group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("group {group_id}")))?;
        let cap = sign_capability(
            &self.identity,
            uuid::Uuid::now_v7().to_string(),
            group_id.clone(),
            doc.current_epoch(),
            now_ms(),
            CapabilityMutation::DeleteChannel {
                channel_id: channel_id.clone(),
            },
        )?;
        self.state.apply_capability(&cap)?;
        self.broadcast_frame(
            group_id,
            &GossipFrame::CapabilityBroadcast { capability: cap },
        )
        .await;
        let _ = self.events.send(DaemonEvent::ChannelRemoved {
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
        });
        Ok(())
    }

    pub fn list_members(&self, group_id: &GroupId) -> Result<Vec<MemberRecord>, NetP2pError> {
        Ok(self.state.list_members(group_id)?)
    }

    pub async fn set_member_role(
        &self,
        group_id: &GroupId,
        target_peer: PeerId,
        role: MemberRole,
    ) -> Result<(), NetP2pError> {
        let doc = self
            .state
            .group_doc(group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("group {group_id}")))?;
        let cap = sign_capability(
            &self.identity,
            uuid::Uuid::now_v7().to_string(),
            group_id.clone(),
            doc.current_epoch(),
            now_ms(),
            CapabilityMutation::SetRole {
                target_peer: target_peer.clone(),
                role,
            },
        )?;
        self.state.apply_capability(&cap)?;
        self.broadcast_frame(
            group_id,
            &GossipFrame::CapabilityBroadcast { capability: cap },
        )
        .await;
        if let Some(member) = doc.get_member(&target_peer) {
            let _ = self.events.send(DaemonEvent::MemberUpdated {
                group_id: group_id.clone(),
                member,
            });
        }
        Ok(())
    }

    /// Kicks and revokes `target_peer`, immediately rotating the group epoch key to `epoch + 1`.
    pub async fn kick_member(
        &self,
        group_id: &GroupId,
        target_peer: PeerId,
        reason: Option<String>,
    ) -> Result<(), NetP2pError> {
        let doc = self
            .state
            .group_doc(group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("group {group_id}")))?;
        let current_epoch = doc.current_epoch();
        let next_epoch = current_epoch.next();
        let ts = now_ms();

        let cap = sign_capability(
            &self.identity,
            uuid::Uuid::now_v7().to_string(),
            group_id.clone(),
            current_epoch,
            ts,
            CapabilityMutation::KickAndRevoke {
                target_peer: target_peer.clone(),
                next_epoch,
                reason,
            },
        )?;
        self.state.apply_capability(&cap)?;

        let prev_epoch_key = self.state.epoch_key(group_id, current_epoch)?;

        let new_key = EpochKey::generate();
        let recipients: Vec<_> = doc
            .list_active_members()
            .into_iter()
            .map(|m| (m.peer_id, m.x25519_pubkey))
            .collect();
        let bundle = create_epoch_key_bundle(
            &self.identity,
            group_id,
            next_epoch,
            &new_key,
            &recipients,
            ts,
        )?;
        self.state.store_epoch_key(group_id, next_epoch, &new_key)?;
        self.state.store_epoch_key_bundle(&bundle)?;

        // Wrap both the KickAndRevoke capability and EpochRotation bundle inside `current_epoch`'s
        // TCGE envelope so outsiders see zero metadata while remaining members transition cleanly
        // to `next_epoch` (and the kicked peer cannot unwrap `bundle` because they are excluded).
        if let Some(prev_key) = &prev_epoch_key {
            self.broadcast_frame_in_epoch(
                group_id,
                current_epoch,
                prev_key,
                &GossipFrame::CapabilityBroadcast { capability: cap },
            )
            .await;
            self.broadcast_frame_in_epoch(
                group_id,
                current_epoch,
                prev_key,
                &GossipFrame::EpochRotation { bundle },
            )
            .await;
        } else {
            self.broadcast_frame(
                group_id,
                &GossipFrame::CapabilityBroadcast { capability: cap },
            )
            .await;
            self.broadcast_frame(group_id, &GossipFrame::EpochRotation { bundle })
                .await;
        }

        let _ = self.events.send(DaemonEvent::EpochRotated {
            group_id: group_id.clone(),
            epoch_id: next_epoch,
        });
        Ok(())
    }

    pub fn get_messages(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        before_timestamp_ms: Option<u64>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), NetP2pError> {
        Ok(self
            .state
            .get_messages(group_id, channel_id, before_timestamp_ms, limit)?)
    }

    pub async fn send_message(
        &self,
        group_id: GroupId,
        channel_id: ChannelId,
        content: String,
        reply_to: Option<MessageId>,
        attachments: Vec<AttachmentMeta>,
        link_preview: Option<LinkPreview>,
    ) -> Result<ChatMessage, NetP2pError> {
        let msg = ChatMessage {
            id: MessageId::generate(),
            group_id: group_id.clone(),
            channel_id,
            author_id: self.identity.peer_id(),
            timestamp_ms: now_ms(),
            content,
            edited_at_ms: None,
            deleted: false,
            reply_to,
            attachments,
            link_preview,
            reactions: Vec::new(),
            pinned: false,
        };
        let (shard, delta) = self.state.record_message(&msg)?;
        self.broadcast_encrypted_delta(&group_id, shard, &delta)
            .await?;
        let _ = self.events.send(DaemonEvent::MessageReceived(msg.clone()));
        Ok(msg)
    }

    pub async fn edit_message(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        message_id: &MessageId,
        new_content: &str,
    ) -> Result<ChatMessage, NetP2pError> {
        let (shard, delta, updated) =
            self.state
                .edit_message(group_id, channel_id, message_id, new_content, now_ms())?;
        self.broadcast_encrypted_delta(group_id, shard, &delta)
            .await?;
        let _ = self
            .events
            .send(DaemonEvent::MessageEdited(updated.clone()));
        Ok(updated)
    }

    pub async fn delete_message(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        message_id: &MessageId,
    ) -> Result<(), NetP2pError> {
        let (shard, delta) = self
            .state
            .delete_message(group_id, channel_id, message_id)?;
        self.broadcast_encrypted_delta(group_id, shard, &delta)
            .await?;
        let _ = self.events.send(DaemonEvent::MessageDeleted {
            group_id: group_id.clone(),
            channel_id: channel_id.clone(),
            message_id: message_id.clone(),
        });
        Ok(())
    }

    pub async fn toggle_reaction(
        &self,
        group_id: GroupId,
        channel_id: ChannelId,
        message_id: MessageId,
        emoji: String,
        emote_id: Option<String>,
    ) -> Result<ReactionUpdate, NetP2pError> {
        let my_peer = self.identity.peer_id();
        let already_reacted = self.state.db().get_message(&message_id)?.is_some_and(|m| {
            m.reactions
                .iter()
                .any(|r| r.emoji == emoji && r.reactors.contains(&my_peer))
        });
        let update = ReactionUpdate {
            group_id: group_id.clone(),
            channel_id,
            message_id,
            emoji,
            emote_id,
            reactor_id: my_peer,
            added: !already_reacted,
            timestamp_ms: now_ms(),
        };
        let (shard, delta) = self.state.set_reaction(&update)?;
        self.broadcast_encrypted_delta(&group_id, shard, &delta)
            .await?;
        let _ = self
            .events
            .send(DaemonEvent::ReactionChanged(update.clone()));
        Ok(update)
    }

    pub async fn set_pinned_message(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        message_id: &MessageId,
        pinned: bool,
    ) -> Result<(), NetP2pError> {
        let (shard, delta) = self
            .state
            .set_pinned(group_id, channel_id, message_id, pinned)?;
        self.broadcast_encrypted_delta(group_id, shard, &delta)
            .await?;
        Ok(())
    }

    pub async fn send_typing(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        is_typing: bool,
    ) -> Result<(), NetP2pError> {
        let peer_id = self.identity.peer_id();
        self.ephemeral.record_typing(
            group_id.clone(),
            channel_id.clone(),
            peer_id.clone(),
            is_typing,
        );
        self.broadcast_frame(
            group_id,
            &GossipFrame::TypingIndicator {
                group_id: group_id.clone(),
                channel_id: channel_id.clone(),
                peer_id,
                is_typing,
                timestamp_ms: now_ms(),
            },
        )
        .await;
        Ok(())
    }

    /// Broadcasts an epoch-encrypted `GossipFrame::VoiceRosterUpdate` to `group_id`.
    ///
    /// Pass `vec![local_entry]` on join/mute/deafen/screen-share updates, or `Vec::new()` when
    /// leaving voice so remote peers immediately remove this node from their roster.
    pub async fn send_voice_roster(
        &self,
        group_id: &GroupId,
        entries: Vec<truongchat_protocol::VoiceRosterEntry>,
    ) -> Result<(), NetP2pError> {
        self.broadcast_frame(
            group_id,
            &GossipFrame::VoiceRosterUpdate {
                group_id: group_id.clone(),
                entries,
                timestamp_ms: now_ms(),
            },
        )
        .await;
        Ok(())
    }

    pub async fn send_presence(
        &self,
        group_id: &GroupId,
        status: UserStatus,
        status_text: Option<String>,
    ) -> Result<(), NetP2pError> {
        let peer_id = self.identity.peer_id();
        self.ephemeral.record_presence(
            group_id.clone(),
            peer_id.clone(),
            status,
            status_text.clone(),
        );
        self.broadcast_frame(
            group_id,
            &GossipFrame::PresenceHeartbeat {
                group_id: group_id.clone(),
                peer_id,
                status,
                status_text,
                timestamp_ms: now_ms(),
            },
        )
        .await;
        Ok(())
    }

    pub fn search_messages(
        &self,
        group_id: &GroupId,
        channel_id: Option<&ChannelId>,
        query: &str,
        limit: u32,
    ) -> Result<Vec<SearchResult>, NetP2pError> {
        Ok(self
            .state
            .search_messages(group_id, channel_id, query, limit)?)
    }

    pub async fn upload_blob(
        &self,
        group_id: &GroupId,
        file_path: &Path,
        mime_type: &str,
    ) -> Result<AttachmentMeta, NetP2pError> {
        if let Some((epoch_id, epoch_key)) = self.state.current_epoch_key(group_id)? {
            return self
                .node
                .blobs()
                .add_encrypted_file(
                    file_path,
                    group_id,
                    epoch_id,
                    &epoch_key,
                    mime_type,
                    false,
                    &self.identity.peer_id(),
                    self.state.db(),
                )
                .await;
        }
        // Preserve compatibility with daemon IPC uploads that pass synthetic `group_id = "local"`
        // before/without group context; every real group MUST have an epoch key and encrypt blobs.
        if group_id.as_str() == "local" && self.state.group_doc(group_id)?.is_none() {
            return self
                .node
                .blobs()
                .add_file(
                    file_path,
                    group_id,
                    mime_type,
                    false,
                    &self.identity.peer_id(),
                    self.state.db(),
                )
                .await;
        }
        Err(NetP2pError::NotFound(format!(
            "no epoch key for group {group_id}"
        )))
    }

    /// Encrypts raw bytes with the group's active epoch key (`TCEB` ChaCha20-Poly1305 AEAD)
    /// and stores ONLY opaque ciphertext in `iroh-blobs`.
    pub async fn upload_blob_bytes(
        &self,
        group_id: &GroupId,
        data: impl Into<bytes::Bytes>,
        mime_type: &str,
    ) -> Result<(BlobHash, u64), NetP2pError> {
        let (epoch_id, epoch_key) = self
            .state
            .current_epoch_key(group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("no epoch key for group {group_id}")))?;
        self.node
            .blobs()
            .add_encrypted_bytes(
                data,
                group_id,
                epoch_id,
                &epoch_key,
                mime_type,
                false,
                &self.identity.peer_id(),
                self.state.db(),
            )
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn download_blob(
        &self,
        group_id: &GroupId,
        blob_hash: &BlobHash,
        filename: &str,
        seeders: &[PeerId],
        total_bytes_hint: u64,
        destination_path: Option<&Path>,
        on_progress: Option<BlobTransferCallback>,
    ) -> Result<u64, NetP2pError> {
        let events = self.events.clone();
        let cb: BlobTransferCallback = Arc::new(move |progress| {
            let _ = events.send(DaemonEvent::BlobProgress(progress.clone()));
            if let Some(user_cb) = &on_progress {
                user_cb(progress);
            }
        });
        // Always enrich candidate seeders with tracked blob seeders, persisted `known_peers`
        // (loading their relay/direct addresses into MemoryLookup), and active group members
        // so downloading a friend's encrypted attachment works without explicit seeder hints.
        let my_peer = self.identity.peer_id();
        let mut candidate_seeders: Vec<PeerId> = Vec::new();
        let mut seen = BTreeSet::new();
        for p in seeders {
            if p != &my_peer && seen.insert(p.clone()) {
                candidate_seeders.push(p.clone());
            }
        }
        for p in self.node.blobs().seeders_for(blob_hash) {
            if p != my_peer && seen.insert(p.clone()) {
                candidate_seeders.push(p);
            }
        }
        if let Ok(known_records) = self.state.db().list_known_peers(group_id) {
            let revoked = self.state.revoked_peers(group_id).unwrap_or_default();
            let bootstrap: Vec<_> = known_records
                .iter()
                .filter(|r| r.peer_id != my_peer && !revoked.contains(&r.peer_id))
                .map(known_peer_to_bootstrap_peer)
                .collect();
            if !bootstrap.is_empty() {
                let _ = self.node.add_bootstrap_peers(&bootstrap);
                for bp in bootstrap {
                    if seen.insert(bp.peer_id.clone()) {
                        candidate_seeders.push(bp.peer_id);
                    }
                }
            }
        }
        if let Ok(members) = self.state.list_members(group_id) {
            for m in members {
                if !m.revoked && m.peer_id != my_peer && seen.insert(m.peer_id.clone()) {
                    candidate_seeders.push(m.peer_id);
                }
            }
        }

        // Always download raw bytes into the local store first so `TCEB` ciphertext is NEVER
        // exported directly to `destination_path`.
        let raw_size = self
            .node
            .blobs()
            .download_blob(
                blob_hash,
                filename,
                group_id,
                &candidate_seeders,
                total_bytes_hint,
                None,
                false,
                self.state.db(),
                Some(cb),
            )
            .await?;

        let raw = self.node.blobs().read_blob_bytes(blob_hash).await?;
        if is_encrypted_blob(&raw) {
            let epoch_id = peek_blob_epoch(&raw)
                .ok_or_else(|| NetP2pError::Blob("corrupt TCEB blob header".into()))?;
            let epoch_key = match self.state.epoch_key(group_id, epoch_id)? {
                Some(key) => key,
                None => {
                    self.node.blobs().remove_blob_tag(blob_hash).await;
                    return Err(NetP2pError::Unauthorized(format!(
                        "missing epoch key for group {group_id} epoch {epoch_id}"
                    )));
                }
            };
            let (_, plaintext) = match decrypt_blob_bytes(&epoch_key, group_id, &raw) {
                Ok(res) => res,
                Err(err) => {
                    self.node.blobs().remove_blob_tag(blob_hash).await;
                    return Err(err.into());
                }
            };
            if let Some(dest) = destination_path {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(dest, &plaintext)?;
            }
            return Ok(plaintext.len() as u64);
        }

        if let Some(dest) = destination_path {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(dest, &raw)?;
        }
        Ok(raw_size)
    }

    pub fn list_custom_emotes(&self, group_id: &GroupId) -> Result<Vec<CustomEmote>, NetP2pError> {
        Ok(self.state.list_emotes(group_id)?)
    }

    pub fn add_custom_emote(
        &self,
        group_id: GroupId,
        name: String,
        blob_hash: BlobHash,
        animated: bool,
        mime_type: String,
    ) -> Result<CustomEmote, NetP2pError> {
        let emote = CustomEmote {
            id: uuid::Uuid::now_v7().to_string(),
            group_id,
            name,
            blob_hash,
            animated,
            mime_type,
            uploader_id: self.identity.peer_id(),
            created_at_ms: now_ms(),
        };
        self.state.add_emote(&emote)?;
        Ok(emote)
    }

    pub async fn handshake_peer(&self, addr: EndpointAddr) -> Result<PeerId, NetP2pError> {
        self.node.add_peer_addr(addr.clone());
        let (peer_id, _) = perform_version_handshake(
            self.node.endpoint(),
            addr.clone(),
            &self.identity,
            self.node.app_version(),
        )
        .await?;
        let ts = now_ms();
        if let Ok(groups) = self.state.list_groups() {
            for g in groups {
                if self
                    .state
                    .is_active_member(&g.id, &peer_id)
                    .unwrap_or(false)
                {
                    let rec = endpoint_addr_to_known_peer(g.id, &addr, ts);
                    let _ = self.state.db().upsert_known_peer(&rec);
                }
            }
        }
        Ok(peer_id)
    }

    pub async fn ensure_group_topic(
        &self,
        group_id: &GroupId,
        extra_bootstrap: Vec<iroh::EndpointId>,
    ) -> Result<(), NetP2pError> {
        let existing_sender = {
            let guard = self.topics.lock();
            guard.get(group_id).map(GroupGossipHandle::sender_clone)
        };
        if let Some(sender) = existing_sender {
            if !extra_bootstrap.is_empty() {
                let _ = sender.join_peers(extra_bootstrap).await;
            }
            return Ok(());
        }
        let mut bootstrap = extra_bootstrap;
        if let Ok(members) = self.state.list_members(group_id) {
            let my_peer = self.identity.peer_id();
            for m in members {
                if !m.revoked
                    && m.peer_id != my_peer
                    && let Ok(eid) = peer_id_to_endpoint_id(&m.peer_id)
                    && !bootstrap.contains(&eid)
                {
                    bootstrap.push(eid);
                }
            }
        }
        let handle = join_group_topic(
            self.node.gossip(),
            group_id.clone(),
            bootstrap,
            self.identity.clone(),
            Arc::clone(&self.state),
            self.ephemeral.clone(),
            self.events.clone(),
        )
        .await?;
        self.topics.lock().insert(group_id.clone(), handle);
        Ok(())
    }

    async fn broadcast_encrypted_delta(
        &self,
        group_id: &GroupId,
        shard: truongchat_protocol::ShardKey,
        delta: &[u8],
    ) -> Result<(), NetP2pError> {
        if delta.is_empty() {
            return Ok(());
        }
        let (epoch_id, epoch_key) = self
            .state
            .current_epoch_key(group_id)?
            .ok_or_else(|| NetP2pError::NotFound(format!("epoch key for {group_id}")))?;
        let frame = encrypt_delta_frame(
            &epoch_key,
            group_id.clone(),
            shard,
            epoch_id,
            self.identity.peer_id(),
            delta,
        )?;
        self.broadcast_frame_in_epoch(group_id, epoch_id, &epoch_key, &frame)
            .await;
        Ok(())
    }

    async fn broadcast_frame(&self, group_id: &GroupId, frame: &GossipFrame) {
        let epoch_info = match self.state.current_epoch_key(group_id) {
            Ok(Some(info)) => info,
            Ok(None) => {
                tracing::debug!(group = %group_id, "gossip broadcast skipped: no epoch key");
                return;
            }
            Err(err) => {
                tracing::debug!(group = %group_id, error = %err, "gossip epoch key lookup failed");
                return;
            }
        };
        self.broadcast_frame_in_epoch(group_id, epoch_info.0, &epoch_info.1, frame)
            .await;
    }

    async fn broadcast_frame_in_epoch(
        &self,
        group_id: &GroupId,
        epoch_id: truongchat_protocol::EpochId,
        epoch_key: &EpochKey,
        frame: &GossipFrame,
    ) {
        let tx = {
            let guard = self.topics.lock();
            guard.get(group_id).map(GroupGossipHandle::sender_clone)
        };
        if let Some(tx) = tx {
            match encrypt_gossip_envelope(&self.identity, epoch_key, group_id, epoch_id, frame) {
                Ok(bytes) => {
                    if let Err(err) = tx.broadcast(bytes::Bytes::from(bytes)).await {
                        tracing::debug!(group = %group_id, error = %err, "gossip broadcast skipped");
                    }
                }
                Err(err) => {
                    tracing::debug!(group = %group_id, error = %err, "gossip envelope encrypt failed");
                }
            }
        }
    }

    pub async fn shutdown(&self) -> Result<(), NetP2pError> {
        let _ = self.gc_shutdown.send(true);
        let gc_task = self.gc_task.lock().take();
        if let Some(handle) = gc_task {
            let _ = handle.await;
        }
        let catchup_task = self.catchup_task.lock().take();
        if let Some(handle) = catchup_task {
            let _ = handle.await;
        }
        let cap_task = self.cap_broadcast_task.lock().take();
        if let Some(handle) = cap_task {
            let _ = handle.await;
        }
        let handles = std::mem::take(&mut *self.topics.lock());
        for (_, h) in handles {
            h.leave();
        }
        self.node.shutdown().await
    }
}

async fn sync_group_and_shards_with_peer(
    node: &P2pNode,
    identity: &LocalIdentity,
    state: &StateStore,
    events: &broadcast::Sender<DaemonEvent>,
    group_id: &GroupId,
    peer_addr: EndpointAddr,
) -> Result<usize, NetP2pError> {
    if state.group_doc(group_id)?.is_none() {
        return Ok(0);
    }
    let (summary, rotated_epoch) = sync_group_snapshot_with_peer_inner(
        node.endpoint(),
        peer_addr.clone(),
        identity,
        state,
        group_id,
    )
    .await?;
    if state.group_doc(group_id)?.is_none() {
        return Ok(0);
    }
    let _ = events.send(DaemonEvent::GroupUpdated(summary));
    if let Some(epoch_id) = rotated_epoch {
        let _ = events.send(DaemonEvent::EpochRotated {
            group_id: group_id.clone(),
            epoch_id,
        });
    }

    let mut shard_keys: BTreeMap<String, ShardKey> = BTreeMap::new();
    for sk in state.list_group_shards(group_id)? {
        shard_keys.insert(sk.storage_key(), sk);
    }
    let current_ym = year_month_from_timestamp_ms(now_ms());
    for ch in state.list_channels(group_id)? {
        if let Ok(sk) = ShardKey::new(group_id.clone(), ch.id, &current_ym) {
            shard_keys.entry(sk.storage_key()).or_insert(sk);
        }
    }

    let mut newly_synced = 0usize;
    for shard in shard_keys.into_values() {
        if state.group_doc(group_id)?.is_none() {
            return Ok(newly_synced);
        }
        // Snapshot prior message states before applying the remote shard delta so we never
        // falsely emit MessageReceived for history > 1000 rows and we DO emit MessageEdited /
        // MessageDeleted for offline updates.
        let mut prior_states: BTreeMap<MessageId, (Option<u64>, bool, String)> = BTreeMap::new();
        let mut cursor = None;
        let mut prior_truncated = false;
        let mut oldest_prior_ts = u64::MAX;
        loop {
            let Ok((page, has_more)) =
                state.get_messages(&shard.group_id, &shard.channel_id, cursor, 500)
            else {
                break;
            };
            if page.is_empty() {
                break;
            }
            if let Some(first) = page.first() {
                cursor = Some(first.timestamp_ms);
                oldest_prior_ts = oldest_prior_ts.min(first.timestamp_ms);
            }
            for m in page {
                prior_states.insert(m.id, (m.edited_at_ms, m.deleted, m.content));
            }
            if !has_more {
                break;
            }
            if prior_states.len() >= 10_000 {
                prior_truncated = true;
                break;
            }
        }
        match sync_shard_with_peer_messages(
            node.endpoint(),
            peer_addr.clone(),
            identity,
            state,
            shard,
        )
        .await
        {
            Ok(msgs) => {
                for msg in msgs {
                    match prior_states.get(&msg.id) {
                        None => {
                            // Never emit false MessageReceived for history older than the
                            // 10,000-row pre-sync snapshot window, while still delivering
                            // genuinely newer messages arrived after oldest_prior_ts.
                            if prior_truncated && msg.timestamp_ms <= oldest_prior_ts {
                                continue;
                            }
                            newly_synced += 1;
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
                        Some((old_edit, old_del, old_content)) => {
                            if !*old_del && msg.deleted {
                                newly_synced += 1;
                                let _ = events.send(DaemonEvent::MessageDeleted {
                                    group_id: msg.group_id,
                                    channel_id: msg.channel_id,
                                    message_id: msg.id,
                                });
                            } else if *old_edit != msg.edited_at_ms || *old_content != msg.content {
                                newly_synced += 1;
                                let _ = events.send(DaemonEvent::MessageEdited(msg));
                            }
                        }
                    }
                }
            }
            Err(err) => {
                tracing::debug!(group = %group_id, error = %err, "shard anti-entropy sync skipped");
            }
        }
    }

    if state.group_doc(group_id)?.is_some() {
        let record = endpoint_addr_to_known_peer(group_id.clone(), &peer_addr, now_ms());
        let _ = state.db().upsert_known_peer(&record);
    }
    Ok(newly_synced)
}

fn load_all_catchup_targets(
    state: &StateStore,
    node: &P2pNode,
    identity: &LocalIdentity,
) -> Vec<(GroupId, Vec<EndpointAddr>)> {
    let Ok(groups) = state.list_groups() else {
        return Vec::new();
    };
    let my_peer = identity.peer_id();
    let mut targets = Vec::new();
    for group in groups {
        let revoked = state.revoked_peers(&group.id).unwrap_or_default();
        let Ok(records) = state.db().list_known_peers(&group.id) else {
            continue;
        };
        let bootstrap_peers: Vec<_> = records
            .into_iter()
            .filter(|r| r.peer_id != my_peer && !revoked.contains(&r.peer_id))
            .map(|r| known_peer_to_bootstrap_peer(&r))
            .collect();
        if bootstrap_peers.is_empty() {
            continue;
        }
        let addrs = node.add_bootstrap_peers(&bootstrap_peers);
        if !addrs.is_empty() {
            targets.push((group.id, addrs));
        }
    }
    targets
}

fn spawn_catchup_if_idle(
    slot: &Arc<Mutex<Option<JoinHandle<()>>>>,
    node: P2pNode,
    identity: LocalIdentity,
    state: Arc<StateStore>,
    events: broadcast::Sender<DaemonEvent>,
    catchup_targets: Vec<(GroupId, Vec<EndpointAddr>)>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if catchup_targets.is_empty() {
        return;
    }
    let mut guard = slot.lock();
    if let Some(existing) = guard.as_ref()
        && !existing.is_finished()
    {
        return;
    }
    let handle = tokio::spawn(async move {
        for (group_id, addrs) in catchup_targets {
            if *shutdown_rx.borrow() {
                break;
            }
            for addr in addrs {
                if *shutdown_rx.borrow() {
                    break;
                }
                tokio::select! {
                    res = sync_group_and_shards_with_peer(
                        &node,
                        &identity,
                        &state,
                        &events,
                        &group_id,
                        addr,
                    ) => {
                        if let Err(err) = res {
                            tracing::debug!(
                                group = %group_id,
                                error = %err,
                                "background catch-up sync skipped unreachable peer"
                            );
                        }
                    }
                    _ = shutdown_rx.changed() => {
                        return;
                    }
                }
            }
        }
    });
    *guard = Some(handle);
}

fn spawn_maintenance_task(
    state: Arc<StateStore>,
    node: P2pNode,
    identity: LocalIdentity,
    events: broadcast::Sender<DaemonEvent>,
    catchup_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    config: MaintenanceConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(config.gc_interval);
        // Skip the immediate first tick so startup remains instant.
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if let Err(err) = run_maintenance_sweep(&state, node.blobs(), &config).await {
                        tracing::warn!(error = %err, "periodic blob GC / WAL checkpoint failed");
                    }
                    // Refresh QUIC paths after laptop sleep/wake or Wi-Fi switching, and trigger
                    // non-blocking anti-entropy catch-up when persisted groups have known peers.
                    node.endpoint().network_change().await;
                    let targets = load_all_catchup_targets(&state, &node, &identity);
                    if !targets.is_empty() {
                        spawn_catchup_if_idle(
                            &catchup_task,
                            node.clone(),
                            identity.clone(),
                            Arc::clone(&state),
                            events.clone(),
                            targets,
                            shutdown_rx.clone(),
                        );
                    }
                }
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

async fn run_maintenance_sweep(
    state: &StateStore,
    blobs: &crate::blobs::BlobManager,
    config: &MaintenanceConfig,
) -> Result<usize, NetP2pError> {
    let mut evicted_total = 0usize;
    let groups = state.list_groups()?;
    for group in groups {
        let evicted = blobs
            .evict_lru_blobs(
                Some(&group.id),
                config.max_blob_bytes_per_group,
                config.max_blob_age_ms,
                state.db(),
            )
            .await?;
        evicted_total += evicted.len();
    }
    state.maintenance_checkpoint_with_truncate(true)?;
    Ok(evicted_total)
}
