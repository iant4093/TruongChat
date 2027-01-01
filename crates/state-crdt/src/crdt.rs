//! Monthly-sharded Loro 1.21 CRDT documents implementing Phase 0 POC design locks:
//! - Sparse container schema: shard-level `reactions` `LoroMap` keyed by `"{msg_id}|{emoji}|{peer_id}"`
//!   and `attachments` field instantiated ONLY when non-empty.
//! - Two-tier persistence: active month `ExportMode::Snapshot` for fast cold open and
//!   gzip-compressed `ExportMode::ShallowSnapshot` archive bytes for `iroh-blobs`.
//! - 1-RTT anti-entropy sync using `VersionVector` diff exchange.
//! - Deterministic capability reducer enforcing `MAX_GROUP_MEMBERS == 10`, role hierarchy, and revocation.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use loro::{ExportMode, LoroDoc, LoroMap, LoroValue, ValueOrContainer, VersionVector};
use truongchat_protocol::{
    AttachmentMeta, CapabilityMutation, ChannelId, ChannelMeta, ChatMessage, CustomEmote, EpochId,
    GroupId, GroupSummary, LinkPreview, MAX_ATTACHMENTS_PER_MESSAGE, MAX_CHANNEL_NAME_LEN,
    MAX_CHANNELS_PER_GROUP, MAX_EMOTE_NAME_LEN, MAX_EMOTES_PER_GROUP, MAX_GROUP_MEMBERS,
    MAX_GROUP_NAME_LEN, MAX_LINK_PREVIEW_THUMB_BYTES, MAX_MESSAGE_BYTES, MemberRecord, MemberRole,
    MessageId, PeerId, ReactionSummary, ReactionUpdate, ShardKey, SignedCapability,
};

use crate::StateCrdtError;
use crate::crypto::verify_capability_signature;

/// Derives a deterministic 64-bit Loro peer ID from a 32-byte Ed25519 `PeerId`.
pub fn loro_peer_id(peer_id: &PeerId) -> u64 {
    let hash = blake3::hash(peer_id.as_str().as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&hash.as_bytes()[0..8]);
    // Loro allows any u64 peer id except avoiding 0 keeps diagnostics clear.
    u64::from_le_bytes(bytes).max(1)
}

/// Converts a Unix epoch millisecond timestamp to UTC `YYYY-MM` shard suffix
/// using Howard Hinnant's civil-from-days integer algorithm (no chrono dependency).
pub fn year_month_from_timestamp_ms(timestamp_ms: u64) -> String {
    let secs = (timestamp_ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}")
}

/// Most months of history looked up for one channel (50 years), whatever its stored creation date.
const MAX_HISTORY_MONTHS: usize = 600;

/// The UTC `YYYY-MM` before `year_month`.
pub fn previous_year_month(year_month: &str) -> Option<String> {
    let (year, month) = year_month.split_once('-')?;
    let (year, month) = (year.parse::<u32>().ok()?, month.parse::<u32>().ok()?);
    Some(if month <= 1 {
        format!("{:04}-12", year.checked_sub(1)?)
    } else {
        format!("{year:04}-{:02}", month - 1)
    })
}

/// Every UTC `YYYY-MM` from `from_ms` to `to_ms`, newest first. Always holds the month of `to_ms`.
pub fn year_months_between(from_ms: u64, to_ms: u64) -> Vec<String> {
    let first = year_month_from_timestamp_ms(from_ms.min(to_ms));
    let mut months = vec![year_month_from_timestamp_ms(to_ms)];
    while months.len() < MAX_HISTORY_MONTHS
        && let Some(last) = months.last()
        && *last > first
        && let Some(earlier) = previous_year_month(last)
    {
        months.push(earlier);
    }
    months
}

/// Group-level replicated CRDT document holding metadata, channels, members, roles,
/// custom emotes, pinned message IDs, and applied capability IDs.
pub struct GroupCrdtDoc {
    group_id: GroupId,
    doc: LoroDoc,
}

impl GroupCrdtDoc {
    /// Creates an empty group CRDT document bound to `local_peer`.
    pub fn new(group_id: GroupId, local_peer: Option<&PeerId>) -> Self {
        let doc = LoroDoc::new();
        if let Some(peer) = local_peer {
            let _ = doc.set_peer_id(loro_peer_id(peer));
        }
        Self { group_id, doc }
    }

    /// Initializes a brand-new group with genesis metadata and founding `Owner` member.
    pub fn create_genesis(
        group_id: GroupId,
        name: String,
        description: Option<String>,
        owner: MemberRecord,
        created_at_ms: u64,
    ) -> Result<Self, StateCrdtError> {
        if exceeds_char_len(&name, MAX_GROUP_NAME_LEN) {
            return Err(StateCrdtError::InvalidArgument(format!(
                "group name must be {MAX_GROUP_NAME_LEN} characters or fewer"
            )));
        }
        let me = Self::new(group_id.clone(), Some(&owner.peer_id));
        let meta = me.doc.get_map("meta");
        meta.insert("name", name.as_str()).map_err(crdt_err)?;
        if let Some(desc) = &description {
            meta.insert("description", desc.as_str())
                .map_err(crdt_err)?;
        }
        meta.insert("current_epoch", EpochId::INITIAL.value() as i64)
            .map_err(crdt_err)?;
        meta.insert("created_at_ms", created_at_ms as i64)
            .map_err(crdt_err)?;

        let mut founder = owner;
        founder.role = MemberRole::Owner;
        founder.revoked = false;
        founder.revoked_at_ms = None;
        me.put_member(&founder)?;
        me.doc.commit();
        Ok(me)
    }

