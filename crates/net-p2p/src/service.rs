//! High-level `TruongP2pService` facade uniting `StateStore` (`state-crdt`) and `P2pNode` (`net-p2p`)
//! with clean async methods matching `truongchat_protocol::DaemonRequest` for daemon integration.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::EndpointAddr;
use parking_lot::Mutex;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use truongchat_protocol::{
    AttachmentMeta, BlobHash, CapabilityMutation, ChannelId, ChannelKind, ChannelMeta, ChatMessage,
    ConnectionHealth, CustomEmote, DaemonEvent, DaemonStatus, GossipFrame, GroupId, GroupSummary,
    IdentityRecoveryBundle, LinkPreview, LocalIdentitySummary, MemberRecord, MemberRole, MessageId,
    PROTOCOL_VERSION, PeerId, ReactionUpdate, SearchResult, UserProfile, UserStatus,
};
use truongchat_state_crdt::{
    EpochKey, LocalIdentity, StateStore, create_epoch_key_bundle, create_invite_ticket,
    decode_and_verify_invite_ticket, decrypt_blob_bytes, encrypt_delta_frame,
    encrypt_gossip_envelope, is_encrypted_blob, now_ms, peek_blob_epoch, sign_capability,
};

use crate::NetP2pError;
use crate::blobs::BlobTransferCallback;
use crate::gossip::{EphemeralCache, GroupGossipHandle, join_group_topic};
use crate::node::{P2pConfig, P2pNode, peer_id_to_endpoint_id};
use crate::sync::{join_via_bootstrap_peer, perform_version_handshake};

/// Default interval between background LRU blob quota GC and SQLite maintenance checkpoints.
pub const DEFAULT_GC_INTERVAL: Duration = Duration::from_secs(300);
/// Default per-group unpinned blob cache quota (512 MiB).
pub const DEFAULT_BLOB_QUOTA_BYTES_PER_GROUP: u64 = 512 * 1024 * 1024;
/// Default maximum age for unpinned cached blobs before GC eviction (30 days).
pub const DEFAULT_BLOB_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1000;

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
    topics: Mutex<BTreeMap<GroupId, GroupGossipHandle>>,
    events: broadcast::Sender<DaemonEvent>,
    started_at: Instant,
    maintenance: MaintenanceConfig,
    gc_shutdown: watch::Sender<bool>,
    gc_task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for TruongP2pService {
    fn drop(&mut self) {
        let _ = self.gc_shutdown.send(true);
        if let Some(handle) = self.gc_task.lock().take() {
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
        let (gc_shutdown, gc_rx) = watch::channel(false);

        let gc_task = if maintenance.enabled && !maintenance.gc_interval.is_zero() {
            let task_state = Arc::clone(&state);
            let task_blobs = node.blobs().clone();
            let task_cfg = maintenance.clone();
            Some(spawn_maintenance_task(
                task_state, task_blobs, task_cfg, gc_rx,
            ))
        } else {
            None
        };

        let svc = Self {
            identity,
            profile: Mutex::new(profile),
            state,
            node,
            ephemeral: EphemeralCache::new(),
            topics: Mutex::new(BTreeMap::new()),
            events,
            started_at: Instant::now(),
            maintenance,
            gc_shutdown,
            gc_task: Mutex::new(gc_task),
        };

        // Re-subscribe to previously known groups on restart.
        for group in svc.state.list_groups()? {
            if let Err(err) = svc.ensure_group_topic(&group.id, Vec::new()).await {
                tracing::warn!(group = %group.id, error = %err, "failed to rejoin group topic");
            }
        }
        Ok(svc)
    }

    /// Executes one per-group LRU blob quota GC sweep followed by a SQLite WAL/FTS5 maintenance
    /// checkpoint. Returns the total number of evicted blobs.
    pub async fn run_maintenance_cycle(&self) -> Result<usize, NetP2pError> {
        run_maintenance_sweep(&self.state, self.node.blobs(), &self.maintenance).await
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
        let bootstrap_ids = addrs.iter().map(|a| a.id).collect();
        self.ensure_group_topic(&group_id, bootstrap_ids).await?;
        let _ = self.events.send(DaemonEvent::GroupUpdated(summary.clone()));
        Ok(summary)
    }

    pub async fn leave_group(&self, group_id: &GroupId) -> Result<(), NetP2pError> {
        if let Some(handle) = self.topics.lock().remove(group_id) {
            handle.leave();
        }
        self.state.db().delete_group(group_id)?;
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
        // Always download raw bytes into the local store first so `TCEB` ciphertext is NEVER
        // exported directly to `destination_path`.
        let raw_size = self
            .node
            .blobs()
            .download_blob(
                blob_hash,
                filename,
                group_id,
                seeders,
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
            addr,
            &self.identity,
            self.node.app_version(),
        )
        .await?;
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
        let handles = std::mem::take(&mut *self.topics.lock());
        for (_, h) in handles {
            h.leave();
        }
        self.node.shutdown().await
    }
}

fn spawn_maintenance_task(
    state: Arc<StateStore>,
    blobs: crate::blobs::BlobManager,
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
                    if let Err(err) = run_maintenance_sweep(&state, &blobs, &config).await {
                        tracing::warn!(error = %err, "periodic blob GC / WAL checkpoint failed");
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
    state.maintenance_checkpoint()?;
    Ok(evicted_total)
}
