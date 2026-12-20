//! Unified `StateStore` combining `StateDb` (SQLite WAL + FTS5) with cached monthly-sharded
//! Loro CRDT documents (`GroupCrdtDoc` + `ChannelShardDoc`) and epoch key storage.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use parking_lot::Mutex;
use truongchat_protocol::{
    CapabilityMutation, ChannelId, ChannelKind, ChannelMeta, ChatMessage, CustomEmote, EpochId,
    EpochKeyBundle, GroupId, GroupSummary, MemberRecord, MemberRole, MessageId, PeerId,
    ReactionUpdate, SearchResult, ShardKey, SignedCapability, UserProfile,
};

use crate::StateCrdtError;
use crate::crdt::{ChannelShardDoc, GroupCrdtDoc, year_month_from_timestamp_ms};
use crate::crypto::{EpochKey, create_epoch_key_bundle, sign_capability, unwrap_epoch_key};
use crate::db::StateDb;
use crate::identity::LocalIdentity;
use crate::now_ms;

const SNAPSHOT_KIND_GROUP: &str = "group";
const SNAPSHOT_KIND_SHARD: &str = "shard";
const SNAPSHOT_KIND_ARCHIVE: &str = "shard_archive";

/// Unified local state engine holding both authoritative Loro CRDT docs and the derived SQLite FTS5 read index.
pub struct StateStore {
    db: Arc<StateDb>,
    local_peer: PeerId,
    groups: Mutex<BTreeMap<GroupId, Arc<GroupCrdtDoc>>>,
    shards: Mutex<BTreeMap<String, Arc<ChannelShardDoc>>>,
}

impl StateStore {
    /// Opens a persistent `StateStore` inside `data_dir` (creating `truongchat.db` in WAL mode).
    pub fn open(data_dir: &Path, local_peer: PeerId) -> Result<Self, StateCrdtError> {
        std::fs::create_dir_all(data_dir)?;
        let db = Arc::new(StateDb::open(&data_dir.join("truongchat.db"))?);
        Ok(Self {
            db,
            local_peer,
            groups: Mutex::new(BTreeMap::new()),
            shards: Mutex::new(BTreeMap::new()),
        })
    }