    /// Loads a group CRDT document from a Loro `ExportMode::Snapshot` byte slice.
    pub fn from_snapshot(
        group_id: GroupId,
        local_peer: Option<&PeerId>,
        snapshot_bytes: &[u8],
    ) -> Result<Self, StateCrdtError> {
        let me = Self::new(group_id, local_peer);
        if !snapshot_bytes.is_empty() {
            me.doc.import(snapshot_bytes).map_err(crdt_err)?;
        }
        Ok(me)
    }

    pub fn group_id(&self) -> &GroupId {
        &self.group_id
    }

    /// Deterministic capability reducer enforcing signatures, role hierarchy,
    /// `MAX_GROUP_MEMBERS == 10`, and revocation.
    ///
    /// Returns `Ok(true)` if the capability was newly applied, or `Ok(false)` if already applied.
    pub fn apply_capability(&self, cap: &SignedCapability) -> Result<bool, StateCrdtError> {
        if cap.group_id != self.group_id {
            return Err(StateCrdtError::InvalidArgument(format!(
                "capability group_id {} does not match {}",
                cap.group_id, self.group_id
            )));
        }
        verify_capability_signature(cap)?;

        let applied = self.doc.get_map("applied_caps");
        if applied.get(&cap.id).is_some() {
            return Ok(false);
        }

        let issuer = self.get_member(&cap.issuer_peer_id).ok_or_else(|| {
            StateCrdtError::Unauthorized(format!(
                "capability issuer {} is not a member of group {}",
                cap.issuer_peer_id, self.group_id
            ))
        })?;
        if issuer.revoked {
            return Err(StateCrdtError::RevokedPeer(issuer.peer_id));
        }

        match &cap.mutation {
            CapabilityMutation::CreateChannel { channel } => {
                if !issuer.role.can_manage_channels() {
                    return Err(StateCrdtError::Unauthorized(
                        "role cannot create channels".into(),
                    ));
                }
                if channel.group_id != self.group_id {
                    return Err(StateCrdtError::InvalidArgument(
                        "channel group_id mismatch".into(),
                    ));
                }
                if channel.name.trim().is_empty()
                    || exceeds_char_len(&channel.name, MAX_CHANNEL_NAME_LEN)
                {
                    return Err(StateCrdtError::InvalidArgument(format!(
                        "channel name must be 1 to {MAX_CHANNEL_NAME_LEN} characters"
                    )));
                }
                if self.get_channel(&channel.id).is_none()
                    && self.list_channels().len() >= MAX_CHANNELS_PER_GROUP
                {
                    return Err(StateCrdtError::InvalidArgument(format!(
                        "channel limit reached (maximum {MAX_CHANNELS_PER_GROUP} channels per group)"
                    )));
                }
                self.put_channel(channel)?;
            }
            CapabilityMutation::DeleteChannel { channel_id } => {
                if !issuer.role.can_manage_channels() {
                    return Err(StateCrdtError::Unauthorized(
                        "role cannot delete channels".into(),
                    ));
                }
                self.doc
                    .get_map("channels")
                    .delete(channel_id.as_str())
                    .map_err(crdt_err)?;
            }
            CapabilityMutation::UpdateChannel {
                channel_id,
                name,
                topic,
                position,
            } => {
                if !issuer.role.can_manage_channels() {
                    return Err(StateCrdtError::Unauthorized(
                        "role cannot update channels".into(),
                    ));
                }
                let mut channel = self.get_channel(channel_id).ok_or_else(|| {
                    StateCrdtError::NotFound(format!("channel {channel_id} not found"))
                })?;
                if let Some(n) = name {
                    if n.trim().is_empty() || exceeds_char_len(n, MAX_CHANNEL_NAME_LEN) {
                        return Err(StateCrdtError::InvalidArgument(format!(
                            "channel name must be 1 to {MAX_CHANNEL_NAME_LEN} characters"
                        )));
                    }
                    channel.name = n.clone();
                }
                if topic.is_some() {
                    channel.topic = topic.clone();
                }
                if let Some(pos) = position {
                    channel.position = *pos;
                }
                self.put_channel(&channel)?;
            }
            CapabilityMutation::SetRole { target_peer, role } => {
                if !issuer.role.can_manage_roles() {
                    return Err(StateCrdtError::Unauthorized(
                        "only Owner can change roles".into(),
                    ));
                }
                let mut target = self.get_member(target_peer).ok_or_else(|| {
                    StateCrdtError::NotFound(format!("member {target_peer} not found"))
                })?;
                if target.revoked {
                    return Err(StateCrdtError::RevokedPeer(target.peer_id));
                }
                target.role = *role;
                self.put_member(&target)?;
            }
            CapabilityMutation::KickAndRevoke {
                target_peer,
                next_epoch,
                ..
            } => {
                let mut target = self.get_member(target_peer).ok_or_else(|| {
                    StateCrdtError::NotFound(format!("member {target_peer} not found"))
                })?;
                if !issuer.role.can_kick(target.role) {
                    return Err(StateCrdtError::Unauthorized(format!(
                        "role {:?} cannot kick {:?}",
                        issuer.role, target.role
                    )));
                }
                let current_epoch = self.current_epoch();
                if *next_epoch <= current_epoch {
                    return Err(StateCrdtError::InvalidArgument(format!(
                        "next_epoch {} must be greater than current_epoch {}",
                        next_epoch, current_epoch
                    )));
                }
                target.revoked = true;
                target.revoked_at_ms = Some(cap.issued_at_ms);
                self.put_member(&target)?;
                self.doc
                    .get_map("meta")
                    .insert("current_epoch", next_epoch.value() as i64)
                    .map_err(crdt_err)?;
            }
            CapabilityMutation::RebindIdentity {
                old_peer,
                new_peer,
                new_x25519_pubkey,
            } => {
                if &issuer.peer_id != old_peer && !issuer.role.can_manage_roles() {
                    return Err(StateCrdtError::Unauthorized(
                        "only the member or Owner can rebind identity".into(),
                    ));
                }
                let mut member = self.get_member(old_peer).ok_or_else(|| {
                    StateCrdtError::NotFound(format!("member {old_peer} not found"))
                })?;
                if old_peer != new_peer {
                    // Check capacity if adding a new distinct active entry isn't replacing old.
                    member.revoked = true;
                    member.revoked_at_ms = Some(cap.issued_at_ms);
                    self.put_member(&member)?;
                    let rebound = MemberRecord {
                        peer_id: new_peer.clone(),
                        x25519_pubkey: new_x25519_pubkey.clone(),
                        revoked: false,
                        revoked_at_ms: None,
                        ..member
                    };
                    self.put_member(&rebound)?;
                } else {
                    member.x25519_pubkey = new_x25519_pubkey.clone();
                    self.put_member(&member)?;
                }
            }
            CapabilityMutation::UpdateGroupMeta {
                name,
                description,
                icon_blob,
            } => {
                if !issuer.role.can_manage_channels() {
                    return Err(StateCrdtError::Unauthorized(
                        "role cannot update group metadata".into(),
                    ));
                }
                let meta = self.doc.get_map("meta");
                if let Some(n) = name {
                    if n.trim().is_empty() || exceeds_char_len(n, MAX_GROUP_NAME_LEN) {
                        return Err(StateCrdtError::InvalidArgument(format!(
                            "group name must be 1 to {MAX_GROUP_NAME_LEN} characters"
                        )));
                    }
                    meta.insert("name", n.as_str()).map_err(crdt_err)?;
                }
                if let Some(d) = description {
                    meta.insert("description", d.as_str()).map_err(crdt_err)?;
                }
                if let Some(b) = icon_blob {
                    meta.insert("icon_blob", b.as_str()).map_err(crdt_err)?;
                }
            }
            CapabilityMutation::AddMember { member } => {
                if !issuer.role.can_create_invite() {
                    return Err(StateCrdtError::Unauthorized(
                        "role cannot add members".into(),
                    ));
                }
                let existing = self.get_member(&member.peer_id);
                let already_active = existing.as_ref().is_some_and(|m| !m.revoked);
                if !already_active && self.active_member_count() >= MAX_GROUP_MEMBERS {
                    return Err(StateCrdtError::MemberLimitExceeded {
                        max: MAX_GROUP_MEMBERS,
                    });
                }
                if let Some(prev) = &existing
                    && prev.revoked
                    && issuer.role != MemberRole::Owner
                {
                    return Err(StateCrdtError::Unauthorized(
                        "only Owner can re-admit a revoked member".into(),
                    ));
                }
                if member.role == MemberRole::Owner && issuer.role != MemberRole::Owner {
                    return Err(StateCrdtError::Unauthorized(
                        "only Owner can add another Owner".into(),
                    ));
                }
                self.put_member(member)?;
            }
        }

        applied
            .insert(&cap.id, cap.issued_at_ms as i64)
            .map_err(crdt_err)?;
        self.doc.commit();
        Ok(true)
    }