    /// Opens an ephemeral in-memory `StateStore` for unit and loopback integration tests.
    pub fn open_in_memory(local_peer: PeerId) -> Result<Self, StateCrdtError> {
        let db = Arc::new(StateDb::open_in_memory()?);
        Ok(Self {
            db,
            local_peer,
            groups: Mutex::new(BTreeMap::new()),
            shards: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn db(&self) -> &Arc<StateDb> {
        &self.db
    }

    pub fn local_peer(&self) -> &PeerId {
        &self.local_peer
    }

    /// Creates a new group with initial epoch key, genesis Owner record, and default `#general` text channel.
    pub fn create_group(
        &self,
        identity: &LocalIdentity,
        name: String,
        description: Option<String>,
        profile: UserProfile,
    ) -> Result<(GroupSummary, ChannelMeta, EpochKeyBundle), StateCrdtError> {
        let ts = now_ms();
        let group_id = GroupId::generate();
        let owner = MemberRecord {
            peer_id: identity.peer_id(),
            x25519_pubkey: identity.x25519_pubkey(),
            role: MemberRole::Owner,
            profile,
            joined_at_ms: ts,
            revoked: false,
            revoked_at_ms: None,
            devices: Vec::new(),
        };

        let doc = Arc::new(GroupCrdtDoc::create_genesis(
            group_id.clone(),
            name,
            description,
            owner.clone(),
            ts,
        )?);

        let default_channel = ChannelMeta {
            id: ChannelId::generate(),
            group_id: group_id.clone(),
            name: "general".into(),
            topic: Some("General chat".into()),
            kind: ChannelKind::Text,
            position: 0,
            created_at_ms: ts,
            archived: false,
        };
        let cap = sign_capability(
            identity,
            uuid::Uuid::now_v7().to_string(),
            group_id.clone(),
            EpochId::INITIAL,
            ts,
            CapabilityMutation::CreateChannel {
                channel: default_channel.clone(),
            },
        )?;
        doc.apply_capability(&cap)?;

        let epoch_key = EpochKey::generate();
        let bundle = create_epoch_key_bundle(
            identity,
            &group_id,
            EpochId::INITIAL,
            &epoch_key,
            &[(owner.peer_id.clone(), owner.x25519_pubkey.clone())],
            ts,
        )?;
        self.groups
            .lock()
            .insert(group_id.clone(), Arc::clone(&doc));
        self.persist_and_project_group(&doc)?;
        self.db
            .store_epoch_key(&group_id, EpochId::INITIAL, &epoch_key, ts)?;

        Ok((doc.group_summary(), default_channel, bundle))
    }

    /// Loads or caches a `GroupCrdtDoc` from SQLite snapshots.
    pub fn group_doc(
        &self,
        group_id: &GroupId,
    ) -> Result<Option<Arc<GroupCrdtDoc>>, StateCrdtError> {
        if let Some(doc) = self.groups.lock().get(group_id).cloned() {
            return Ok(Some(doc));
        }
        let Some((_, bytes)) = self.db.load_crdt_snapshot(&group_snapshot_key(group_id))? else {
            return Ok(None);
        };
        let doc = Arc::new(GroupCrdtDoc::from_snapshot(
            group_id.clone(),
            Some(&self.local_peer),
            &bytes,
        )?);
        self.groups
            .lock()
            .insert(group_id.clone(), Arc::clone(&doc));
        Ok(Some(doc))
    }

    /// Merges a remote group CRDT snapshot/delta and projects the updated state to SQLite.
    pub fn import_group_delta(
        &self,
        group_id: &GroupId,
        delta_bytes: &[u8],
    ) -> Result<GroupSummary, StateCrdtError> {
        let doc = match self.group_doc(group_id)? {
            Some(existing) => existing,
            None => {
                let fresh = Arc::new(GroupCrdtDoc::new(group_id.clone(), Some(&self.local_peer)));
                self.groups
                    .lock()
                    .insert(group_id.clone(), Arc::clone(&fresh));
                fresh
            }
        };
        doc.import_delta(delta_bytes)?;
        self.persist_and_project_group(&doc)?;
        Ok(doc.group_summary())
    }

    /// Applies a signed capability mutation to the group CRDT and projects into SQLite.
    pub fn apply_capability(&self, cap: &SignedCapability) -> Result<bool, StateCrdtError> {
        let doc = self
            .group_doc(&cap.group_id)?
            .ok_or_else(|| StateCrdtError::NotFound(format!("group {}", cap.group_id)))?;
        let applied = doc.apply_capability(cap)?;
        if applied {
            self.persist_and_project_group(&doc)?;
        }
        Ok(applied)
    }

    /// Stores an epoch key directly (used during group creation or rotation).
    pub fn store_epoch_key(
        &self,
        group_id: &GroupId,
        epoch_id: EpochId,
        key: &EpochKey,
    ) -> Result<(), StateCrdtError> {
        self.db.store_epoch_key(group_id, epoch_id, key, now_ms())
    }

    /// Verifies and unwraps a received [`EpochKeyBundle`] for `identity`, persisting the key.
    pub fn accept_epoch_key_bundle(
        &self,
        identity: &LocalIdentity,
        bundle: &EpochKeyBundle,
    ) -> Result<EpochKey, StateCrdtError> {
        let key = unwrap_epoch_key(bundle, identity)?;
        self.db
            .store_epoch_key(&bundle.group_id, bundle.epoch_id, &key, bundle.issued_at_ms)?;
        Ok(key)
    }

    pub fn current_epoch_key(
        &self,
        group_id: &GroupId,
    ) -> Result<Option<(EpochId, EpochKey)>, StateCrdtError> {
        self.db.latest_epoch_key(group_id)
    }

    pub fn epoch_key(
        &self,
        group_id: &GroupId,
        epoch_id: EpochId,
    ) -> Result<Option<EpochKey>, StateCrdtError> {
        self.db.get_epoch_key(group_id, epoch_id)
    }

    /// Returns the currently revoked peer set for `group_id`.
    pub fn revoked_peers(&self, group_id: &GroupId) -> Result<BTreeSet<PeerId>, StateCrdtError> {
        if let Some(doc) = self.group_doc(group_id)? {
            return Ok(doc.revoked_peers());
        }
        let members = self.db.list_members(group_id)?;
        Ok(members
            .into_iter()
            .filter(|m| m.revoked)
            .map(|m| m.peer_id)
            .collect())
    }

    /// Writes a message into the appropriate monthly CRDT shard and updates SQLite + FTS5.
    /// Returns `(shard_key, delta_bytes)` so the caller can encrypt and broadcast over gossip.
    pub fn record_message(&self, msg: &ChatMessage) -> Result<(ShardKey, Vec<u8>), StateCrdtError> {
        let ym = year_month_from_timestamp_ms(msg.timestamp_ms);
        let shard_key = ShardKey::new(msg.group_id.clone(), msg.channel_id.clone(), ym)?;
        let shard = self.get_or_load_shard(&shard_key)?;
        let before_vv = shard.export_version_vector();
        shard.upsert_message(msg)?;
        let delta = shard.export_delta_since(&before_vv)?;
        self.persist_shard(&shard)?;
        self.db.upsert_message(msg)?;
        Ok((shard_key, delta))
    }

    pub fn edit_message(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        message_id: &MessageId,
        new_content: &str,
        edited_at_ms: u64,
    ) -> Result<(ShardKey, Vec<u8>, ChatMessage), StateCrdtError> {
        let existing = self
            .db
            .get_message(message_id)?
            .ok_or_else(|| StateCrdtError::NotFound(format!("message {message_id}")))?;
        let ym = year_month_from_timestamp_ms(existing.timestamp_ms);
        let shard_key = ShardKey::new(group_id.clone(), channel_id.clone(), ym)?;
        let shard = self.get_or_load_shard(&shard_key)?;
        let before_vv = shard.export_version_vector();
        let updated = shard.edit_message(message_id, new_content, edited_at_ms)?;
        let delta = shard.export_delta_since(&before_vv)?;
        self.persist_shard(&shard)?;
        self.db.upsert_message(&updated)?;
        Ok((shard_key, delta, updated))
    }

    pub fn delete_message(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        message_id: &MessageId,
    ) -> Result<(ShardKey, Vec<u8>), StateCrdtError> {
        let existing = self
            .db
            .get_message(message_id)?
            .ok_or_else(|| StateCrdtError::NotFound(format!("message {message_id}")))?;
        let ym = year_month_from_timestamp_ms(existing.timestamp_ms);
        let shard_key = ShardKey::new(group_id.clone(), channel_id.clone(), ym)?;
        let shard = self.get_or_load_shard(&shard_key)?;
        let before_vv = shard.export_version_vector();
        shard.delete_message(message_id)?;
        let delta = shard.export_delta_since(&before_vv)?;
        self.persist_shard(&shard)?;
        self.db.mark_message_deleted(message_id)?;
        Ok((shard_key, delta))
    }

    pub fn set_reaction(
        &self,
        update: &ReactionUpdate,
    ) -> Result<(ShardKey, Vec<u8>), StateCrdtError> {
        let msg = self
            .db
            .get_message(&update.message_id)?
            .ok_or_else(|| StateCrdtError::NotFound(format!("message {}", update.message_id)))?;
        let ym = year_month_from_timestamp_ms(msg.timestamp_ms);
        let shard_key = ShardKey::new(update.group_id.clone(), update.channel_id.clone(), ym)?;
        let shard = self.get_or_load_shard(&shard_key)?;
        let before_vv = shard.export_version_vector();
        shard.set_reaction(update)?;
        let delta = shard.export_delta_since(&before_vv)?;
        self.persist_shard(&shard)?;
        self.db.set_reaction(update)?;
        Ok((shard_key, delta))
    }

    pub fn set_pinned(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        message_id: &MessageId,
        pinned: bool,
    ) -> Result<(ShardKey, Vec<u8>), StateCrdtError> {
        let ts = now_ms();
        let msg = self
            .db
            .get_message(message_id)?
            .ok_or_else(|| StateCrdtError::NotFound(format!("message {message_id}")))?;
        let ym = year_month_from_timestamp_ms(msg.timestamp_ms);
        let shard_key = ShardKey::new(group_id.clone(), channel_id.clone(), ym)?;
        let shard = self.get_or_load_shard(&shard_key)?;
        let before_vv = shard.export_version_vector();
        shard.set_pinned(message_id, pinned)?;
        let delta = shard.export_delta_since(&before_vv)?;
        self.persist_shard(&shard)?;
        if let Some(gdoc) = self.group_doc(group_id)? {
            gdoc.set_pinned_message(channel_id, message_id, pinned)?;
            self.persist_and_project_group(&gdoc)?;
        }
        self.db
            .set_pinned(group_id, channel_id, message_id, pinned, ts)?;
        Ok((shard_key, delta))
    }

    pub fn add_emote(&self, emote: &CustomEmote) -> Result<(), StateCrdtError> {
        if let Some(gdoc) = self.group_doc(&emote.group_id)? {
            gdoc.add_emote(emote)?;
            self.persist_and_project_group(&gdoc)?;
        } else {
            self.db.upsert_emote(emote)?;
        }
        Ok(())
    }

    /// Merges a decrypted remote shard delta and projects all updated messages & reactions into SQLite.
    pub fn apply_remote_shard_delta(
        &self,
        shard_key: &ShardKey,
        delta_bytes: &[u8],
    ) -> Result<Vec<ChatMessage>, StateCrdtError> {
        let shard = self.get_or_load_shard(shard_key)?;
        shard.import_delta(delta_bytes)?;
        self.persist_shard(&shard)?;
        let messages = shard.list_messages();
        for msg in &messages {
            self.db.upsert_message(msg)?;
        }
        Ok(messages)
    }

    pub fn export_shard_vv(&self, shard_key: &ShardKey) -> Result<Vec<u8>, StateCrdtError> {
        Ok(self.get_or_load_shard(shard_key)?.export_version_vector())
    }

    pub fn export_shard_delta_since(
        &self,
        shard_key: &ShardKey,
        remote_vv: &[u8],
    ) -> Result<Vec<u8>, StateCrdtError> {
        self.get_or_load_shard(shard_key)?
            .export_delta_since(remote_vv)
    }

    /// Freezes a shard into gzip-compressed Loro `ShallowSnapshot` bytes for `iroh-blobs` archival.
    pub fn archive_shard(&self, shard_key: &ShardKey) -> Result<Vec<u8>, StateCrdtError> {
        let shard = self.get_or_load_shard(shard_key)?;
        let archive = shard.export_archived_shallow_snapshot()?;
        self.db.save_crdt_snapshot(
            &shard_key.storage_key(),
            SNAPSHOT_KIND_ARCHIVE,
            &archive,
            now_ms(),
        )?;
        Ok(archive)
    }

    pub fn search_messages(
        &self,
        group_id: &GroupId,
        channel_id: Option<&ChannelId>,
        query: &str,
        limit: u32,
    ) -> Result<Vec<SearchResult>, StateCrdtError> {
        self.db.search_messages(group_id, channel_id, query, limit)
    }

    pub fn list_groups(&self) -> Result<Vec<GroupSummary>, StateCrdtError> {
        self.db.list_groups()
    }

    pub fn list_channels(&self, group_id: &GroupId) -> Result<Vec<ChannelMeta>, StateCrdtError> {
        self.db.list_channels(group_id)
    }

    pub fn list_members(&self, group_id: &GroupId) -> Result<Vec<MemberRecord>, StateCrdtError> {
        self.db.list_members(group_id)
    }

    pub fn list_emotes(&self, group_id: &GroupId) -> Result<Vec<CustomEmote>, StateCrdtError> {
        self.db.list_emotes(group_id)
    }

    pub fn get_messages(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        before_timestamp_ms: Option<u64>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), StateCrdtError> {
        self.db
            .get_messages(group_id, channel_id, before_timestamp_ms, limit)
    }

    pub fn get_or_load_shard(
        &self,
        shard_key: &ShardKey,
    ) -> Result<Arc<ChannelShardDoc>, StateCrdtError> {
        let key = shard_key.storage_key();
        if let Some(doc) = self.shards.lock().get(&key).cloned() {
            return Ok(doc);
        }
        let doc = match self.db.load_crdt_snapshot(&key)? {
            Some((kind, bytes)) if kind == SNAPSHOT_KIND_ARCHIVE => {
                Arc::new(ChannelShardDoc::from_archived_shallow_snapshot(
                    shard_key.clone(),
                    Some(&self.local_peer),
                    &bytes,
                )?)
            }
            Some((_, bytes)) => Arc::new(ChannelShardDoc::from_snapshot(
                shard_key.clone(),
                Some(&self.local_peer),
                &bytes,
            )?),
            None => Arc::new(ChannelShardDoc::new(
                shard_key.clone(),
                Some(&self.local_peer),
            )),
        };
        self.shards.lock().insert(key, Arc::clone(&doc));
        Ok(doc)
    }

    fn persist_shard(&self, shard: &ChannelShardDoc) -> Result<(), StateCrdtError> {
        let snap = shard.export_snapshot()?;
        self.db.save_crdt_snapshot(
            &shard.shard().storage_key(),
            SNAPSHOT_KIND_SHARD,
            &snap,
            now_ms(),
        )
    }

    fn persist_and_project_group(&self, doc: &GroupCrdtDoc) -> Result<(), StateCrdtError> {
        let snap = doc.export_snapshot()?;
        self.db.save_crdt_snapshot(
            &group_snapshot_key(doc.group_id()),
            SNAPSHOT_KIND_GROUP,
            &snap,
            now_ms(),
        )?;

        let summary = doc.group_summary();
        self.db.upsert_group(&summary)?;

        let existing_channels: BTreeSet<ChannelId> = self
            .db
            .list_channels(doc.group_id())?
            .into_iter()
            .map(|c| c.id)
            .collect();
        let current_channels = doc.list_channels();
        let current_ids: BTreeSet<ChannelId> =
            current_channels.iter().map(|c| c.id.clone()).collect();
        for ch in &current_channels {
            self.db.upsert_channel(ch)?;
        }
        for stale_id in existing_channels.difference(&current_ids) {
            self.db.delete_channel(stale_id)?;
        }

        for member in doc.list_members() {
            self.db.upsert_member(doc.group_id(), &member)?;
        }

        for emote in doc.list_emotes() {
            self.db.upsert_emote(&emote)?;
        }

        Ok(())
    }
}

fn group_snapshot_key(group_id: &GroupId) -> String {
    format!("group_{group_id}")
}