    pub fn add_emote(&self, emote: &CustomEmote) -> Result<(), StateCrdtError> {
        if emote.name.trim().is_empty() || exceeds_char_len(&emote.name, MAX_EMOTE_NAME_LEN) {
            return Err(StateCrdtError::InvalidArgument(format!(
                "emote name must be 1 to {MAX_EMOTE_NAME_LEN} characters"
            )));
        }
        let emotes_map = self.doc.get_map("emotes");
        if emotes_map.get(&emote.id).is_none() && self.list_emotes().len() >= MAX_EMOTES_PER_GROUP {
            return Err(StateCrdtError::InvalidArgument(format!(
                "custom emote limit reached (maximum {MAX_EMOTES_PER_GROUP} emotes per group)"
            )));
        }
        let json =
            serde_json::to_string(emote).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        emotes_map
            .insert(&emote.id, json.as_str())
            .map_err(crdt_err)?;
        self.doc.commit();
        Ok(())
    }

    pub fn set_pinned_message(
        &self,
        channel_id: &ChannelId,
        message_id: &MessageId,
        pinned: bool,
    ) -> Result<(), StateCrdtError> {
        let key = format!("{}|{}", channel_id, message_id);
        let pinned_map = self.doc.get_map("pinned");
        if pinned {
            pinned_map.insert(&key, true).map_err(crdt_err)?;
        } else {
            pinned_map.insert(&key, false).map_err(crdt_err)?;
        }
        self.doc.commit();
        Ok(())
    }

    pub fn current_epoch(&self) -> EpochId {
        let meta = self.doc.get_map("meta");
        get_i64(&meta, "current_epoch")
            .map(|v| EpochId(v.max(1) as u64))
            .unwrap_or(EpochId::INITIAL)
    }

    pub fn group_summary(&self) -> GroupSummary {
        let meta = self.doc.get_map("meta");
        let name = get_string(&meta, "name").unwrap_or_else(|| "Untitled Group".into());
        let description = get_string(&meta, "description");
        let icon_blob = get_string(&meta, "icon_blob").map(truongchat_protocol::BlobHash);
        let created_at_ms = get_i64(&meta, "created_at_ms").unwrap_or(0).max(0) as u64;
        GroupSummary {
            id: self.group_id.clone(),
            name,
            description,
            icon_blob,
            current_epoch: self.current_epoch(),
            member_count: self.active_member_count() as u8,
            unread_count: 0,
            mention_count: 0,
            created_at_ms,
        }
    }

    pub fn get_channel(&self, channel_id: &ChannelId) -> Option<ChannelMeta> {
        let map = self.doc.get_map("channels");
        let raw = get_string(&map, channel_id.as_str())?;
        serde_json::from_str(&raw).ok()
    }

    pub fn list_channels(&self) -> Vec<ChannelMeta> {
        let map = self.doc.get_map("channels");
        let mut out = Vec::new();
        map.for_each(|_, val| {
            if let Some(raw) = voc_as_string(&val)
                && let Ok(ch) = serde_json::from_str::<ChannelMeta>(&raw)
            {
                out.push(ch);
            }
        });
        out.sort_by(|a, b| a.position.cmp(&b.position).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub fn get_member(&self, peer_id: &PeerId) -> Option<MemberRecord> {
        let map = self.doc.get_map("members");
        let raw = get_string(&map, peer_id.as_str())?;
        serde_json::from_str(&raw).ok()
    }

    pub fn list_members(&self) -> Vec<MemberRecord> {
        let map = self.doc.get_map("members");
        let mut out = Vec::new();
        map.for_each(|_, val| {
            if let Some(raw) = voc_as_string(&val)
                && let Ok(m) = serde_json::from_str::<MemberRecord>(&raw)
            {
                out.push(m);
            }
        });
        out.sort_by(|a, b| {
            b.role
                .rank()
                .cmp(&a.role.rank())
                .then_with(|| a.peer_id.cmp(&b.peer_id))
        });
        out
    }

    pub fn list_active_members(&self) -> Vec<MemberRecord> {
        self.list_members()
            .into_iter()
            .filter(|m| !m.revoked)
            .collect()
    }

    pub fn active_member_count(&self) -> usize {
        self.list_members()
            .into_iter()
            .filter(|m| !m.revoked)
            .count()
    }

    pub fn revoked_peers(&self) -> BTreeSet<PeerId> {
        self.list_members()
            .into_iter()
            .filter(|m| m.revoked)
            .map(|m| m.peer_id)
            .collect()
    }

    pub fn is_revoked(&self, peer_id: &PeerId) -> bool {
        self.get_member(peer_id).is_some_and(|m| m.revoked)
    }

    pub fn list_emotes(&self) -> Vec<CustomEmote> {
        let map = self.doc.get_map("emotes");
        let mut out = Vec::new();
        map.for_each(|_, val| {
            if let Some(raw) = voc_as_string(&val)
                && let Ok(e) = serde_json::from_str::<CustomEmote>(&raw)
            {
                out.push(e);
            }
        });
        out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub fn list_pinned(&self, channel_id: Option<&ChannelId>) -> Vec<(ChannelId, MessageId)> {
        let map = self.doc.get_map("pinned");
        let mut out = Vec::new();
        map.for_each(|k, val| {
            if voc_as_bool(&val) == Some(true)
                && let Some((ch, msg)) = k.split_once('|')
            {
                let cid = ChannelId::new(ch);
                if channel_id.is_none_or(|f| f == &cid) {
                    out.push((cid, MessageId::new(msg)));
                }
            }
        });
        out.sort();
        out
    }

    pub fn export_snapshot(&self) -> Result<Vec<u8>, StateCrdtError> {
        self.doc.export(ExportMode::Snapshot).map_err(crdt_err)
    }

    pub fn export_version_vector(&self) -> Vec<u8> {
        self.doc.oplog_vv().encode()
    }

    pub fn export_delta_since(&self, remote_vv_bytes: &[u8]) -> Result<Vec<u8>, StateCrdtError> {
        let vv = if remote_vv_bytes.is_empty() {
            VersionVector::default()
        } else {
            VersionVector::decode(remote_vv_bytes).map_err(crdt_err)?
        };
        self.doc
            .export(ExportMode::Updates {
                from: Cow::Borrowed(&vv),
            })
            .map_err(crdt_err)
    }

    pub fn import_delta(&self, bytes: &[u8]) -> Result<(), StateCrdtError> {
        if !bytes.is_empty() {
            self.doc.import(bytes).map_err(crdt_err)?;
        }
        Ok(())
    }

    /// Canonical BLAKE3 hash of converged group state for tests and consistency audits.
    pub fn state_hash(&self) -> [u8; 32] {
        let mut hasher = blake3::Hasher::new();
        let summary = self.group_summary();
        let json = serde_json::to_vec(&(
            summary,
            self.list_channels(),
            self.list_members(),
            self.list_emotes(),
            self.list_pinned(None),
        ))
        .unwrap_or_default();
        hasher.update(&json);
        *hasher.finalize().as_bytes()
    }

    fn put_channel(&self, channel: &ChannelMeta) -> Result<(), StateCrdtError> {
        let json =
            serde_json::to_string(channel).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        self.doc
            .get_map("channels")
            .insert(channel.id.as_str(), json.as_str())
            .map_err(crdt_err)
    }

    fn put_member(&self, member: &MemberRecord) -> Result<(), StateCrdtError> {
        let json =
            serde_json::to_string(member).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        self.doc
            .get_map("members")
            .insert(member.peer_id.as_str(), json.as_str())
            .map_err(crdt_err)
    }
}

/// Monthly-sharded channel CRDT document keyed by `ShardKey { group_id, channel_id, year_month }`.
pub struct ChannelShardDoc {
    shard: ShardKey,
    doc: LoroDoc,
}

impl ChannelShardDoc {
    pub fn new(shard: ShardKey, local_peer: Option<&PeerId>) -> Self {
        let doc = LoroDoc::new();
        if let Some(peer) = local_peer {
            let _ = doc.set_peer_id(loro_peer_id(peer));
        }
        Self { shard, doc }
    }

    pub fn from_snapshot(
        shard: ShardKey,
        local_peer: Option<&PeerId>,
        snapshot_bytes: &[u8],
    ) -> Result<Self, StateCrdtError> {
        let me = Self::new(shard, local_peer);
        if !snapshot_bytes.is_empty() {
            me.doc.import(snapshot_bytes).map_err(crdt_err)?;
        }
        Ok(me)
    }

    pub fn shard(&self) -> &ShardKey {
        &self.shard
    }

    /// Inserts a new chat message using the sparse container schema:
    /// `attachments` is ONLY instantiated when `!msg.attachments.is_empty()`.
    pub fn upsert_message(&self, msg: &ChatMessage) -> Result<(), StateCrdtError> {
        if msg.content.len() > MAX_MESSAGE_BYTES {
            return Err(StateCrdtError::InvalidArgument(format!(
                "message exceeds {MAX_MESSAGE_BYTES} bytes"
            )));
        }
        if msg.attachments.len() > MAX_ATTACHMENTS_PER_MESSAGE {
            return Err(StateCrdtError::InvalidArgument(format!(
                "attachment count exceeds {MAX_ATTACHMENTS_PER_MESSAGE}"
            )));
        }
        if let Some(lp) = &msg.link_preview
            && let Some(thumb) = &lp.thumb_data_url
            && thumb.len() > MAX_LINK_PREVIEW_THUMB_BYTES
        {
            return Err(StateCrdtError::InvalidArgument(format!(
                "link preview thumbnail exceeds {MAX_LINK_PREVIEW_THUMB_BYTES} bytes"
            )));
        }

        let messages = self.doc.get_map("messages");
        let entry = messages
            .ensure_mergeable_map(msg.id.as_str())
            .map_err(crdt_err)?;

        entry.insert("id", msg.id.as_str()).map_err(crdt_err)?;
        entry
            .insert("group_id", msg.group_id.as_str())
            .map_err(crdt_err)?;
        entry
            .insert("channel_id", msg.channel_id.as_str())
            .map_err(crdt_err)?;
        entry
            .insert("author_id", msg.author_id.as_str())
            .map_err(crdt_err)?;
        entry
            .insert("timestamp_ms", msg.timestamp_ms as i64)
            .map_err(crdt_err)?;
        entry
            .insert("content", msg.content.as_str())
            .map_err(crdt_err)?;
        if let Some(edited) = msg.edited_at_ms {
            entry
                .insert("edited_at_ms", edited as i64)
                .map_err(crdt_err)?;
        }
        entry.insert("deleted", msg.deleted).map_err(crdt_err)?;
        if let Some(reply) = &msg.reply_to {
            entry.insert("reply_to", reply.as_str()).map_err(crdt_err)?;
        }
        // Sparse rule: only instantiate `attachments` when non-empty.
        if !msg.attachments.is_empty() {
            let json = serde_json::to_string(&msg.attachments)
                .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
            entry
                .insert("attachments", json.as_str())
                .map_err(crdt_err)?;
        }
        if let Some(lp) = &msg.link_preview {
            let json =
                serde_json::to_string(lp).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
            entry
                .insert("link_preview", json.as_str())
                .map_err(crdt_err)?;
        }
        entry.insert("pinned", msg.pinned).map_err(crdt_err)?;
        self.doc.commit();
        Ok(())
    }

    pub fn edit_message(
        &self,
        message_id: &MessageId,
        new_content: &str,
        edited_at_ms: u64,
    ) -> Result<ChatMessage, StateCrdtError> {
        if new_content.len() > MAX_MESSAGE_BYTES {
            return Err(StateCrdtError::InvalidArgument(format!(
                "message exceeds {MAX_MESSAGE_BYTES} bytes"
            )));
        }
        let messages = self.doc.get_map("messages");
        let Some(ValueOrContainer::Container(c)) = messages.get(message_id.as_str()) else {
            return Err(StateCrdtError::NotFound(format!(
                "message {message_id} not found in shard {}",
                self.shard.storage_key()
            )));
        };
        let entry = c
            .into_map()
            .map_err(|_| StateCrdtError::Crdt("message entry is not a LoroMap container".into()))?;
        entry.insert("content", new_content).map_err(crdt_err)?;
        entry
            .insert("edited_at_ms", edited_at_ms as i64)
            .map_err(crdt_err)?;
        self.doc.commit();
        self.get_message(message_id)
            .ok_or_else(|| StateCrdtError::NotFound(format!("message {message_id} missing")))
    }

    pub fn delete_message(&self, message_id: &MessageId) -> Result<(), StateCrdtError> {
        let messages = self.doc.get_map("messages");
        let Some(ValueOrContainer::Container(c)) = messages.get(message_id.as_str()) else {
            return Err(StateCrdtError::NotFound(format!(
                "message {message_id} not found in shard {}",
                self.shard.storage_key()
            )));
        };
        let entry = c
            .into_map()
            .map_err(|_| StateCrdtError::Crdt("message entry is not a LoroMap container".into()))?;
        entry.insert("deleted", true).map_err(crdt_err)?;
        entry.insert("content", "").map_err(crdt_err)?;
        self.doc.commit();
        Ok(())
    }

    pub fn set_pinned(&self, message_id: &MessageId, pinned: bool) -> Result<(), StateCrdtError> {
        let messages = self.doc.get_map("messages");
        let Some(ValueOrContainer::Container(c)) = messages.get(message_id.as_str()) else {
            return Err(StateCrdtError::NotFound(format!(
                "message {message_id} not found in shard {}",
                self.shard.storage_key()
            )));
        };
        let entry = c
            .into_map()
            .map_err(|_| StateCrdtError::Crdt("message entry is not a LoroMap container".into()))?;
        entry.insert("pinned", pinned).map_err(crdt_err)?;
        self.doc.commit();
        Ok(())
    }

    /// Sparse shard-level reactions map: `"{msg_id}|{emoji}|{peer_id}" -> bool`.
    pub fn set_reaction(&self, update: &ReactionUpdate) -> Result<(), StateCrdtError> {
        let key = reaction_key(&update.message_id, &update.emoji, &update.reactor_id);
        let reactions = self.doc.get_map("reactions");
        reactions.insert(&key, update.added).map_err(crdt_err)?;
        if let Some(emote_id) = &update.emote_id {
            let emotes = self.doc.get_map("reaction_emotes");
            emotes.insert(&key, emote_id.as_str()).map_err(crdt_err)?;
        }
        self.doc.commit();
        Ok(())
    }

    /// Reads a single message with aggregated reactions from this shard.
    pub fn get_message(&self, message_id: &MessageId) -> Option<ChatMessage> {
        let messages = self.doc.get_map("messages");
        let ValueOrContainer::Container(c) = messages.get(message_id.as_str())? else {
            return None;
        };
        let entry = c.into_map().ok()?;
        let mut msg = read_message_map(&entry)?;
        let all_reactions = self.collect_reactions();
        if let Some(r) = all_reactions.get(&msg.id) {
            msg.reactions = r.clone();
        }
        Some(msg)
    }

    /// Lists all messages in this shard ordered chronologically with aggregated reactions.
    pub fn list_messages(&self) -> Vec<ChatMessage> {
        let reactions = self.collect_reactions();
        let messages = self.doc.get_map("messages");
        let mut out = Vec::new();
        messages.for_each(|_, voc| {
            if let ValueOrContainer::Container(c) = voc
                && let Ok(entry) = c.into_map()
                && let Some(mut msg) = read_message_map(&entry)
            {
                if let Some(r) = reactions.get(&msg.id) {
                    msg.reactions = r.clone();
                }
                out.push(msg);
            }
        });
        out.sort_by(|a, b| {
            a.timestamp_ms
                .cmp(&b.timestamp_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// Fast active-month export (`ExportMode::Snapshot`) for ~2 ms cold open.
    pub fn export_snapshot(&self) -> Result<Vec<u8>, StateCrdtError> {
        self.doc.export(ExportMode::Snapshot).map_err(crdt_err)
    }

    /// Freezes a past month into gzip-compressed Loro `ExportMode::ShallowSnapshot` archive bytes
    /// suitable for storing/swarming via `iroh-blobs`.
    pub fn export_archived_shallow_snapshot(&self) -> Result<Vec<u8>, StateCrdtError> {
        let frontiers = self.doc.oplog_frontiers();
        let raw = self
            .doc
            .export(ExportMode::ShallowSnapshot(Cow::Owned(frontiers)))
            .map_err(crdt_err)?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&raw)?;
        Ok(encoder.finish()?)
    }

    /// Restores a frozen past-month shard from gzip-compressed `ShallowSnapshot` archive bytes.
    pub fn from_archived_shallow_snapshot(
        shard: ShardKey,
        local_peer: Option<&PeerId>,
        compressed: &[u8],
    ) -> Result<Self, StateCrdtError> {
        /// Safety cap when decompressing a frozen `.archive.gz` shallow snapshot (256 MiB).
        const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
        let mut decoder = GzDecoder::new(compressed).take(MAX_DECOMPRESSED_ARCHIVE_BYTES + 1);
        let mut raw = Vec::new();
        decoder.read_to_end(&mut raw)?;
        if (raw.len() as u64) > MAX_DECOMPRESSED_ARCHIVE_BYTES {
            return Err(StateCrdtError::Codec(
                "decompressed archived shard snapshot exceeds safety cap".into(),
            ));
        }
        let me = Self::new(shard, local_peer);
        if !raw.is_empty() {
            me.doc.import(&raw).map_err(crdt_err)?;
        }
        Ok(me)
    }

    /// 1-RTT anti-entropy: export this shard's `VersionVector`.
    pub fn export_version_vector(&self) -> Vec<u8> {
        self.doc.oplog_vv().encode()
    }

    /// 1-RTT anti-entropy: compute CRDT updates missing from `remote_vv_bytes`.
    pub fn export_delta_since(&self, remote_vv_bytes: &[u8]) -> Result<Vec<u8>, StateCrdtError> {
        let vv = if remote_vv_bytes.is_empty() {
            VersionVector::default()
        } else {
            VersionVector::decode(remote_vv_bytes).map_err(crdt_err)?
        };
        // An archived month has dropped its older edits, so a peer without them needs all of it.
        if self.doc.is_shallow() && !vv.includes_vv(&self.doc.shallow_since_vv().to_vv()) {
            return self.export_snapshot();
        }
        self.doc
            .export(ExportMode::Updates {
                from: Cow::Borrowed(&vv),
            })
            .map_err(crdt_err)
    }

    /// Whether this shard already holds every change that `other` holds.
    pub fn includes(&self, other: &Self) -> bool {
        self.doc.oplog_vv().includes_vv(&other.doc.oplog_vv())
    }

    /// Idempotently merges a delta (or snapshot) received from a peer.
    pub fn import_delta(&self, delta_bytes: &[u8]) -> Result<(), StateCrdtError> {
        if !delta_bytes.is_empty() {
            self.doc.import(delta_bytes).map_err(crdt_err)?;
        }
        Ok(())
    }

    /// Returns a canonical BLAKE3 hash of the converged shard state for testing.
    pub fn state_hash(&self) -> [u8; 32] {
        let messages = self.list_messages();
        let json = serde_json::to_vec(&messages).unwrap_or_default();
        *blake3::hash(&json).as_bytes()
    }

    /// Returns whether the sparse `attachments` key exists on `message_id`.
    pub fn has_attachments_field(&self, message_id: &MessageId) -> bool {
        let messages = self.doc.get_map("messages");
        if let Some(ValueOrContainer::Container(c)) = messages.get(message_id.as_str())
            && let Ok(entry) = c.into_map()
        {
            return entry.get("attachments").is_some();
        }
        false
    }

    fn collect_reactions(&self) -> BTreeMap<MessageId, Vec<ReactionSummary>> {
        let reactions = self.doc.get_map("reactions");
        let emote_map = self.doc.get_map("reaction_emotes");
        let mut grouped: BTreeMap<(MessageId, String), (Option<String>, BTreeSet<PeerId>)> =
            BTreeMap::new();

        reactions.for_each(|k, val| {
            if voc_as_bool(&val) != Some(true) {
                return;
            }
            let mut parts = k.splitn(3, '|');
            let (Some(mid), Some(emoji), Some(peer)) = (parts.next(), parts.next(), parts.next())
            else {
                return;
            };
            let emote_id = get_string(&emote_map, k);
            let entry = grouped
                .entry((MessageId::new(mid), emoji.to_owned()))
                .or_insert_with(|| (None, BTreeSet::new()));
            if entry.0.is_none() && emote_id.is_some() {
                entry.0 = emote_id;
            }
            entry.1.insert(PeerId(peer.to_owned()));
        });

        let mut per_msg: BTreeMap<MessageId, Vec<ReactionSummary>> = BTreeMap::new();
        for ((mid, emoji), (emote_id, reactors)) in grouped {
            if !reactors.is_empty() {
                per_msg.entry(mid).or_default().push(ReactionSummary {
                    emoji,
                    emote_id,
                    reactors: reactors.into_iter().collect(),
                });
            }
        }
        per_msg
    }
}

fn reaction_key(msg_id: &MessageId, emoji: &str, peer_id: &PeerId) -> String {
    format!("{msg_id}|{emoji}|{peer_id}")
}

fn read_message_map(entry: &LoroMap) -> Option<ChatMessage> {
    let id = MessageId::new(get_string(entry, "id")?);
    let group_id = GroupId::new(get_string(entry, "group_id")?);
    let channel_id = ChannelId::new(get_string(entry, "channel_id")?);
    let author_id = PeerId(get_string(entry, "author_id")?);
    let timestamp_ms = get_i64(entry, "timestamp_ms").unwrap_or(0).max(0) as u64;
    let content = get_string(entry, "content").unwrap_or_default();
    let edited_at_ms = get_i64(entry, "edited_at_ms").map(|v| v.max(0) as u64);
    let deleted = get_bool(entry, "deleted").unwrap_or(false);
    let reply_to = get_string(entry, "reply_to").map(MessageId::new);
    let attachments: Vec<AttachmentMeta> = get_string(entry, "attachments")
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let link_preview: Option<LinkPreview> =
        get_string(entry, "link_preview").and_then(|s| serde_json::from_str(&s).ok());
    let pinned = get_bool(entry, "pinned").unwrap_or(false);

    Some(ChatMessage {
        id,
        group_id,
        channel_id,
        author_id,
        timestamp_ms,
        content,
        edited_at_ms,
        deleted,
        reply_to,
        attachments,
        link_preview,
        reactions: Vec::new(),
        pinned,
    })
}

fn get_string(map: &LoroMap, key: &str) -> Option<String> {
    voc_as_string(&map.get(key)?)
}

fn get_i64(map: &LoroMap, key: &str) -> Option<i64> {
    match map.get(key)?.into_value().ok()? {
        LoroValue::I64(v) => Some(v),
        LoroValue::Double(d) => Some(d as i64),
        _ => None,
    }
}

fn get_bool(map: &LoroMap, key: &str) -> Option<bool> {
    voc_as_bool(&map.get(key)?)
}

fn voc_as_string(voc: &ValueOrContainer) -> Option<String> {
    match voc.clone().into_value().ok()? {
        LoroValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

fn voc_as_bool(voc: &ValueOrContainer) -> Option<bool> {
    match voc.clone().into_value().ok()? {
        LoroValue::Bool(b) => Some(b),
        _ => None,
    }
}

fn exceeds_char_len(s: &str, max_chars: usize) -> bool {
    s.chars().count() > max_chars || s.len() > max_chars.saturating_mul(4)
}

fn crdt_err(e: impl std::fmt::Display) -> StateCrdtError {
    StateCrdtError::Crdt(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::sign_capability;
    use crate::identity::LocalIdentity;
    use truongchat_protocol::{BlobHash, ChannelKind, DeviceId, UserProfile};

    #[test]
    fn resource_bounds_enforced_in_group_crdt_doc() {
        let owner_id = LocalIdentity::generate(DeviceId::generate());
        let gid = GroupId::generate();
        let owner = MemberRecord {
            peer_id: owner_id.peer_id(),
            x25519_pubkey: owner_id.x25519_pubkey(),
            role: MemberRole::Owner,
            profile: UserProfile::default(),
            joined_at_ms: 1_000,
            revoked: false,
            revoked_at_ms: None,
            devices: Vec::new(),
        };

        // Oversized group name rejected at genesis.
        assert!(
            GroupCrdtDoc::create_genesis(
                gid.clone(),
                "g".repeat(MAX_GROUP_NAME_LEN + 1),
                None,
                owner.clone(),
                1_000,
            )
            .is_err()
        );

        let doc = GroupCrdtDoc::create_genesis(gid.clone(), "Squad".into(), None, owner, 1_000)
            .expect("valid genesis");

        // Oversized channel name rejected.
        let bad_ch = ChannelMeta {
            id: ChannelId::generate(),
            group_id: gid.clone(),
            name: "c".repeat(MAX_CHANNEL_NAME_LEN + 1),
            topic: None,
            kind: ChannelKind::Text,
            position: 0,
            created_at_ms: 1_000,
            archived: false,
        };
        let bad_cap = sign_capability(
            &owner_id,
            "cap-bad-ch".into(),
            gid.clone(),
            EpochId::INITIAL,
            1_001,
            CapabilityMutation::CreateChannel { channel: bad_ch },
        )
        .unwrap();
        assert!(doc.apply_capability(&bad_cap).is_err());

        // Exactly MAX_CHANNELS_PER_GROUP allowed; 51st rejected.
        for i in 0..MAX_CHANNELS_PER_GROUP {
            let ch = ChannelMeta {
                id: ChannelId::generate(),
                group_id: gid.clone(),
                name: format!("ch-{i}"),
                topic: None,
                kind: ChannelKind::Text,
                position: i as u32,
                created_at_ms: 1_000 + i as u64,
                archived: false,
            };
            let cap = sign_capability(
                &owner_id,
                format!("cap-ch-{i}"),
                gid.clone(),
                EpochId::INITIAL,
                1_002 + i as u64,
                CapabilityMutation::CreateChannel { channel: ch },
            )
            .unwrap();
            assert!(doc.apply_capability(&cap).unwrap());
        }
        let extra_ch = ChannelMeta {
            id: ChannelId::generate(),
            group_id: gid.clone(),
            name: "overflow".into(),
            topic: None,
            kind: ChannelKind::Text,
            position: MAX_CHANNELS_PER_GROUP as u32,
            created_at_ms: 2_000,
            archived: false,
        };
        let extra_cap = sign_capability(
            &owner_id,
            "cap-ch-overflow".into(),
            gid.clone(),
            EpochId::INITIAL,
            2_000,
            CapabilityMutation::CreateChannel { channel: extra_ch },
        )
        .unwrap();
        assert!(doc.apply_capability(&extra_cap).is_err());

        // Exactly MAX_EMOTES_PER_GROUP allowed; 101st rejected.
        for i in 0..MAX_EMOTES_PER_GROUP {
            let emote = CustomEmote {
                id: format!("emote-{i}"),
                group_id: gid.clone(),
                name: format!("e{i}"),
                blob_hash: BlobHash::from_bytes([i as u8; 32]),
                animated: false,
                mime_type: "image/png".into(),
                uploader_id: owner_id.peer_id(),
                created_at_ms: 1_000 + i as u64,
            };
            assert!(doc.add_emote(&emote).is_ok());
        }
        let extra_emote = CustomEmote {
            id: "emote-overflow".into(),
            group_id: gid,
            name: "overflow".into(),
            blob_hash: BlobHash::from_bytes([0xff; 32]),
            animated: false,
            mime_type: "image/png".into(),
            uploader_id: owner_id.peer_id(),
            created_at_ms: 2_000,
        };
        assert!(doc.add_emote(&extra_emote).is_err());
    }
}
