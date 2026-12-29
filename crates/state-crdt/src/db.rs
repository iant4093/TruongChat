//! SQLite WAL + FTS5 derived read store for instant queries, BM25 full-text search,
//! epoch key persistence, and LRU blob quota accounting.

use std::collections::BTreeMap;
use std::path::Path;

use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use truongchat_protocol::{
    AttachmentMeta, BlobHash, ChannelId, ChannelKind, ChannelMeta, ChatMessage, CustomEmote,
    DeviceRecord, EpochId, EpochKeyBundle, GroupId, GroupSummary, LinkPreview, MemberRecord,
    MemberRole, MessageId, PeerId, PeerSafetyNumber, ReactionSummary, ReactionUpdate, SearchResult,
    UserProfile, X25519PublicKey,
};

use crate::StateCrdtError;
use crate::app_lock::{StorageKey, restrict_file_permissions};
use crate::crypto::{EpochKey, compute_safety_number, constant_time_eq};
use crate::now_ms;

/// Metadata record for a cached content-addressed blob managed by LRU quota GC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobCacheEntry {
    pub hash: BlobHash,
    pub group_id: GroupId,
    pub size_bytes: u64,
    pub last_accessed_ms: u64,
    pub pinned: bool,
}

/// Persisted peer endpoint record enabling automatic gossip rejoin, anti-entropy catch-up,
/// and cross-peer blob seeder fallback after app restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownPeerRecord {
    pub group_id: GroupId,
    pub peer_id: PeerId,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub last_seen_ms: u64,
}

/// Thread-safe SQLite WAL + FTS5 database handle.
///
/// When opened with a [`StorageKey`], sensitive columns are encrypted at rest with `TCAT`
/// (`ChaCha20-Poly1305`) and FTS5 lives strictly inside an attached `:memory:` database
/// (`mem_fts.messages_fts`) so zero plaintext ever touches disk.
pub struct StateDb {
    conn: Mutex<Connection>,
    storage_key: Option<StorageKey>,
}

impl Drop for StateDb {
    fn drop(&mut self) {
        let conn = self.conn.get_mut();
        let _ = run_incremental_vacuum(conn, Some(200));
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
}

/// File name of the message database inside the daemon's data folder.
pub const DB_FILENAME: &str = "truongchat.db";

/// What a key can do with the chats already saved in a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SavedData {
    /// Nothing there needs a key (a new or empty database, or one from before encryption).
    NotEncrypted,
    Opens,
    NeedsOtherKey,
}

/// Checks `key` against the database at `path` without creating or changing anything in it.
pub(crate) fn inspect_saved_data(
    path: &Path,
    key: Option<&StorageKey>,
) -> Result<SavedData, StateCrdtError> {
    if !path.is_file() {
        return Ok(SavedData::NotEncrypted);
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")?;
    let has_tables = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'groups'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    // A key nobody has can only "open" a database that holds nothing encrypted.
    let fits = |key: &StorageKey| match verify_encryption_key_against_sample(&conn, key) {
        Ok(()) => Ok(true),
        Err(StateCrdtError::Crypto(_)) => Ok(false),
        Err(err) => Err(err),
    };
    if !has_tables || has_unencrypted_legacy_rows(&conn)? || fits(&StorageKey::generate())? {
        return Ok(SavedData::NotEncrypted);
    }
    Ok(match key {
        Some(key) if fits(key)? => SavedData::Opens,
        _ => SavedData::NeedsOtherKey,
    })
}

impl StateDb {
    /// Opens (or creates) a WAL-mode SQLite database at `path` (legacy unencrypted mode).
    pub fn open(path: &Path) -> Result<Self, StateCrdtError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init_conn(conn, None)
    }

    /// Opens (or creates) an encrypted-at-rest WAL-mode SQLite database at `path`.
    ///
    /// Sensitive columns are AEAD-encrypted with `storage_key`, any legacy plaintext rows or
    /// on-disk `main.messages_fts` index are migrated and vacuumed in place, and full-text search
    /// runs exclusively in an attached `:memory:` FTS5 database.
    pub fn open_encrypted(path: &Path, storage_key: StorageKey) -> Result<Self, StateCrdtError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        restrict_file_permissions(path);
        Self::init_conn(conn, Some(storage_key))
    }

    /// Opens an in-memory SQLite database with FTS5 enabled (ideal for tests).
    pub fn open_in_memory() -> Result<Self, StateCrdtError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn, None)
    }

    /// Opens an in-memory SQLite database with column encryption and `:memory:` FTS5 enabled.
    pub fn open_in_memory_encrypted(storage_key: StorageKey) -> Result<Self, StateCrdtError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn, Some(storage_key))
    }

    /// Alias for [`Self::open_in_memory_encrypted`].
    pub fn in_memory_encrypted(storage_key: StorageKey) -> Result<Self, StateCrdtError> {
        Self::open_in_memory_encrypted(storage_key)
    }

    /// Returns `true` when this database encrypts sensitive columns at rest and keeps FTS5 in RAM.
    pub fn is_encrypted(&self) -> bool {
        self.storage_key.is_some()
    }

    fn init_conn(
        mut conn: Connection,
        storage_key: Option<StorageKey>,
    ) -> Result<Self, StateCrdtError> {
        // Must be set before any tables are created so new DB files physically shrink on vacuum.
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA journal_size_limit = 16777216;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;
             PRAGMA mmap_size = 67108864;",
        )?;
        conn.execute_batch(SCHEMA_SQL)?;

        if let Some(ref key) = storage_key {
            conn.execute_batch("PRAGMA secure_delete = ON;")?;
            migrate_to_encrypted_and_drop_disk_fts(&mut conn, key)?;
            verify_encryption_key_against_sample(&conn, key)?;
            attach_and_populate_memory_fts(&mut conn, key)?;
        } else {
            migrate_messages_fts_if_needed(&conn)?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
            storage_key,
        })
    }

    pub fn upsert_group(&self, group: &GroupSummary) -> Result<(), StateCrdtError> {
        let (name, description) = match &self.storage_key {
            Some(key) => (
                key.encrypt_text_at_rest(&aad_group_name(group.id.as_str()), &group.name)?,
                key.encrypt_opt_text_at_rest(
                    &aad_group_desc(group.id.as_str()),
                    group.description.as_deref(),
                )?,
            ),
            None => (group.name.clone(), group.description.clone()),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO groups (id, name, description, icon_blob, current_epoch, member_count, unread_count, mention_count, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               description = excluded.description,
               icon_blob = excluded.icon_blob,
               current_epoch = excluded.current_epoch,
               member_count = excluded.member_count,
               unread_count = excluded.unread_count,
               mention_count = excluded.mention_count",
            params![
                group.id.as_str(),
                name,
                description,
                group.icon_blob.as_ref().map(BlobHash::as_str),
                group.current_epoch.value() as i64,
                group.member_count as i64,
                group.unread_count as i64,
                group.mention_count as i64,
                group.created_at_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_group(&self, group_id: &GroupId) -> Result<Option<GroupSummary>, StateCrdtError> {
        let conn = self.conn.lock();
        let raw = conn
            .query_row(
                "SELECT id, name, description, icon_blob, current_epoch, member_count, unread_count, mention_count, created_at_ms
                 FROM groups WHERE id = ?1",
                params![group_id.as_str()],
                read_raw_group,
            )
            .optional()?;
        raw.map(|g| decrypt_group_row(g, self.storage_key.as_ref()))
            .transpose()
    }

    pub fn list_groups(&self) -> Result<Vec<GroupSummary>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, icon_blob, current_epoch, member_count, unread_count, mention_count, created_at_ms
             FROM groups ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([], read_raw_group)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|g| decrypt_group_row(g, self.storage_key.as_ref()))
            .collect()
    }

    pub fn delete_group(&self, group_id: &GroupId) -> Result<(), StateCrdtError> {
        let encrypted = self.storage_key.is_some();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "SELECT rowid, content, author_id, group_id, channel_id, id
                 FROM messages WHERE group_id = ?1 AND deleted = 0",
            )?;
            let rows = stmt
                .query_map(params![group_id.as_str()], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (rid, content, author_id, gid, cid, mid) in rows {
                if encrypted || !content.trim().is_empty() {
                    fts_delete_entry(&tx, encrypted, rid, &content, &author_id, &gid, &cid, &mid)?;
                }
            }
        }
        tx.execute(
            "DELETE FROM groups WHERE id = ?1",
            params![group_id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_channel(&self, channel: &ChannelMeta) -> Result<(), StateCrdtError> {
        let (name, topic) = match &self.storage_key {
            Some(key) => (
                key.encrypt_text_at_rest(&aad_channel_name(channel.id.as_str()), &channel.name)?,
                key.encrypt_opt_text_at_rest(
                    &aad_channel_topic(channel.id.as_str()),
                    channel.topic.as_deref(),
                )?,
            ),
            None => (channel.name.clone(), channel.topic.clone()),
        };
        let conn = self.conn.lock();
        let kind_str = match channel.kind {
            ChannelKind::Text => "text",
            ChannelKind::Voice => "voice",
        };
        conn.execute(
            "INSERT INTO channels (id, group_id, name, topic, kind, position, created_at_ms, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               topic = excluded.topic,
               kind = excluded.kind,
               position = excluded.position,
               archived = excluded.archived",
            params![
                channel.id.as_str(),
                channel.group_id.as_str(),
                name,
                topic,
                kind_str,
                channel.position as i64,
                channel.created_at_ms as i64,
                channel.archived as i64,
            ],
        )?;
        Ok(())
    }

    pub fn delete_channel(&self, channel_id: &ChannelId) -> Result<(), StateCrdtError> {
        let encrypted = self.storage_key.is_some();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "SELECT rowid, content, author_id, group_id, channel_id, id
                 FROM messages WHERE channel_id = ?1 AND deleted = 0",
            )?;
            let rows = stmt
                .query_map(params![channel_id.as_str()], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (rid, content, author_id, gid, cid, mid) in rows {
                if encrypted || !content.trim().is_empty() {
                    fts_delete_entry(&tx, encrypted, rid, &content, &author_id, &gid, &cid, &mid)?;
                }
            }
        }
        tx.execute(
            "DELETE FROM messages WHERE channel_id = ?1",
            params![channel_id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM channels WHERE id = ?1",
            params![channel_id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_channels(&self, group_id: &GroupId) -> Result<Vec<ChannelMeta>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, group_id, name, topic, kind, position, created_at_ms, archived
             FROM channels WHERE group_id = ?1 ORDER BY position ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![group_id.as_str()], |row| {
                let kind_str: String = row.get(4)?;
                let kind = if kind_str == "voice" {
                    ChannelKind::Voice
                } else {
                    ChannelKind::Text
                };
                Ok(ChannelMeta {
                    id: ChannelId::new(row.get::<_, String>(0)?),
                    group_id: GroupId::new(row.get::<_, String>(1)?),
                    name: row.get(2)?,
                    topic: row.get(3)?,
                    kind,
                    position: row.get::<_, i64>(5)? as u32,
                    created_at_ms: row.get::<_, i64>(6)? as u64,
                    archived: row.get::<_, i64>(7)? != 0,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(ref key) = self.storage_key {
            rows.into_iter()
                .map(|mut ch| {
                    ch.name =
                        key.decrypt_text_at_rest(&aad_channel_name(ch.id.as_str()), &ch.name)?;
                    ch.topic =
                        key.decrypt_opt_text_at_rest(&aad_channel_topic(ch.id.as_str()), ch.topic)?;
                    Ok(ch)
                })
                .collect()
        } else {
            Ok(rows)
        }
    }

    pub fn upsert_member(
        &self,
        group_id: &GroupId,
        member: &MemberRecord,
    ) -> Result<(), StateCrdtError> {
        let raw_profile_json = serde_json::to_string(&member.profile)
            .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        let raw_devices_json = serde_json::to_string(&member.devices)
            .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        let (profile_json, devices_json) = match &self.storage_key {
            Some(key) => (
                key.encrypt_text_at_rest(
                    &aad_member_profile(group_id.as_str(), member.peer_id.as_str()),
                    &raw_profile_json,
                )?,
                key.encrypt_text_at_rest(
                    &aad_member_devices(group_id.as_str(), member.peer_id.as_str()),
                    &raw_devices_json,
                )?,
            ),
            None => (raw_profile_json, raw_devices_json),
        };
        let role_str = role_to_str(member.role);

        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO members (group_id, peer_id, x25519_pubkey, role, profile_json, joined_at_ms, revoked, revoked_at_ms, devices_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(group_id, peer_id) DO UPDATE SET
               x25519_pubkey = excluded.x25519_pubkey,
               role = excluded.role,
               profile_json = excluded.profile_json,
               revoked = excluded.revoked,
               revoked_at_ms = excluded.revoked_at_ms,
               devices_json = excluded.devices_json",
            params![
                group_id.as_str(),
                member.peer_id.as_str(),
                member.x25519_pubkey.as_str(),
                role_str,
                profile_json,
                member.joined_at_ms as i64,
                member.revoked as i64,
                member.revoked_at_ms.map(|v| v as i64),
                devices_json,
            ],
        )?;
        Ok(())
    }

    pub fn list_members(&self, group_id: &GroupId) -> Result<Vec<MemberRecord>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT peer_id, x25519_pubkey, role, profile_json, joined_at_ms, revoked, revoked_at_ms, devices_json
             FROM members WHERE group_id = ?1 ORDER BY joined_at_ms ASC, peer_id ASC",
        )?;
        let rows = stmt
            .query_map(params![group_id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)? as u64,
                    row.get::<_, i64>(5)? != 0,
                    row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
                    row.get::<_, String>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let gid = group_id.as_str();
        rows.into_iter()
            .map(
                |(
                    peer_id,
                    x25519_pubkey,
                    role_str,
                    profile_raw,
                    joined_at_ms,
                    revoked,
                    revoked_at_ms,
                    devices_raw,
                )| {
                    let (profile_json, devices_json) = match &self.storage_key {
                        Some(key) => (
                            key.decrypt_text_at_rest(
                                &aad_member_profile(gid, &peer_id),
                                &profile_raw,
                            )?,
                            key.decrypt_text_at_rest(
                                &aad_member_devices(gid, &peer_id),
                                &devices_raw,
                            )?,
                        ),
                        None => (profile_raw, devices_raw),
                    };
                    let profile: UserProfile =
                        serde_json::from_str(&profile_json).unwrap_or_default();
                    let devices: Vec<DeviceRecord> =
                        serde_json::from_str(&devices_json).unwrap_or_default();
                    Ok(MemberRecord {
                        peer_id: PeerId(peer_id),
                        x25519_pubkey: X25519PublicKey(x25519_pubkey),
                        role: str_to_role(&role_str),
                        profile,
                        joined_at_ms,
                        revoked,
                        revoked_at_ms,
                        devices,
                    })
                },
            )
            .collect()
    }

    /// Inserts or updates a chat message and keeps `messages_fts` strictly synchronized.
    pub fn upsert_message(&self, msg: &ChatMessage) -> Result<(), StateCrdtError> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        upsert_message_on_conn(&tx, msg, self.storage_key.as_ref())?;
        tx.commit()?;
        Ok(())
    }

    /// Inserts or updates a batch of chat messages inside a single SQLite transaction.
    pub fn upsert_messages_batch(&self, msgs: &[ChatMessage]) -> Result<(), StateCrdtError> {
        if msgs.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        for msg in msgs {
            upsert_message_on_conn(&tx, msg, self.storage_key.as_ref())?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_message_deleted(&self, message_id: &MessageId) -> Result<(), StateCrdtError> {
        let encrypted = self.storage_key.is_some();
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let existing: Option<(i64, String, String, String, String, String, i64)> = tx
            .query_row(
                "SELECT rowid, content, author_id, group_id, channel_id, id, deleted
                 FROM messages WHERE id = ?1",
                params![message_id.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        if let Some((
            rid,
            old_content,
            old_author_id,
            old_group_id,
            old_channel_id,
            old_id,
            old_deleted,
        )) = existing
            && old_deleted == 0
            && (encrypted || !old_content.trim().is_empty())
        {
            fts_delete_entry(
                &tx,
                encrypted,
                rid,
                &old_content,
                &old_author_id,
                &old_group_id,
                &old_channel_id,
                &old_id,
            )?;
        }
        let empty_content = match &self.storage_key {
            Some(key) => key.encrypt_text_at_rest(&aad_msg_content(message_id.as_str()), "")?,
            None => String::new(),
        };
        tx.execute(
            "UPDATE messages SET deleted = 1, content = ?1 WHERE id = ?2",
            params![empty_content, message_id.as_str()],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn set_reaction(&self, update: &ReactionUpdate) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        if update.added {
            conn.execute(
                "INSERT INTO reactions (group_id, channel_id, message_id, emoji, emote_id, reactor_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(message_id, emoji, reactor_id) DO UPDATE SET emote_id = excluded.emote_id",
                params![
                    update.group_id.as_str(),
                    update.channel_id.as_str(),
                    update.message_id.as_str(),
                    update.emoji,
                    update.emote_id,
                    update.reactor_id.as_str(),
                ],
            )?;
        } else {
            conn.execute(
                "DELETE FROM reactions WHERE message_id = ?1 AND emoji = ?2 AND reactor_id = ?3",
                params![
                    update.message_id.as_str(),
                    update.emoji,
                    update.reactor_id.as_str(),
                ],
            )?;
        }
        Ok(())
    }

    pub fn set_pinned(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        message_id: &MessageId,
        pinned: bool,
        pinned_at_ms: u64,
    ) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE messages SET pinned = ?1 WHERE id = ?2",
            params![pinned as i64, message_id.as_str()],
        )?;
        if pinned {
            conn.execute(
                "INSERT INTO pinned_messages (group_id, channel_id, message_id, pinned_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(group_id, message_id) DO UPDATE SET pinned_at_ms = excluded.pinned_at_ms",
                params![
                    group_id.as_str(),
                    channel_id.as_str(),
                    message_id.as_str(),
                    pinned_at_ms as i64,
                ],
            )?;
        } else {
            conn.execute(
                "DELETE FROM pinned_messages WHERE group_id = ?1 AND message_id = ?2",
                params![group_id.as_str(), message_id.as_str()],
            )?;
        }
        Ok(())
    }

    pub fn get_message(
        &self,
        message_id: &MessageId,
    ) -> Result<Option<ChatMessage>, StateCrdtError> {
        let conn = self.conn.lock();
        let raw = conn
            .query_row(
                "SELECT id, group_id, channel_id, author_id, timestamp_ms, content, edited_at_ms, deleted, reply_to, attachments_json, link_preview_json, pinned
                 FROM messages WHERE id = ?1",
                params![message_id.as_str()],
                read_raw_message,
            )
            .optional()?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let mut msg = decrypt_message_row(raw, self.storage_key.as_ref())?;
        msg.reactions = load_reactions_for_messages(&conn, std::slice::from_ref(&msg.id))?
            .remove(&msg.id)
            .unwrap_or_default();
        Ok(Some(msg))
    }

    /// Queries paginated messages in chronological order (`oldest -> newest`),
    /// returning `(messages, has_more)`.
    pub fn get_messages(
        &self,
        group_id: &GroupId,
        channel_id: &ChannelId,
        before_timestamp_ms: Option<u64>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), StateCrdtError> {
        let fetch_limit = (limit.max(1) as i64) + 1;
        let conn = self.conn.lock();
        let mut raw_msgs = if let Some(before) = before_timestamp_ms {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, channel_id, author_id, timestamp_ms, content, edited_at_ms, deleted, reply_to, attachments_json, link_preview_json, pinned
                 FROM messages
                 WHERE group_id = ?1 AND channel_id = ?2 AND timestamp_ms < ?3
                 ORDER BY timestamp_ms DESC, id DESC
                 LIMIT ?4",
            )?;
            stmt.query_map(
                params![
                    group_id.as_str(),
                    channel_id.as_str(),
                    before as i64,
                    fetch_limit
                ],
                read_raw_message,
            )?
            .collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, channel_id, author_id, timestamp_ms, content, edited_at_ms, deleted, reply_to, attachments_json, link_preview_json, pinned
                 FROM messages
                 WHERE group_id = ?1 AND channel_id = ?2
                 ORDER BY timestamp_ms DESC, id DESC
                 LIMIT ?3",
            )?;
            stmt.query_map(
                params![group_id.as_str(), channel_id.as_str(), fetch_limit],
                read_raw_message,
            )?
            .collect::<Result<Vec<_>, _>>()?
        };

        let has_more = raw_msgs.len() as i64 > limit.max(1) as i64;
        if has_more {
            raw_msgs.pop();
        }
        raw_msgs.reverse();

        let mut msgs: Vec<ChatMessage> = raw_msgs
            .into_iter()
            .map(|r| decrypt_message_row(r, self.storage_key.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let ids: Vec<MessageId> = msgs.iter().map(|m| m.id.clone()).collect();
        let mut reactions_map = load_reactions_for_messages(&conn, &ids)?;
        for m in &mut msgs {
            if let Some(r) = reactions_map.remove(&m.id) {
                m.reactions = r;
            }
        }
        Ok((msgs, has_more))
    }

    /// Full-text search powered by SQLite FTS5 `bm25` ranking and highlighted snippets.
    ///
    /// When encrypted, queries strictly against the attached `:memory:` `mem_fts.messages_fts`
    /// index so zero plaintext search terms or tokens ever hit disk.
    pub fn search_messages(
        &self,
        group_id: &GroupId,
        channel_id: Option<&ChannelId>,
        query: &str,
        limit: u32,
    ) -> Result<Vec<SearchResult>, StateCrdtError> {
        let fts_query = sanitize_fts_query(query);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.conn.lock();
        let max_rows = limit.max(1) as i64;
        let encrypted = self.storage_key.is_some();
        let mut raw_hits: Vec<(RawMessageRow, String, f64)> = match (encrypted, channel_id) {
            (true, Some(ch)) => {
                let mut stmt = conn.prepare(
                    "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned,
                            snippet(messages_fts, 0, '', '', '…', 16),
                            bm25(messages_fts)
                     FROM mem_fts.messages_fts
                     JOIN main.messages m ON m.rowid = mem_fts.messages_fts.rowid
                     WHERE messages_fts MATCH ?1 AND m.group_id = ?2 AND m.channel_id = ?3 AND m.deleted = 0
                     ORDER BY bm25(messages_fts) ASC, m.timestamp_ms DESC, m.id ASC
                     LIMIT ?4",
                )?;
                stmt.query_map(
                    params![fts_query, group_id.as_str(), ch.as_str(), max_rows],
                    |row| {
                        Ok((
                            read_raw_message(row)?,
                            row.get::<_, String>(12)?,
                            row.get::<_, f64>(13)?,
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?
            }
            (true, None) => {
                let mut stmt = conn.prepare(
                    "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned,
                            snippet(messages_fts, 0, '', '', '…', 16),
                            bm25(messages_fts)
                     FROM mem_fts.messages_fts
                     JOIN main.messages m ON m.rowid = mem_fts.messages_fts.rowid
                     WHERE messages_fts MATCH ?1 AND m.group_id = ?2 AND m.deleted = 0
                     ORDER BY bm25(messages_fts) ASC, m.timestamp_ms DESC, m.id ASC
                     LIMIT ?3",
                )?;
                stmt.query_map(params![fts_query, group_id.as_str(), max_rows], |row| {
                    Ok((
                        read_raw_message(row)?,
                        row.get::<_, String>(12)?,
                        row.get::<_, f64>(13)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
            }
            (false, Some(ch)) => {
                let mut stmt = conn.prepare(
                    "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned,
                            snippet(messages_fts, 0, '', '', '…', 16),
                            bm25(messages_fts)
                     FROM messages_fts
                     JOIN messages m ON m.rowid = messages_fts.rowid
                     WHERE messages_fts MATCH ?1 AND m.group_id = ?2 AND m.channel_id = ?3 AND m.deleted = 0
                     ORDER BY bm25(messages_fts) ASC, m.timestamp_ms DESC, m.id ASC
                     LIMIT ?4",
                )?;
                stmt.query_map(
                    params![fts_query, group_id.as_str(), ch.as_str(), max_rows],
                    |row| {
                        Ok((
                            read_raw_message(row)?,
                            row.get::<_, String>(12)?,
                            row.get::<_, f64>(13)?,
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?
            }
            (false, None) => {
                let mut stmt = conn.prepare(
                    "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned,
                            snippet(messages_fts, 0, '', '', '…', 16),
                            bm25(messages_fts)
                     FROM messages_fts
                     JOIN messages m ON m.rowid = messages_fts.rowid
                     WHERE messages_fts MATCH ?1 AND m.group_id = ?2 AND m.deleted = 0
                     ORDER BY bm25(messages_fts) ASC, m.timestamp_ms DESC, m.id ASC
                     LIMIT ?3",
                )?;
                stmt.query_map(params![fts_query, group_id.as_str(), max_rows], |row| {
                    Ok((
                        read_raw_message(row)?,
                        row.get::<_, String>(12)?,
                        row.get::<_, f64>(13)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
            }
        };

        let mut hits: Vec<(ChatMessage, String, f64)> = raw_hits
            .drain(..)
            .map(|(raw, snippet, rank)| {
                let msg = decrypt_message_row(raw, self.storage_key.as_ref())?;
                Ok((msg, snippet, rank))
            })
            .collect::<Result<Vec<_>, StateCrdtError>>()?;

        let ids: Vec<MessageId> = hits.iter().map(|(m, _, _)| m.id.clone()).collect();
        let mut reactions_map = load_reactions_for_messages(&conn, &ids)?;
        Ok(hits
            .drain(..)
            .map(|(mut message, snippet, rank)| {
                if let Some(r) = reactions_map.remove(&message.id) {
                    message.reactions = r;
                }
                SearchResult {
                    message,
                    snippet,
                    rank,
                }
            })
            .collect())
    }

    pub fn upsert_emote(&self, emote: &CustomEmote) -> Result<(), StateCrdtError> {
        let name = match &self.storage_key {
            Some(key) => key.encrypt_text_at_rest(&aad_emote_name(&emote.id), &emote.name)?,
            None => emote.name.clone(),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO emotes (id, group_id, name, blob_hash, animated, mime_type, uploader_id, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               blob_hash = excluded.blob_hash,
               animated = excluded.animated,
               mime_type = excluded.mime_type",
            params![
                emote.id,
                emote.group_id.as_str(),
                name,
                emote.blob_hash.as_str(),
                emote.animated as i64,
                emote.mime_type,
                emote.uploader_id.as_str(),
                emote.created_at_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn list_emotes(&self, group_id: &GroupId) -> Result<Vec<CustomEmote>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, group_id, name, blob_hash, animated, mime_type, uploader_id, created_at_ms
             FROM emotes WHERE group_id = ?1 ORDER BY name ASC, id ASC",
        )?;
        let rows = stmt
            .query_map(params![group_id.as_str()], |row| {
                Ok(CustomEmote {
                    id: row.get(0)?,
                    group_id: GroupId::new(row.get::<_, String>(1)?),
                    name: row.get(2)?,
                    blob_hash: BlobHash(row.get(3)?),
                    animated: row.get::<_, i64>(4)? != 0,
                    mime_type: row.get(5)?,
                    uploader_id: PeerId(row.get(6)?),
                    created_at_ms: row.get::<_, i64>(7)? as u64,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(ref key) = self.storage_key {
            let mut decrypted: Vec<CustomEmote> = rows
                .into_iter()
                .map(|mut emote| {
                    emote.name =
                        key.decrypt_text_at_rest(&aad_emote_name(&emote.id), &emote.name)?;
                    Ok(emote)
                })
                .collect::<Result<Vec<_>, StateCrdtError>>()?;
            decrypted.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
            Ok(decrypted)
        } else {
            Ok(rows)
        }
    }

    pub fn list_pinned(
        &self,
        group_id: &GroupId,
        channel_id: Option<&ChannelId>,
    ) -> Result<Vec<ChatMessage>, StateCrdtError> {
        let conn = self.conn.lock();
        let raw_msgs = if let Some(ch) = channel_id {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned
                 FROM pinned_messages p
                 JOIN messages m ON m.id = p.message_id
                 WHERE p.group_id = ?1 AND p.channel_id = ?2 AND m.deleted = 0
                 ORDER BY p.pinned_at_ms DESC",
            )?;
            stmt.query_map(params![group_id.as_str(), ch.as_str()], read_raw_message)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned
                 FROM pinned_messages p
                 JOIN messages m ON m.id = p.message_id
                 WHERE p.group_id = ?1 AND m.deleted = 0
                 ORDER BY p.pinned_at_ms DESC",
            )?;
            stmt.query_map(params![group_id.as_str()], read_raw_message)?
                .collect::<Result<Vec<_>, _>>()?
        };

        let mut msgs: Vec<ChatMessage> = raw_msgs
            .into_iter()
            .map(|r| decrypt_message_row(r, self.storage_key.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        let ids: Vec<MessageId> = msgs.iter().map(|m| m.id.clone()).collect();
        let mut reactions_map = load_reactions_for_messages(&conn, &ids)?;
        for m in &mut msgs {
            if let Some(r) = reactions_map.remove(&m.id) {
                m.reactions = r;
            }
        }
        Ok(msgs)
    }

    pub fn store_epoch_key(
        &self,
        group_id: &GroupId,
        epoch_id: EpochId,
        key: &EpochKey,
        created_at_ms: u64,
    ) -> Result<(), StateCrdtError> {
        let key_bytes: Vec<u8> = match &self.storage_key {
            Some(sk) => sk.encrypt_at_rest(
                &aad_epoch_key(group_id.as_str(), epoch_id.value() as i64),
                key.as_bytes(),
            )?,
            None => key.as_bytes().to_vec(),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO epoch_keys (group_id, epoch_id, key_bytes, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(group_id, epoch_id) DO UPDATE SET key_bytes = excluded.key_bytes",
            params![
                group_id.as_str(),
                epoch_id.value() as i64,
                key_bytes,
                created_at_ms as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_epoch_key(
        &self,
        group_id: &GroupId,
        epoch_id: EpochId,
    ) -> Result<Option<EpochKey>, StateCrdtError> {
        let conn = self.conn.lock();
        let raw: Option<Vec<u8>> = conn
            .query_row(
                "SELECT key_bytes FROM epoch_keys WHERE group_id = ?1 AND epoch_id = ?2",
                params![group_id.as_str(), epoch_id.value() as i64],
                |row| row.get(0),
            )
            .optional()?;
        raw.map(|bytes| {
            let plain = match &self.storage_key {
                Some(sk) => sk.decrypt_at_rest(
                    &aad_epoch_key(group_id.as_str(), epoch_id.value() as i64),
                    &bytes,
                )?,
                None => bytes,
            };
            let arr: [u8; 32] = plain.try_into().map_err(|_| {
                StateCrdtError::Crypto("stored epoch key has invalid byte length".into())
            })?;
            Ok(EpochKey::from_bytes(arr))
        })
        .transpose()
    }

    pub fn latest_epoch_key(
        &self,
        group_id: &GroupId,
    ) -> Result<Option<(EpochId, EpochKey)>, StateCrdtError> {
        let conn = self.conn.lock();
        let row: Option<(i64, Vec<u8>)> = conn
            .query_row(
                "SELECT epoch_id, key_bytes FROM epoch_keys WHERE group_id = ?1 ORDER BY epoch_id DESC LIMIT 1",
                params![group_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(epoch, bytes)| {
            let plain = match &self.storage_key {
                Some(sk) => sk.decrypt_at_rest(&aad_epoch_key(group_id.as_str(), epoch), &bytes)?,
                None => bytes,
            };
            let arr: [u8; 32] = plain.try_into().map_err(|_| {
                StateCrdtError::Crypto("stored epoch key has invalid byte length".into())
            })?;
            Ok((EpochId(epoch.max(1) as u64), EpochKey::from_bytes(arr)))
        })
        .transpose()
    }

    /// Persists a signed [`EpochKeyBundle`] (AEAD-encrypted at rest when `StorageKey` is set)
    /// so offline honest members can catch up across epoch rotations over `/truongchat/sync/1`.
    pub fn store_epoch_key_bundle(&self, bundle: &EpochKeyBundle) -> Result<(), StateCrdtError> {
        bundle.validate()?;
        let raw =
            postcard::to_allocvec(bundle).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        let epoch_i64 = bundle.epoch_id.value() as i64;
        let stored_bytes: Vec<u8> = match &self.storage_key {
            Some(sk) => {
                sk.encrypt_at_rest(&aad_epoch_bundle(bundle.group_id.as_str(), epoch_i64), &raw)?
            }
            None => raw,
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO group_epoch_bundles (group_id, epoch_id, bundle_bytes, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(group_id, epoch_id) DO UPDATE SET
               bundle_bytes = excluded.bundle_bytes,
               created_at_ms = excluded.created_at_ms",
            params![
                bundle.group_id.as_str(),
                epoch_i64,
                stored_bytes,
                bundle.issued_at_ms as i64,
            ],
        )?;
        Ok(())
    }

    /// Loads and decrypts the highest-epoch persisted [`EpochKeyBundle`] for `group_id`.
    pub fn latest_epoch_key_bundle(
        &self,
        group_id: &GroupId,
    ) -> Result<Option<EpochKeyBundle>, StateCrdtError> {
        let conn = self.conn.lock();
        let row: Option<(i64, Vec<u8>)> = conn
            .query_row(
                "SELECT epoch_id, bundle_bytes FROM group_epoch_bundles
                 WHERE group_id = ?1 ORDER BY epoch_id DESC LIMIT 1",
                params![group_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(epoch_i64, bytes)| {
            let plain = match &self.storage_key {
                Some(sk) => {
                    sk.decrypt_at_rest(&aad_epoch_bundle(group_id.as_str(), epoch_i64), &bytes)?
                }
                None => bytes,
            };
            let bundle: EpochKeyBundle =
                postcard::from_bytes(&plain).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
            if bundle.group_id != *group_id || bundle.epoch_id.value() as i64 != epoch_i64 {
                return Err(StateCrdtError::Codec(
                    "persisted epoch bundle metadata mismatch".into(),
                ));
            }
            bundle.validate()?;
            Ok(bundle)
        })
        .transpose()
    }

    pub fn store_invite_secret_digest(
        &self,
        group_id: &GroupId,
        secret_digest: &[u8; 32],
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM issued_invites WHERE expires_at_ms <= ?1",
            params![now_ms as i64],
        )?;
        conn.execute(
            "INSERT INTO issued_invites (secret_digest, group_id, expires_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(secret_digest) DO UPDATE SET
               group_id = excluded.group_id,
               expires_at_ms = excluded.expires_at_ms",
            params![
                secret_digest.as_slice(),
                group_id.as_str(),
                expires_at_ms as i64,
            ],
        )?;
        Ok(())
    }

    /// Constant-time check whether `presented_digest` matches any non-expired issued invite
    /// secret for `group_id`. Iterates through all active digests without early exit.
    pub fn verify_invite_secret_digest(
        &self,
        group_id: &GroupId,
        presented_digest: &[u8; 32],
        now_ms: u64,
    ) -> Result<bool, StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM issued_invites WHERE expires_at_ms <= ?1",
            params![now_ms as i64],
        )?;
        let mut stmt = conn.prepare(
            "SELECT secret_digest FROM issued_invites WHERE group_id = ?1 AND expires_at_ms > ?2",
        )?;
        let digests: Vec<Vec<u8>> = stmt
            .query_map(params![group_id.as_str(), now_ms as i64], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut matched = false;
        for stored in &digests {
            if crate::crypto::constant_time_eq(stored.as_slice(), presented_digest.as_slice()) {
                matched = true;
            }
        }
        Ok(matched)
    }

    /// Returns `true` if `peer_id` is currently an active, non-revoked member of any stored group.
    pub fn is_active_member_of_any_group(&self, peer_id: &PeerId) -> Result<bool, StateCrdtError> {
        let conn = self.conn.lock();
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM members WHERE peer_id = ?1 AND revoked = 0 LIMIT 1",
                params![peer_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn record_blob_access(
        &self,
        hash: &BlobHash,
        group_id: &GroupId,
        size_bytes: u64,
        last_accessed_ms: u64,
        pinned: bool,
    ) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO blob_cache (hash, group_id, size_bytes, last_accessed_ms, pinned)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(hash) DO UPDATE SET
               last_accessed_ms = MAX(blob_cache.last_accessed_ms, excluded.last_accessed_ms),
               size_bytes = excluded.size_bytes,
               pinned = MAX(blob_cache.pinned, excluded.pinned)",
            params![
                hash.as_str(),
                group_id.as_str(),
                size_bytes as i64,
                last_accessed_ms as i64,
                pinned as i64,
            ],
        )?;
        Ok(())
    }

    pub fn set_blob_pinned(&self, hash: &BlobHash, pinned: bool) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE blob_cache SET pinned = ?1 WHERE hash = ?2",
            params![pinned as i64, hash.as_str()],
        )?;
        Ok(())
    }

    pub fn get_blob_cache_entry(
        &self,
        hash: &BlobHash,
    ) -> Result<Option<BlobCacheEntry>, StateCrdtError> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT hash, group_id, size_bytes, last_accessed_ms, pinned FROM blob_cache WHERE hash = ?1",
            params![hash.as_str()],
            |row| {
                Ok(BlobCacheEntry {
                    hash: BlobHash(row.get(0)?),
                    group_id: GroupId::new(row.get::<_, String>(1)?),
                    size_bytes: row.get::<_, i64>(2)? as u64,
                    last_accessed_ms: row.get::<_, i64>(3)? as u64,
                    pinned: row.get::<_, i64>(4)? != 0,
                })
            },
        )
        .optional()
        .map_err(Into::into)
    }

    /// Evicts unpinned cached blobs older than `max_age_ms` first, then least-recently-used
    /// unpinned blobs until total cached bytes for the group (or globally) is `<= max_bytes`.
    /// Returns the evicted [`BlobHash`]es so `iroh-blobs` can release their tags.
    pub fn evict_lru_blobs(
        &self,
        group_id: Option<&GroupId>,
        max_bytes: u64,
        max_age_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<Vec<BlobHash>, StateCrdtError> {
        let conn = self.conn.lock();
        let entries: Vec<(String, u64, u64, bool)> = if let Some(gid) = group_id {
            let mut stmt = conn.prepare(
                "SELECT hash, size_bytes, last_accessed_ms, pinned
                 FROM blob_cache WHERE group_id = ?1
                 ORDER BY last_accessed_ms ASC, hash ASC",
            )?;
            stmt.query_map(params![gid.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, i64>(2)? as u64,
                    row.get::<_, i64>(3)? != 0,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT hash, size_bytes, last_accessed_ms, pinned
                 FROM blob_cache
                 ORDER BY last_accessed_ms ASC, hash ASC",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? as u64,
                    row.get::<_, i64>(2)? as u64,
                    row.get::<_, i64>(3)? != 0,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };

        let mut total_bytes: u64 = entries.iter().map(|(_, sz, _, _)| *sz).sum();
        let mut evicted = Vec::new();
        let mut remaining_unpinned = Vec::new();

        for (hash, size, last_accessed, pinned) in entries {
            if pinned {
                continue;
            }
            let expired = max_age_ms.is_some_and(|age| now_ms.saturating_sub(last_accessed) > age);
            if expired {
                total_bytes = total_bytes.saturating_sub(size);
                evicted.push(hash);
            } else {
                remaining_unpinned.push((hash, size));
            }
        }

        for (hash, size) in remaining_unpinned {
            if total_bytes <= max_bytes {
                break;
            }
            total_bytes = total_bytes.saturating_sub(size);
            evicted.push(hash);
        }

        for hash in &evicted {
            conn.execute("DELETE FROM blob_cache WHERE hash = ?1", params![hash])?;
        }

        Ok(evicted.into_iter().map(BlobHash).collect())
    }

    pub fn save_crdt_snapshot(
        &self,
        key: &str,
        kind: &str,
        bytes: &[u8],
        updated_at_ms: u64,
    ) -> Result<(), StateCrdtError> {
        let data: Vec<u8> = match &self.storage_key {
            Some(sk) => sk.encrypt_at_rest(&aad_crdt_snapshot(key), bytes)?,
            None => bytes.to_vec(),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO crdt_snapshots (shard_key, kind, data, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(shard_key) DO UPDATE SET
               kind = excluded.kind,
               data = excluded.data,
               updated_at_ms = excluded.updated_at_ms",
            params![key, kind, data, updated_at_ms as i64],
        )?;
        Ok(())
    }

    pub fn load_crdt_snapshot(
        &self,
        key: &str,
    ) -> Result<Option<(String, Vec<u8>)>, StateCrdtError> {
        let conn = self.conn.lock();
        let row: Option<(String, Vec<u8>)> = conn
            .query_row(
                "SELECT kind, data FROM crdt_snapshots WHERE shard_key = ?1",
                params![key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(kind, data)| {
            let plain = match &self.storage_key {
                Some(sk) => sk.decrypt_at_rest(&aad_crdt_snapshot(key), &data)?,
                None => data,
            };
            Ok((kind, plain))
        })
        .transpose()
    }

    pub fn list_crdt_snapshot_keys(&self, kind: &str) -> Result<Vec<String>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT shard_key FROM crdt_snapshots WHERE kind = ?1 ORDER BY shard_key ASC",
        )?;
        let rows = stmt
            .query_map(params![kind], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_crdt_snapshot(&self, key: &str) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM crdt_snapshots WHERE shard_key = ?1",
            params![key],
        )?;
        Ok(())
    }

    pub fn append_crdt_delta(&self, key: &str, bytes: &[u8]) -> Result<(), StateCrdtError> {
        let data: Vec<u8> = match &self.storage_key {
            Some(sk) => sk.encrypt_at_rest(&aad_crdt_delta(key), bytes)?,
            None => bytes.to_vec(),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO crdt_deltas (shard_key, data) VALUES (?1, ?2)",
            params![key, data],
        )?;
        Ok(())
    }

    pub fn load_crdt_deltas(&self, key: &str) -> Result<Vec<Vec<u8>>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT data FROM crdt_deltas WHERE shard_key = ?1 ORDER BY seq ASC")?;
        let rows = stmt
            .query_map(params![key], |row| row.get::<_, Vec<u8>>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(ref sk) = self.storage_key {
            let aad = aad_crdt_delta(key);
            rows.into_iter()
                .map(|d| sk.decrypt_at_rest(&aad, &d))
                .collect()
        } else {
            Ok(rows)
        }
    }

    pub fn delete_crdt_deltas(&self, key: &str) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM crdt_deltas WHERE shard_key = ?1", params![key])?;
        Ok(())
    }

    pub fn list_crdt_delta_keys(&self) -> Result<Vec<String>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT DISTINCT shard_key FROM crdt_deltas ORDER BY shard_key ASC")?;
        let rows = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Deletes all `blob_cache` entries belonging to `group_id` and returns their hashes
    /// so `iroh-blobs` can release their named retention tags.
    pub fn delete_blob_cache_for_group(
        &self,
        group_id: &GroupId,
    ) -> Result<Vec<BlobHash>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT hash FROM blob_cache WHERE group_id = ?1")?;
        let hashes: Vec<String> = stmt
            .query_map(params![group_id.as_str()], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        conn.execute(
            "DELETE FROM blob_cache WHERE group_id = ?1",
            params![group_id.as_str()],
        )?;
        Ok(hashes.into_iter().map(BlobHash).collect())
    }

    /// Persists a peer's reachable endpoint hints for a group.
    /// Empty `relay_url` / `direct_addrs` preserve previously learned address hints.
    /// Caps retained entries per group to `MAX_KNOWN_PEERS_PER_GROUP` (pruning oldest).
    pub fn upsert_known_peer(&self, record: &KnownPeerRecord) -> Result<(), StateCrdtError> {
        const MAX_KNOWN_PEERS_PER_GROUP: i64 = 128;
        let raw_direct_json = serde_json::to_string(&record.direct_addrs)
            .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        let direct_empty = record.direct_addrs.is_empty() as i64;
        let (relay_url, direct_addrs_json) = match &self.storage_key {
            Some(sk) => (
                sk.encrypt_opt_text_at_rest(
                    &aad_known_peer_relay(record.group_id.as_str(), record.peer_id.as_str()),
                    record.relay_url.as_deref(),
                )?,
                sk.encrypt_text_at_rest(
                    &aad_known_peer_addrs(record.group_id.as_str(), record.peer_id.as_str()),
                    &raw_direct_json,
                )?,
            ),
            None => (record.relay_url.clone(), raw_direct_json),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO known_peers (group_id, peer_id, relay_url, direct_addrs_json, last_seen_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(group_id, peer_id) DO UPDATE SET
               relay_url = COALESCE(excluded.relay_url, known_peers.relay_url),
               direct_addrs_json = CASE
                 WHEN ?6 = 1 THEN known_peers.direct_addrs_json
                 ELSE excluded.direct_addrs_json
               END,
               last_seen_ms = MAX(known_peers.last_seen_ms, excluded.last_seen_ms)",
            params![
                record.group_id.as_str(),
                record.peer_id.as_str(),
                relay_url,
                direct_addrs_json,
                record.last_seen_ms as i64,
                direct_empty,
            ],
        )?;
        conn.execute(
            "DELETE FROM known_peers
             WHERE group_id = ?1
               AND peer_id NOT IN (
                   SELECT peer_id FROM known_peers
                   WHERE group_id = ?1
                   ORDER BY last_seen_ms DESC, peer_id ASC
                   LIMIT ?2
               )",
            params![record.group_id.as_str(), MAX_KNOWN_PEERS_PER_GROUP],
        )?;
        Ok(())
    }

    /// Lists known peers for `group_id`, ordered most-recently-seen first.
    pub fn list_known_peers(
        &self,
        group_id: &GroupId,
    ) -> Result<Vec<KnownPeerRecord>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT group_id, peer_id, relay_url, direct_addrs_json, last_seen_ms
             FROM known_peers
             WHERE group_id = ?1
             ORDER BY last_seen_ms DESC, peer_id ASC",
        )?;
        let rows = stmt
            .query_map(params![group_id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)? as u64,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(gid, pid, relay_opt, direct_raw, last_seen_ms)| {
                let (relay_url, direct_json) = match &self.storage_key {
                    Some(sk) => (
                        sk.decrypt_opt_text_at_rest(&aad_known_peer_relay(&gid, &pid), relay_opt)?,
                        sk.decrypt_text_at_rest(&aad_known_peer_addrs(&gid, &pid), &direct_raw)?,
                    ),
                    None => (relay_opt, direct_raw),
                };
                let direct_addrs: Vec<String> =
                    serde_json::from_str(&direct_json).unwrap_or_default();
                Ok(KnownPeerRecord {
                    group_id: GroupId::new(gid),
                    peer_id: PeerId(pid),
                    relay_url,
                    direct_addrs,
                    last_seen_ms,
                })
            })
            .collect()
    }

    /// Computes the symmetric Signal-style safety number for `(local_peer, remote_peer)` and
    /// checks whether that exact fingerprint is persisted in `verified_peers`.
    ///
    /// If the remote peer's fingerprint ever changes (e.g., key rebind), `verified` automatically
    /// returns `false` until re-verified.
    pub fn get_peer_safety_number(
        &self,
        local_peer: &PeerId,
        remote_peer: &PeerId,
    ) -> Result<PeerSafetyNumber, StateCrdtError> {
        let (fingerprint, formatted_groups) = compute_safety_number(local_peer, remote_peer);
        let conn = self.conn.lock();
        let stored: Option<(String, i64)> = conn
            .query_row(
                "SELECT fingerprint, verified_at_ms FROM verified_peers WHERE peer_id = ?1",
                params![remote_peer.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (verified, verified_at_ms) = match stored {
            Some((stored_fp, ts))
                if constant_time_eq(stored_fp.as_bytes(), fingerprint.as_bytes()) =>
            {
                (true, Some(ts.max(0) as u64))
            }
            _ => (false, None),
        };
        Ok(PeerSafetyNumber {
            peer_id: remote_peer.clone(),
            fingerprint,
            formatted_groups,
            verified,
            verified_at_ms,
        })
    }

    /// Marks `remote_peer` as verified (pinning its current canonical safety number) or clears
    /// its verification record.
    pub fn set_peer_verified(
        &self,
        local_peer: &PeerId,
        remote_peer: &PeerId,
        verified: bool,
    ) -> Result<PeerSafetyNumber, StateCrdtError> {
        let (fingerprint, formatted_groups) = compute_safety_number(local_peer, remote_peer);
        let conn = self.conn.lock();
        let verified_at_ms = if verified {
            let ts = now_ms();
            conn.execute(
                "INSERT INTO verified_peers (peer_id, fingerprint, verified_at_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(peer_id) DO UPDATE SET
                   fingerprint = excluded.fingerprint,
                   verified_at_ms = excluded.verified_at_ms",
                params![remote_peer.as_str(), fingerprint, ts as i64],
            )?;
            Some(ts)
        } else {
            conn.execute(
                "DELETE FROM verified_peers WHERE peer_id = ?1",
                params![remote_peer.as_str()],
            )?;
            None
        };
        Ok(PeerSafetyNumber {
            peer_id: remote_peer.clone(),
            fingerprint,
            formatted_groups,
            verified,
            verified_at_ms,
        })
    }

    /// Deletes all `crdt_snapshots` and `crdt_deltas` rows belonging to `group_id`.
    pub fn delete_crdt_group_data(&self, group_id: &GroupId) -> Result<(), StateCrdtError> {
        let group_key = format!("group_{group_id}");
        let shard_prefix = format!("{group_id}_");
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM crdt_snapshots
             WHERE shard_key = ?1 OR substr(shard_key, 1, length(?2)) = ?2",
            params![group_key, shard_prefix],
        )?;
        conn.execute(
            "DELETE FROM crdt_deltas
             WHERE shard_key = ?1 OR substr(shard_key, 1, length(?2)) = ?2",
            params![group_key, shard_prefix],
        )?;
        Ok(())
    }

    /// Reclaims freelist pages from SQLite when `auto_vacuum = INCREMENTAL` is enabled.
    pub fn incremental_vacuum(&self, max_pages: Option<u32>) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        run_incremental_vacuum(&conn, max_pages)?;
        Ok(())
    }

    /// Runs FTS5 segment optimization, SQLite `PRAGMA optimize`, reclaims ALL freelist pages,
    /// and truncates the WAL file. Used after purging an entire group so disk space returns immediately.
    pub fn optimize_and_full_incremental_vacuum(&self) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        fts_optimize(&conn, self.storage_key.is_some())?;
        conn.execute_batch("PRAGMA optimize;")?;
        run_incremental_vacuum(&conn, None)?;
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    /// Runs passive WAL checkpointing, FTS5 segment optimization, and SQLite planner optimization.
    pub fn maintenance_checkpoint(&self) -> Result<(), StateCrdtError> {
        self.maintenance_checkpoint_with_truncate(false)
    }

    /// Runs FTS5 segment optimization, SQLite `PRAGMA optimize`, and WAL checkpointing.
    /// Also prunes expired `issued_invites` and stale `known_peers` entries older than 90 days
    /// for peers who are no longer active members of that group.
    /// When `truncate` is `true`, also runs `PRAGMA incremental_vacuum(200);` and
    /// `PRAGMA wal_checkpoint(TRUNCATE);` to physically shrink `.db` and `-wal` files on disk.
    pub fn maintenance_checkpoint_with_truncate(
        &self,
        truncate: bool,
    ) -> Result<(), StateCrdtError> {
        const STALE_KNOWN_PEER_RETENTION_MS: u64 = 90 * 24 * 60 * 60 * 1000;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let stale_cutoff_ms = now_ms.saturating_sub(STALE_KNOWN_PEER_RETENTION_MS);
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM issued_invites WHERE expires_at_ms <= ?1",
            params![now_ms as i64],
        )?;
        conn.execute(
            "DELETE FROM known_peers
             WHERE last_seen_ms < ?1
               AND NOT EXISTS (
                   SELECT 1 FROM members m
                   WHERE m.group_id = known_peers.group_id
                     AND m.peer_id = known_peers.peer_id
                     AND m.revoked = 0
               )",
            params![stale_cutoff_ms as i64],
        )?;
        fts_optimize(&conn, self.storage_key.is_some())?;
        conn.execute_batch("PRAGMA optimize;")?;
        if truncate {
            run_incremental_vacuum(&conn, Some(200))?;
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        } else {
            conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);")?;
        }
        Ok(())
    }
}

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS groups (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT,
    icon_blob TEXT,
    current_epoch INTEGER NOT NULL DEFAULT 1,
    member_count INTEGER NOT NULL DEFAULT 1,
    unread_count INTEGER NOT NULL DEFAULT 0,
    mention_count INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS channels (
    id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    topic TEXT,
    kind TEXT NOT NULL,
    position INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    archived INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_channels_group_pos
    ON channels (group_id, position ASC, id ASC);

CREATE TABLE IF NOT EXISTS members (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    peer_id TEXT NOT NULL,
    x25519_pubkey TEXT NOT NULL,
    role TEXT NOT NULL,
    profile_json TEXT NOT NULL,
    joined_at_ms INTEGER NOT NULL,
    revoked INTEGER NOT NULL DEFAULT 0,
    revoked_at_ms INTEGER,
    devices_json TEXT NOT NULL,
    PRIMARY KEY (group_id, peer_id)
);

CREATE INDEX IF NOT EXISTS idx_members_peer_revoked
    ON members (peer_id, revoked);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL,
    author_id TEXT NOT NULL,
    timestamp_ms INTEGER NOT NULL,
    content TEXT NOT NULL,
    edited_at_ms INTEGER,
    deleted INTEGER NOT NULL DEFAULT 0,
    reply_to TEXT,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    link_preview_json TEXT,
    pinned INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_messages_channel_ts
    ON messages (group_id, channel_id, timestamp_ms DESC);

CREATE INDEX IF NOT EXISTS idx_messages_channel_cursor
    ON messages (group_id, channel_id, timestamp_ms DESC, id DESC);

CREATE TABLE IF NOT EXISTS reactions (
    group_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    emoji TEXT NOT NULL,
    emote_id TEXT,
    reactor_id TEXT NOT NULL,
    PRIMARY KEY (message_id, emoji, reactor_id)
);

CREATE TABLE IF NOT EXISTS emotes (
    id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    blob_hash TEXT NOT NULL,
    animated INTEGER NOT NULL DEFAULT 0,
    mime_type TEXT NOT NULL,
    uploader_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_emotes_group_name
    ON emotes (group_id, name ASC, id ASC);

CREATE TABLE IF NOT EXISTS pinned_messages (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    channel_id TEXT NOT NULL,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    pinned_at_ms INTEGER NOT NULL,
    PRIMARY KEY (group_id, message_id)
);

CREATE INDEX IF NOT EXISTS idx_pinned_messages_lookup
    ON pinned_messages (group_id, channel_id, pinned_at_ms DESC);

CREATE TABLE IF NOT EXISTS epoch_keys (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    epoch_id INTEGER NOT NULL,
    key_bytes BLOB NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (group_id, epoch_id)
);

CREATE TABLE IF NOT EXISTS group_epoch_bundles (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    epoch_id INTEGER NOT NULL,
    bundle_bytes BLOB NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (group_id, epoch_id)
);

CREATE TABLE IF NOT EXISTS issued_invites (
    secret_digest BLOB PRIMARY KEY,
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    expires_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_issued_invites_group
    ON issued_invites (group_id, expires_at_ms);

CREATE TABLE IF NOT EXISTS blob_cache (
    hash TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    last_accessed_ms INTEGER NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_blob_cache_lru
    ON blob_cache (group_id, pinned, last_accessed_ms ASC);

CREATE TABLE IF NOT EXISTS known_peers (
    group_id TEXT NOT NULL REFERENCES groups(id) ON DELETE CASCADE,
    peer_id TEXT NOT NULL,
    relay_url TEXT,
    direct_addrs_json TEXT NOT NULL DEFAULT '[]',
    last_seen_ms INTEGER NOT NULL,
    PRIMARY KEY (group_id, peer_id)
);

CREATE INDEX IF NOT EXISTS idx_known_peers_last_seen
    ON known_peers (group_id, last_seen_ms DESC);

CREATE TABLE IF NOT EXISTS crdt_snapshots (
    shard_key TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    data BLOB NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS crdt_deltas (
    shard_key TEXT NOT NULL,
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    data BLOB NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_crdt_deltas_shard
    ON crdt_deltas (shard_key, seq ASC);

CREATE TABLE IF NOT EXISTS verified_peers (
    peer_id TEXT PRIMARY KEY,
    fingerprint TEXT NOT NULL,
    verified_at_ms INTEGER NOT NULL
);
";

fn run_incremental_vacuum(conn: &Connection, max_pages: Option<u32>) -> Result<(), StateCrdtError> {
    const HARD_MAX_VACUUM_STEPS: usize = 500_000;
    let max_steps = match max_pages {
        Some(pages) => (pages as usize)
            .saturating_add(1)
            .min(HARD_MAX_VACUUM_STEPS),
        None => {
            let page_count: i64 = conn
                .query_row("PRAGMA page_count;", [], |row| row.get(0))
                .unwrap_or(0);
            (page_count.max(0) as usize)
                .saturating_add(1)
                .min(HARD_MAX_VACUUM_STEPS)
        }
    };
    let sql = match max_pages {
        Some(pages) => format!("PRAGMA incremental_vacuum({pages});"),
        None => "PRAGMA incremental_vacuum;".to_owned(),
    };
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    // SQLite returns one row per freed page; stepping until exhaustion is mandatory
    // because execute_batch stops after freeing only the first page. Bound iterations
    // so edge-case SQLite states can never loop indefinitely.
    let mut steps = 0usize;
    while steps < max_steps && rows.next()?.is_some() {
        steps += 1;
    }
    Ok(())
}

fn aad_group_name(id: &str) -> Vec<u8> {
    format!("groups.name:{id}").into_bytes()
}

fn aad_group_desc(id: &str) -> Vec<u8> {
    format!("groups.description:{id}").into_bytes()
}

fn aad_channel_name(id: &str) -> Vec<u8> {
    format!("channels.name:{id}").into_bytes()
}

fn aad_channel_topic(id: &str) -> Vec<u8> {
    format!("channels.topic:{id}").into_bytes()
}

fn aad_member_profile(group_id: &str, peer_id: &str) -> Vec<u8> {
    format!("members.profile_json:{group_id}:{peer_id}").into_bytes()
}

fn aad_member_devices(group_id: &str, peer_id: &str) -> Vec<u8> {
    format!("members.devices_json:{group_id}:{peer_id}").into_bytes()
}

fn aad_emote_name(id: &str) -> Vec<u8> {
    format!("emotes.name:{id}").into_bytes()
}

fn aad_msg_content(id: &str) -> Vec<u8> {
    format!("messages.content:{id}").into_bytes()
}

fn aad_msg_attachments(id: &str) -> Vec<u8> {
    format!("messages.attachments_json:{id}").into_bytes()
}

fn aad_msg_link_preview(id: &str) -> Vec<u8> {
    format!("messages.link_preview_json:{id}").into_bytes()
}

fn aad_epoch_key(group_id: &str, epoch_id: i64) -> Vec<u8> {
    format!("epoch_keys.key_bytes:{group_id}:{epoch_id}").into_bytes()
}

fn aad_epoch_bundle(group_id: &str, epoch_id: i64) -> Vec<u8> {
    format!("group_epoch_bundles.bundle_bytes:{group_id}:{epoch_id}").into_bytes()
}

fn aad_crdt_snapshot(shard_key: &str) -> Vec<u8> {
    format!("crdt_snapshots.data:{shard_key}").into_bytes()
}

fn aad_crdt_delta(shard_key: &str) -> Vec<u8> {
    format!("crdt_deltas.data:{shard_key}").into_bytes()
}

fn aad_known_peer_relay(group_id: &str, peer_id: &str) -> Vec<u8> {
    format!("known_peers.relay_url:{group_id}:{peer_id}").into_bytes()
}

fn aad_known_peer_addrs(group_id: &str, peer_id: &str) -> Vec<u8> {
    format!("known_peers.direct_addrs_json:{group_id}:{peer_id}").into_bytes()
}

/// Migrates any legacy v1.0.7 plaintext rows across all sensitive columns to `TCAT`/`TCAT1:`
/// inside a single atomic transaction, drops any on-disk `main.messages_fts` index, and runs
/// `VACUUM` + `wal_checkpoint(TRUNCATE)` so zero plaintext bytes remain anywhere on disk.
fn migrate_to_encrypted_and_drop_disk_fts(
    conn: &mut Connection,
    key: &StorageKey,
) -> Result<(), StateCrdtError> {
    let has_disk_fts: bool = conn
        .query_row(
            "SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();

    // Fast path for already-encrypted databases: check via SQL `LIMIT 1` without allocating
    // or scanning every row into Rust heap on every unlock.
    if !has_disk_fts && !has_unencrypted_legacy_rows(conn)? {
        return Ok(());
    }

    let mut migrated_any = false;
    let tx = conn.transaction()?;

    // groups.{name, description}
    {
        let mut stmt = tx.prepare("SELECT id, name, description FROM groups")?;
        let rows: Vec<(String, String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (id, name, desc_opt) in rows {
            let need_name = !StorageKey::is_encrypted_text(&name);
            let need_desc = desc_opt
                .as_deref()
                .is_some_and(|s| !StorageKey::is_encrypted_text(s));
            if need_name || need_desc {
                let enc_name = if need_name {
                    key.encrypt_text_at_rest(&aad_group_name(&id), &name)?
                } else {
                    name
                };
                let enc_desc = match desc_opt {
                    Some(d) if !StorageKey::is_encrypted_text(&d) => {
                        Some(key.encrypt_text_at_rest(&aad_group_desc(&id), &d)?)
                    }
                    other => other,
                };
                tx.execute(
                    "UPDATE groups SET name = ?1, description = ?2 WHERE id = ?3",
                    params![enc_name, enc_desc, id],
                )?;
                migrated_any = true;
            }
        }
    }

    // channels.{name, topic}
    {
        let mut stmt = tx.prepare("SELECT id, name, topic FROM channels")?;
        let rows: Vec<(String, String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (id, name, topic_opt) in rows {
            let need_name = !StorageKey::is_encrypted_text(&name);
            let need_topic = topic_opt
                .as_deref()
                .is_some_and(|s| !StorageKey::is_encrypted_text(s));
            if need_name || need_topic {
                let enc_name = if need_name {
                    key.encrypt_text_at_rest(&aad_channel_name(&id), &name)?
                } else {
                    name
                };
                let enc_topic = match topic_opt {
                    Some(t) if !StorageKey::is_encrypted_text(&t) => {
                        Some(key.encrypt_text_at_rest(&aad_channel_topic(&id), &t)?)
                    }
                    other => other,
                };
                tx.execute(
                    "UPDATE channels SET name = ?1, topic = ?2 WHERE id = ?3",
                    params![enc_name, enc_topic, id],
                )?;
                migrated_any = true;
            }
        }
    }

    // members.{profile_json, devices_json}
    {
        let mut stmt =
            tx.prepare("SELECT group_id, peer_id, profile_json, devices_json FROM members")?;
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (gid, pid, profile_raw, devices_raw) in rows {
            let need_profile = !StorageKey::is_encrypted_text(&profile_raw);
            let need_devices = !StorageKey::is_encrypted_text(&devices_raw);
            if need_profile || need_devices {
                let enc_profile = if need_profile {
                    key.encrypt_text_at_rest(&aad_member_profile(&gid, &pid), &profile_raw)?
                } else {
                    profile_raw
                };
                let enc_devices = if need_devices {
                    key.encrypt_text_at_rest(&aad_member_devices(&gid, &pid), &devices_raw)?
                } else {
                    devices_raw
                };
                tx.execute(
                    "UPDATE members SET profile_json = ?1, devices_json = ?2 WHERE group_id = ?3 AND peer_id = ?4",
                    params![enc_profile, enc_devices, gid, pid],
                )?;
                migrated_any = true;
            }
        }
    }

    // emotes.name
    {
        let mut stmt = tx.prepare("SELECT id, name FROM emotes")?;
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (id, name) in rows {
            if !StorageKey::is_encrypted_text(&name) {
                let enc = key.encrypt_text_at_rest(&aad_emote_name(&id), &name)?;
                tx.execute(
                    "UPDATE emotes SET name = ?1 WHERE id = ?2",
                    params![enc, id],
                )?;
                migrated_any = true;
            }
        }
    }

    // messages.{content, attachments_json, link_preview_json}
    {
        let mut stmt =
            tx.prepare("SELECT id, content, attachments_json, link_preview_json FROM messages")?;
        let rows: Vec<(String, String, String, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (id, content, attachments_json, link_preview_opt) in rows {
            let need_content = !StorageKey::is_encrypted_text(&content);
            let need_attach = !StorageKey::is_encrypted_text(&attachments_json);
            let need_preview = link_preview_opt
                .as_deref()
                .is_some_and(|s| !StorageKey::is_encrypted_text(s));
            if need_content || need_attach || need_preview {
                let enc_content = if need_content {
                    key.encrypt_text_at_rest(&aad_msg_content(&id), &content)?
                } else {
                    content
                };
                let enc_attach = if need_attach {
                    key.encrypt_text_at_rest(&aad_msg_attachments(&id), &attachments_json)?
                } else {
                    attachments_json
                };
                let enc_preview = match link_preview_opt {
                    Some(s) if !StorageKey::is_encrypted_text(&s) => {
                        Some(key.encrypt_text_at_rest(&aad_msg_link_preview(&id), &s)?)
                    }
                    other => other,
                };
                tx.execute(
                    "UPDATE messages SET content = ?1, attachments_json = ?2, link_preview_json = ?3 WHERE id = ?4",
                    params![enc_content, enc_attach, enc_preview, id],
                )?;
                migrated_any = true;
            }
        }
    }

    // epoch_keys.key_bytes (legacy rows are strictly 32 bytes; encrypted TCAT is 64 bytes)
    {
        let mut stmt = tx.prepare("SELECT group_id, epoch_id, key_bytes FROM epoch_keys")?;
        let rows: Vec<(String, i64, Vec<u8>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (gid, epoch_id, bytes) in rows {
            if bytes.len() == 32 || !StorageKey::is_encrypted_at_rest(&bytes) {
                let enc = key.encrypt_at_rest(&aad_epoch_key(&gid, epoch_id), &bytes)?;
                tx.execute(
                    "UPDATE epoch_keys SET key_bytes = ?1 WHERE group_id = ?2 AND epoch_id = ?3",
                    params![enc, gid, epoch_id],
                )?;
                migrated_any = true;
            }
        }
    }

    // group_epoch_bundles.bundle_bytes
    {
        let mut stmt =
            tx.prepare("SELECT group_id, epoch_id, bundle_bytes FROM group_epoch_bundles")?;
        let rows: Vec<(String, i64, Vec<u8>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (gid, epoch_id, bytes) in rows {
            if !StorageKey::is_encrypted_at_rest(&bytes) {
                let enc = key.encrypt_at_rest(&aad_epoch_bundle(&gid, epoch_id), &bytes)?;
                tx.execute(
                    "UPDATE group_epoch_bundles SET bundle_bytes = ?1 WHERE group_id = ?2 AND epoch_id = ?3",
                    params![enc, gid, epoch_id],
                )?;
                migrated_any = true;
            }
        }
    }

    // crdt_snapshots.data
    {
        let mut stmt = tx.prepare("SELECT shard_key, data FROM crdt_snapshots")?;
        let rows: Vec<(String, Vec<u8>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (sk, data) in rows {
            if !StorageKey::is_encrypted_at_rest(&data) {
                let enc = key.encrypt_at_rest(&aad_crdt_snapshot(&sk), &data)?;
                tx.execute(
                    "UPDATE crdt_snapshots SET data = ?1 WHERE shard_key = ?2",
                    params![enc, sk],
                )?;
                migrated_any = true;
            }
        }
    }

    // crdt_deltas.data
    {
        let mut stmt = tx.prepare("SELECT seq, shard_key, data FROM crdt_deltas")?;
        let rows: Vec<(i64, String, Vec<u8>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (seq, sk, data) in rows {
            if !StorageKey::is_encrypted_at_rest(&data) {
                let enc = key.encrypt_at_rest(&aad_crdt_delta(&sk), &data)?;
                tx.execute(
                    "UPDATE crdt_deltas SET data = ?1 WHERE seq = ?2",
                    params![enc, seq],
                )?;
                migrated_any = true;
            }
        }
    }

    // known_peers.{relay_url, direct_addrs_json}
    {
        let mut stmt =
            tx.prepare("SELECT group_id, peer_id, relay_url, direct_addrs_json FROM known_peers")?;
        let rows: Vec<(String, String, Option<String>, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        for (gid, pid, relay_opt, addrs_raw) in rows {
            let need_relay = relay_opt
                .as_deref()
                .is_some_and(|s| !StorageKey::is_encrypted_text(s));
            let need_addrs = !StorageKey::is_encrypted_text(&addrs_raw);
            if need_relay || need_addrs {
                let enc_relay = match relay_opt {
                    Some(s) if !StorageKey::is_encrypted_text(&s) => {
                        Some(key.encrypt_text_at_rest(&aad_known_peer_relay(&gid, &pid), &s)?)
                    }
                    other => other,
                };
                let enc_addrs = if need_addrs {
                    key.encrypt_text_at_rest(&aad_known_peer_addrs(&gid, &pid), &addrs_raw)?
                } else {
                    addrs_raw
                };
                tx.execute(
                    "UPDATE known_peers SET relay_url = ?1, direct_addrs_json = ?2 WHERE group_id = ?3 AND peer_id = ?4",
                    params![enc_relay, enc_addrs, gid, pid],
                )?;
                migrated_any = true;
            }
        }
    }

    if has_disk_fts {
        tx.execute_batch("DROP TABLE IF EXISTS main.messages_fts;")?;
    }
    tx.commit()?;

    if has_disk_fts || migrated_any {
        // Rewrite the entire database file and truncate WAL so zero legacy plaintext pages linger.
        conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
    }
    Ok(())
}

/// Fail-closed check ensuring the supplied `StorageKey` can decrypt existing rows even when
/// `messages` happens to be empty.
fn verify_encryption_key_against_sample(
    conn: &Connection,
    key: &StorageKey,
) -> Result<(), StateCrdtError> {
    if let Some((id, name)) = conn
        .query_row("SELECT id, name FROM groups LIMIT 1", [], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?
    {
        key.decrypt_text_at_rest(&aad_group_name(&id), &name)?;
        return Ok(());
    }
    if let Some((id, desc)) = conn
        .query_row(
            "SELECT id, description FROM groups WHERE description IS NOT NULL LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    {
        key.decrypt_text_at_rest(&aad_group_desc(&id), &desc)?;
        return Ok(());
    }
    if let Some((id, topic)) = conn
        .query_row(
            "SELECT id, topic FROM channels WHERE topic IS NOT NULL LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    {
        key.decrypt_text_at_rest(&aad_channel_topic(&id), &topic)?;
        return Ok(());
    }
    if let Some((gid, epoch_id, bytes)) = conn
        .query_row(
            "SELECT group_id, epoch_id, key_bytes FROM epoch_keys LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()?
    {
        key.decrypt_at_rest(&aad_epoch_key(&gid, epoch_id), &bytes)?;
        return Ok(());
    }
    if let Some((sk, data)) = conn
        .query_row(
            "SELECT shard_key, data FROM crdt_snapshots LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?
    {
        key.decrypt_at_rest(&aad_crdt_snapshot(&sk), &data)?;
        return Ok(());
    }
    Ok(())
}

fn has_unencrypted_legacy_rows(conn: &Connection) -> Result<bool, StateCrdtError> {
    const CHECKS: &[&str] = &[
        "SELECT 1 FROM groups WHERE name NOT GLOB 'TCAT1:*' OR (description IS NOT NULL AND description NOT GLOB 'TCAT1:*') LIMIT 1",
        "SELECT 1 FROM channels WHERE name NOT GLOB 'TCAT1:*' OR (topic IS NOT NULL AND topic NOT GLOB 'TCAT1:*') LIMIT 1",
        "SELECT 1 FROM members WHERE profile_json NOT GLOB 'TCAT1:*' OR devices_json NOT GLOB 'TCAT1:*' LIMIT 1",
        "SELECT 1 FROM emotes WHERE name NOT GLOB 'TCAT1:*' LIMIT 1",
        "SELECT 1 FROM known_peers WHERE (relay_url IS NOT NULL AND relay_url NOT GLOB 'TCAT1:*') OR direct_addrs_json NOT GLOB 'TCAT1:*' LIMIT 1",
        "SELECT 1 FROM messages WHERE content NOT GLOB 'TCAT1:*' OR attachments_json NOT GLOB 'TCAT1:*' OR (link_preview_json IS NOT NULL AND link_preview_json NOT GLOB 'TCAT1:*') LIMIT 1",
        "SELECT 1 FROM epoch_keys WHERE length(key_bytes) = 32 OR substr(key_bytes, 1, 4) != X'54434154' LIMIT 1",
        "SELECT 1 FROM group_epoch_bundles WHERE substr(bundle_bytes, 1, 4) != X'54434154' LIMIT 1",
        "SELECT 1 FROM crdt_snapshots WHERE substr(data, 1, 4) != X'54434154' LIMIT 1",
        "SELECT 1 FROM crdt_deltas WHERE substr(data, 1, 4) != X'54434154' LIMIT 1",
    ];
    for sql in CHECKS {
        let found: Option<()> = conn.query_row(sql, [], |_| Ok(())).optional()?;
        if found.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Attaches a private `:memory:` SQLite database (`mem_fts`), creates a standalone FTS5 virtual
/// table strictly in RAM, and indexes all non-deleted decrypted messages from `main.messages`
/// inside a single transaction using cached statements and zero per-row heap allocations.
fn attach_and_populate_memory_fts(
    conn: &mut Connection,
    key: &StorageKey,
) -> Result<(), StateCrdtError> {
    conn.execute_batch(
        "ATTACH DATABASE ':memory:' AS mem_fts;
         PRAGMA mem_fts.journal_mode = OFF;
         PRAGMA mem_fts.synchronous = OFF;
         CREATE VIRTUAL TABLE mem_fts.messages_fts USING fts5(
             content,
             author_id UNINDEXED,
             group_id UNINDEXED,
             channel_id UNINDEXED,
             id UNINDEXED,
             tokenize='unicode61 remove_diacritics 2'
         );",
    )?;

    let tx = conn.transaction()?;
    {
        let mut read_stmt = tx.prepare_cached(
            "SELECT rowid, id, group_id, channel_id, author_id, content
             FROM main.messages
             WHERE deleted = 0",
        )?;
        let mut insert_stmt = tx.prepare_cached(
            "INSERT INTO mem_fts.messages_fts(rowid, content, author_id, group_id, channel_id, id)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut decryptor = key.new_text_decryptor();
        let mut aad_buf = Vec::with_capacity(64);
        const AAD_PREFIX: &[u8] = b"messages.content:";
        let mut rows = read_stmt.query([])?;
        while let Some(row) = rows.next()? {
            let rowid: i64 = row.get(0)?;
            let id = row.get_ref(1)?.as_str().map_err(|e| {
                StateCrdtError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                    1,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                ))
            })?;
            let group_id = row.get_ref(2)?.as_str().map_err(|e| {
                StateCrdtError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                ))
            })?;
            let channel_id = row.get_ref(3)?.as_str().map_err(|e| {
                StateCrdtError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                    3,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                ))
            })?;
            let author_id = row.get_ref(4)?.as_str().map_err(|e| {
                StateCrdtError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                    4,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                ))
            })?;
            let stored_content = row.get_ref(5)?.as_str().map_err(|e| {
                StateCrdtError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                    5,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                ))
            })?;

            aad_buf.clear();
            aad_buf.extend_from_slice(AAD_PREFIX);
            aad_buf.extend_from_slice(id.as_bytes());
            let content = decryptor.decrypt_str(&aad_buf, stored_content)?;
            if !content.trim().is_empty() {
                insert_stmt
                    .execute(params![rowid, content, author_id, group_id, channel_id, id])?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

fn migrate_messages_fts_if_needed(conn: &Connection) -> Result<(), StateCrdtError> {
    let fts_sql: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let needs_rebuild = match fts_sql {
        Some(sql) => {
            let norm = sql.to_ascii_lowercase().replace('"', "'");
            !(norm.contains("content='messages'")
                && norm.contains("content_rowid='rowid'")
                && norm.contains("remove_diacritics 2")
                && norm.contains("id unindexed")
                && !norm.contains("message_id"))
        }
        None => true,
    };
    if needs_rebuild {
        conn.execute_batch(
            "DROP TABLE IF EXISTS messages_fts;
             CREATE VIRTUAL TABLE messages_fts USING fts5(
                 content,
                 author_id UNINDEXED,
                 group_id UNINDEXED,
                 channel_id UNINDEXED,
                 id UNINDEXED,
                 content='messages',
                 content_rowid='rowid',
                 tokenize='unicode61 remove_diacritics 2'
             );
             INSERT INTO messages_fts(messages_fts) VALUES('rebuild');",
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fts_delete_entry(
    conn: &Connection,
    encrypted: bool,
    rowid: i64,
    content: &str,
    author_id: &str,
    group_id: &str,
    channel_id: &str,
    id: &str,
) -> Result<(), StateCrdtError> {
    if encrypted {
        conn.execute(
            "DELETE FROM mem_fts.messages_fts WHERE rowid = ?1",
            params![rowid],
        )?;
    } else {
        conn.execute(
            "INSERT INTO main.messages_fts(messages_fts, rowid, content, author_id, group_id, channel_id, id)
             VALUES('delete', ?1, ?2, ?3, ?4, ?5, ?6)",
            params![rowid, content, author_id, group_id, channel_id, id],
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn fts_insert_entry(
    conn: &Connection,
    encrypted: bool,
    rowid: i64,
    content: &str,
    author_id: &str,
    group_id: &str,
    channel_id: &str,
    id: &str,
) -> Result<(), StateCrdtError> {
    if encrypted {
        conn.execute(
            "INSERT INTO mem_fts.messages_fts(rowid, content, author_id, group_id, channel_id, id)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![rowid, content, author_id, group_id, channel_id, id],
        )?;
    } else {
        conn.execute(
            "INSERT INTO main.messages_fts(rowid, content, author_id, group_id, channel_id, id)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
            params![rowid, content, author_id, group_id, channel_id, id],
        )?;
    }
    Ok(())
}

fn fts_optimize(conn: &Connection, encrypted: bool) -> Result<(), StateCrdtError> {
    let sql = if encrypted {
        "INSERT INTO mem_fts.messages_fts(messages_fts) VALUES('optimize')"
    } else {
        "INSERT INTO main.messages_fts(messages_fts) VALUES('optimize')"
    };
    conn.execute(sql, [])?;
    Ok(())
}

struct RawGroupRow {
    id: String,
    name: String,
    description: Option<String>,
    icon_blob: Option<String>,
    current_epoch: i64,
    member_count: i64,
    unread_count: i64,
    mention_count: i64,
    created_at_ms: i64,
}

fn read_raw_group(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawGroupRow> {
    Ok(RawGroupRow {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        icon_blob: row.get(3)?,
        current_epoch: row.get(4)?,
        member_count: row.get(5)?,
        unread_count: row.get(6)?,
        mention_count: row.get(7)?,
        created_at_ms: row.get(8)?,
    })
}

fn decrypt_group_row(
    raw: RawGroupRow,
    key: Option<&StorageKey>,
) -> Result<GroupSummary, StateCrdtError> {
    let (name, description) = match key {
        Some(sk) => (
            sk.decrypt_text_at_rest(&aad_group_name(&raw.id), &raw.name)?,
            sk.decrypt_opt_text_at_rest(&aad_group_desc(&raw.id), raw.description)?,
        ),
        None => (raw.name, raw.description),
    };
    Ok(GroupSummary {
        id: GroupId::new(raw.id),
        name,
        description,
        icon_blob: raw.icon_blob.map(BlobHash),
        current_epoch: EpochId(raw.current_epoch.max(1) as u64),
        member_count: raw.member_count as u8,
        unread_count: raw.unread_count as u32,
        mention_count: raw.mention_count as u32,
        created_at_ms: raw.created_at_ms as u64,
    })
}

struct RawMessageRow {
    id: String,
    group_id: String,
    channel_id: String,
    author_id: String,
    timestamp_ms: i64,
    content: String,
    edited_at_ms: Option<i64>,
    deleted: i64,
    reply_to: Option<String>,
    attachments_json: String,
    link_preview_json: Option<String>,
    pinned: i64,
}

fn read_raw_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawMessageRow> {
    Ok(RawMessageRow {
        id: row.get(0)?,
        group_id: row.get(1)?,
        channel_id: row.get(2)?,
        author_id: row.get(3)?,
        timestamp_ms: row.get(4)?,
        content: row.get(5)?,
        edited_at_ms: row.get(6)?,
        deleted: row.get(7)?,
        reply_to: row.get(8)?,
        attachments_json: row.get(9)?,
        link_preview_json: row.get(10)?,
        pinned: row.get(11)?,
    })
}

fn decrypt_message_row(
    raw: RawMessageRow,
    key: Option<&StorageKey>,
) -> Result<ChatMessage, StateCrdtError> {
    let (content, attachments_json, link_preview_json) = match key {
        Some(sk) => (
            sk.decrypt_text_at_rest(&aad_msg_content(&raw.id), &raw.content)?,
            sk.decrypt_text_at_rest(&aad_msg_attachments(&raw.id), &raw.attachments_json)?,
            sk.decrypt_opt_text_at_rest(&aad_msg_link_preview(&raw.id), raw.link_preview_json)?,
        ),
        None => (raw.content, raw.attachments_json, raw.link_preview_json),
    };
    let attachments: Vec<AttachmentMeta> =
        serde_json::from_str(&attachments_json).unwrap_or_default();
    let link_preview: Option<LinkPreview> =
        link_preview_json.and_then(|s| serde_json::from_str(&s).ok());

    Ok(ChatMessage {
        id: MessageId::new(raw.id),
        group_id: GroupId::new(raw.group_id),
        channel_id: ChannelId::new(raw.channel_id),
        author_id: PeerId(raw.author_id),
        timestamp_ms: raw.timestamp_ms as u64,
        content,
        edited_at_ms: raw.edited_at_ms.map(|v| v as u64),
        deleted: raw.deleted != 0,
        reply_to: raw.reply_to.map(MessageId::new),
        attachments,
        link_preview,
        reactions: Vec::new(),
        pinned: raw.pinned != 0,
    })
}

fn upsert_message_on_conn(
    conn: &Connection,
    msg: &ChatMessage,
    storage_key: Option<&StorageKey>,
) -> Result<(), StateCrdtError> {
    let encrypted = storage_key.is_some();
    let raw_attachments_json = serde_json::to_string(&msg.attachments)
        .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
    let raw_link_preview_json = msg
        .link_preview
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| StateCrdtError::Codec(e.to_string()))?;

    let existing: Option<(i64, String, String, String, String, String, i64)> = conn
        .query_row(
            "SELECT rowid, content, author_id, group_id, channel_id, id, deleted
             FROM messages WHERE id = ?1",
            params![msg.id.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()?;

    let existing_rowid = existing.as_ref().map(|r| r.0);
    // Deleted rows always persist empty content so a later FTS5 'rebuild' never re-indexes them.
    let effective_content = if msg.deleted {
        ""
    } else {
        msg.content.as_str()
    };
    let (stored_content, stored_attachments_json, stored_link_preview_json) = match storage_key {
        Some(sk) => (
            sk.encrypt_text_at_rest(&aad_msg_content(msg.id.as_str()), effective_content)?,
            sk.encrypt_text_at_rest(&aad_msg_attachments(msg.id.as_str()), &raw_attachments_json)?,
            sk.encrypt_opt_text_at_rest(
                &aad_msg_link_preview(msg.id.as_str()),
                raw_link_preview_json.as_deref(),
            )?,
        ),
        None => (
            effective_content.to_owned(),
            raw_attachments_json,
            raw_link_preview_json,
        ),
    };

    // `ON CONFLICT(id) DO UPDATE` preserves the original author_id/group_id/channel_id columns,
    // so FTS5 must index those exact persisted values to prevent index drift on conflicting ids.
    let (fts_author, fts_group, fts_channel) = match &existing {
        Some((_, _, old_author, old_group, old_channel, _, _)) => (
            old_author.as_str(),
            old_group.as_str(),
            old_channel.as_str(),
        ),
        None => (
            msg.author_id.as_str(),
            msg.group_id.as_str(),
            msg.channel_id.as_str(),
        ),
    };

    // Keep FTS5 synchronized:
    // - Encrypted mode uses standalone `mem_fts.messages_fts`, so delete-by-rowid + insert is O(1).
    // - Legacy unencrypted mode uses external-content `main.messages_fts` delete-command protocol.
    let old_indexed = existing
        .as_ref()
        .is_some_and(|(_, old_content, _, _, _, _, old_deleted)| {
            *old_deleted == 0 && (encrypted || !old_content.trim().is_empty())
        });
    let new_indexed = !msg.deleted && !effective_content.trim().is_empty();
    let fts_unchanged = if encrypted {
        false
    } else {
        match &existing {
            Some((_, old_content, _, _, _, old_id, _)) => {
                old_indexed == new_indexed
                    && (!new_indexed
                        || (old_content == effective_content && old_id == msg.id.as_str()))
            }
            None => !new_indexed,
        }
    };

    if !fts_unchanged
        && old_indexed
        && let Some((rid, old_content, old_author, old_group, old_channel, old_id, _)) = &existing
    {
        fts_delete_entry(
            conn,
            encrypted,
            *rid,
            old_content,
            old_author,
            old_group,
            old_channel,
            old_id,
        )?;
    }

    conn.execute(
        "INSERT INTO messages (id, group_id, channel_id, author_id, timestamp_ms, content, edited_at_ms, deleted, reply_to, attachments_json, link_preview_json, pinned)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET
           content = excluded.content,
           edited_at_ms = excluded.edited_at_ms,
           deleted = excluded.deleted,
           attachments_json = excluded.attachments_json,
           link_preview_json = excluded.link_preview_json,
           pinned = excluded.pinned",
        params![
            msg.id.as_str(),
            msg.group_id.as_str(),
            msg.channel_id.as_str(),
            msg.author_id.as_str(),
            msg.timestamp_ms as i64,
            stored_content,
            msg.edited_at_ms.map(|v| v as i64),
            msg.deleted as i64,
            msg.reply_to.as_ref().map(MessageId::as_str),
            stored_attachments_json,
            stored_link_preview_json,
            msg.pinned as i64,
        ],
    )?;

    if !fts_unchanged && new_indexed {
        let rowid = existing_rowid.unwrap_or_else(|| conn.last_insert_rowid());
        fts_insert_entry(
            conn,
            encrypted,
            rowid,
            effective_content,
            fts_author,
            fts_group,
            fts_channel,
            msg.id.as_str(),
        )?;
    }

    // Sync reactions snapshot if present.
    if !msg.reactions.is_empty() {
        conn.execute(
            "DELETE FROM reactions WHERE message_id = ?1",
            params![msg.id.as_str()],
        )?;
        for summary in &msg.reactions {
            for reactor in &summary.reactors {
                conn.execute(
                    "INSERT OR IGNORE INTO reactions (group_id, channel_id, message_id, emoji, emote_id, reactor_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        msg.group_id.as_str(),
                        msg.channel_id.as_str(),
                        msg.id.as_str(),
                        summary.emoji,
                        summary.emote_id,
                        reactor.as_str(),
                    ],
                )?;
            }
        }
    }
    Ok(())
}

fn load_reactions_for_messages(
    conn: &Connection,
    ids: &[MessageId],
) -> Result<BTreeMap<MessageId, Vec<ReactionSummary>>, StateCrdtError> {
    let mut out: BTreeMap<MessageId, Vec<ReactionSummary>> = BTreeMap::new();
    if ids.is_empty() {
        return Ok(out);
    }

    // Batch-load reactions in a single IN (...) query per chunk (avoiding N+1 SQL queries).
    const SQLITE_IN_CHUNK: usize = 900;
    let mut grouped: BTreeMap<(MessageId, String), (Option<String>, Vec<PeerId>)> = BTreeMap::new();

    for chunk in ids.chunks(SQLITE_IN_CHUNK) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT message_id, emoji, emote_id, reactor_id FROM reactions
             WHERE message_id IN ({placeholders})
             ORDER BY message_id ASC, emoji ASC, reactor_id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let id_strs: Vec<&str> = chunk.iter().map(MessageId::as_str).collect();
        let param_refs: Vec<&dyn rusqlite::ToSql> =
            id_strs.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        let rows = stmt.query_map(param_refs.as_slice(), |row| {
            Ok((
                MessageId::new(row.get::<_, String>(0)?),
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                PeerId(row.get::<_, String>(3)?),
            ))
        })?;
        for row in rows {
            let (msg_id, emoji, emote_id, reactor) = row?;
            let entry = grouped
                .entry((msg_id, emoji))
                .or_insert_with(|| (None, Vec::new()));
            if entry.0.is_none() && emote_id.is_some() {
                entry.0 = emote_id;
            }
            entry.1.push(reactor);
        }
    }

    for ((msg_id, emoji), (emote_id, reactors)) in grouped {
        out.entry(msg_id).or_default().push(ReactionSummary {
            emoji,
            emote_id,
            reactors,
        });
    }
    Ok(out)
}

fn sanitize_fts_query(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| c != '\0' && !c.is_control())
        .collect();
    let terms: Vec<String> = cleaned
        .split_whitespace()
        // Drop bare FTS5 operators/punctuation tokens while preserving words, numbers, CJK, and emoji.
        .filter(|tok| tok.chars().any(|c| c.is_alphanumeric() || !c.is_ascii()))
        .map(|tok| format!("\"{}\"", tok.replace('"', "\"\"")))
        .collect();
    terms.join(" ")
}

fn role_to_str(role: MemberRole) -> &'static str {
    match role {
        MemberRole::Member => "member",
        MemberRole::Moderator => "moderator",
        MemberRole::Admin => "admin",
        MemberRole::Owner => "owner",
    }
}

fn str_to_role(s: &str) -> MemberRole {
    match s {
        "owner" => MemberRole::Owner,
        "admin" => MemberRole::Admin,
        "moderator" => MemberRole::Moderator,
        _ => MemberRole::Member,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_group(id: &str) -> GroupSummary {
        GroupSummary {
            id: GroupId::new(id),
            name: "FTS Test".into(),
            description: None,
            icon_blob: None,
            current_epoch: EpochId::INITIAL,
            member_count: 1,
            unread_count: 0,
            mention_count: 0,
            created_at_ms: 1,
        }
    }

    fn sample_msg(id: &str, group_id: &str, channel_id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            id: MessageId::new(id),
            group_id: GroupId::new(group_id),
            channel_id: ChannelId::new(channel_id),
            author_id: PeerId("peer-1".into()),
            timestamp_ms: 100,
            content: content.into(),
            edited_at_ms: None,
            deleted: false,
            reply_to: None,
            attachments: Vec::new(),
            link_preview: None,
            reactions: Vec::new(),
            pinned: false,
        }
    }

    #[test]
    fn hostile_fts5_queries_never_error() {
        let db = StateDb::open_in_memory().expect("open in-memory db");
        let gid = GroupId::new("g1");
        let cid = ChannelId::new("c1");
        db.upsert_group(&sample_group("g1")).expect("upsert group");
        db.upsert_message(&sample_msg("m1", "g1", "c1", "hello world foobar test"))
            .expect("upsert msg 1");
        db.upsert_message(&sample_msg("m2", "g1", "c1", "fire 🔥 rocket launch"))
            .expect("upsert msg 2");

        let hostile_queries = [
            "",
            "   ",
            "\"",
            "\"\"",
            "\"\"\"",
            "\"hello",
            "hello\"",
            "AND",
            "OR",
            "NOT",
            "NEAR/3",
            "*",
            "foo*bar",
            "(test",
            "test)",
            "-",
            "-foo",
            "+hello",
            "^start",
            "content:hello",
            "\"\" OR \"\"",
            "hello\0world",
            "hello\r\nworld",
            "(()))***---",
        ];

        for q in hostile_queries {
            let res = db.search_messages(&gid, Some(&cid), q, 20);
            assert!(res.is_ok(), "FTS5 query {q:?} must never fail: {res:?}");
        }

        // Valid words and emoji still match as expected.
        assert_eq!(
            db.search_messages(&gid, Some(&cid), "hello", 10)
                .expect("hello search")
                .len(),
            1
        );
        assert_eq!(
            db.search_messages(&gid, Some(&cid), "\"hello", 10)
                .expect("unmatched quote hello search")
                .len(),
            1
        );
        assert_eq!(
            db.search_messages(&gid, Some(&cid), "test", 10)
                .expect("test search")
                .len(),
            1
        );
        assert_eq!(
            db.search_messages(&gid, Some(&cid), "fire", 10)
                .expect("fire search")
                .len(),
            1
        );
    }

    #[test]
    fn schema_creates_hot_path_indexes() {
        let db = StateDb::open_in_memory().expect("open db");
        let conn = db.conn.lock();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .expect("query indexes");
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .expect("map indexes")
            .collect::<Result<_, _>>()
            .expect("collect indexes");
        for expected in [
            "idx_channels_group_pos",
            "idx_members_peer_revoked",
            "idx_emotes_group_name",
            "idx_pinned_messages_lookup",
            "idx_known_peers_last_seen",
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "missing expected index {expected}; found {names:?}"
            );
        }
    }

    #[test]
    fn external_content_fts5_search_edit_delete_diacritics_and_integrity() {
        let db = StateDb::open_in_memory().expect("open db");
        let gid = GroupId::new("g-fts");
        let cid = ChannelId::new("c-fts");
        db.upsert_group(&sample_group("g-fts")).unwrap();

        let mut msg = sample_msg(
            "m1",
            "g-fts",
            "c-fts",
            "meeting at the café tomorrow morning",
        );
        db.upsert_message(&msg).unwrap();

        // Diacritics removed by unicode61 remove_diacritics 2.
        let hits = db.search_messages(&gid, Some(&cid), "cafe", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].snippet, msg.content);

        // Edit message: old token removed, new token searchable.
        msg.content = "meeting moved to the bakery downtown".into();
        msg.edited_at_ms = Some(200);
        db.upsert_message(&msg).unwrap();
        assert!(
            db.search_messages(&gid, Some(&cid), "cafe", 10)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.search_messages(&gid, Some(&cid), "bakery", 10)
                .unwrap()
                .len(),
            1
        );

        // Upsert with whitespace-only content removes from FTS cleanly.
        msg.content = "   ".into();
        db.upsert_message(&msg).unwrap();
        assert!(
            db.search_messages(&gid, Some(&cid), "bakery", 10)
                .unwrap()
                .is_empty()
        );

        // Restore non-empty content then soft-delete via mark_message_deleted.
        msg.content = "zephyr phoenix aurora".into();
        db.upsert_message(&msg).unwrap();
        assert_eq!(
            db.search_messages(&gid, Some(&cid), "zephyr", 10)
                .unwrap()
                .len(),
            1
        );
        db.mark_message_deleted(&msg.id).unwrap();
        assert!(
            db.search_messages(&gid, Some(&cid), "zephyr", 10)
                .unwrap()
                .is_empty()
        );

        // Verify FTS5 internal integrity check passes cleanly.
        let conn = db.conn.lock();
        conn.execute(
            "INSERT INTO messages_fts(messages_fts) VALUES('integrity-check')",
            [],
        )
        .expect("FTS5 integrity-check must pass");
    }

    #[test]
    fn legacy_standalone_fts5_migrates_losslessly_and_shrinks_db() {
        let dir =
            std::env::temp_dir().join(format!("truongchat_fts_migrate_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("truongchat.db");

        // Build a DB with the legacy standalone FTS5 table (duplicated content).
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE groups (
                     id TEXT PRIMARY KEY,
                     name TEXT NOT NULL,
                     description TEXT,
                     icon_blob TEXT,
                     current_epoch INTEGER NOT NULL DEFAULT 1,
                     member_count INTEGER NOT NULL DEFAULT 1,
                     unread_count INTEGER NOT NULL DEFAULT 0,
                     mention_count INTEGER NOT NULL DEFAULT 0,
                     created_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE messages (
                     id TEXT PRIMARY KEY,
                     group_id TEXT NOT NULL,
                     channel_id TEXT NOT NULL,
                     author_id TEXT NOT NULL,
                     timestamp_ms INTEGER NOT NULL,
                     content TEXT NOT NULL,
                     edited_at_ms INTEGER,
                     deleted INTEGER NOT NULL DEFAULT 0,
                     reply_to TEXT,
                     attachments_json TEXT NOT NULL DEFAULT '[]',
                     link_preview_json TEXT,
                     pinned INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE VIRTUAL TABLE messages_fts USING fts5(
                     message_id UNINDEXED,
                     group_id UNINDEXED,
                     channel_id UNINDEXED,
                     content
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO groups (id, name, created_at_ms) VALUES ('g1', 'Legacy', 1)",
                [],
            )
            .unwrap();
            for i in 0..1000 {
                let id = format!("m{i}");
                let content = format!(
                    "legacy standalone message #{i} discussing distributed storage efficiency, incremental vacuum, and deduplicated full text search indexing"
                );
                conn.execute(
                    "INSERT INTO messages (id, group_id, channel_id, author_id, timestamp_ms, content)
                     VALUES (?1, 'g1', 'c1', 'peer-1', ?2, ?3)",
                    params![id, i as i64, content],
                )
                .unwrap();
                let rid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO messages_fts (rowid, message_id, group_id, channel_id, content)
                     VALUES (?1, ?2, 'g1', 'c1', ?3)",
                    params![rid, id, content],
                )
                .unwrap();
            }
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        // Reopen with StateDb — should seamlessly migrate and rebuild external-content FTS5.
        {
            let db = StateDb::open(&db_path).expect("migrate legacy db");
            let sql: String = db
                .conn
                .lock()
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'messages_fts'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                sql.to_ascii_lowercase().contains("content='messages'"),
                "expected external-content FTS5, got: {sql}"
            );
            let hits = db
                .search_messages(&GroupId::new("g1"), None, "deduplicated", 20)
                .unwrap();
            assert_eq!(hits.len(), 20);
            db.conn
                .lock()
                .execute(
                    "INSERT INTO messages_fts(messages_fts) VALUES('integrity-check')",
                    [],
                )
                .expect("post-migration integrity-check");
        }

        // Also compare IDENTICAL schema standalone FTS5 vs external-content FTS5 (both with auto_vacuum = INCREMENTAL).
        let standalone_cmp_path = dir.join("truongchat_standalone_cmp.db");
        let standalone_cmp_size = {
            let conn = Connection::open(&standalone_cmp_path).unwrap();
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
                .unwrap();
            conn.execute_batch(SCHEMA_SQL).unwrap();
            conn.execute_batch(
                "DROP TABLE IF EXISTS messages_fts;
                 CREATE VIRTUAL TABLE messages_fts USING fts5(
                     message_id UNINDEXED,
                     group_id UNINDEXED,
                     channel_id UNINDEXED,
                     content
                 );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO groups (id, name, created_at_ms) VALUES ('g1', 'Standalone', 1)",
                [],
            )
            .unwrap();
            for i in 0..1000 {
                let id = format!("m{i}");
                let content = format!(
                    "legacy standalone message #{i} discussing distributed storage efficiency, incremental vacuum, and deduplicated full text search indexing"
                );
                conn.execute(
                    "INSERT INTO messages (id, group_id, channel_id, author_id, timestamp_ms, content)
                     VALUES (?1, 'g1', 'c1', 'peer-1', ?2, ?3)",
                    params![id, i as i64, content],
                )
                .unwrap();
                let rid = conn.last_insert_rowid();
                conn.execute(
                    "INSERT INTO messages_fts (rowid, message_id, group_id, channel_id, content)
                     VALUES (?1, ?2, 'g1', 'c1', ?3)",
                    params![rid, id, content],
                )
                .unwrap();
            }
            conn.execute_batch(
                "INSERT INTO messages_fts(messages_fts) VALUES('optimize');
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
            std::fs::metadata(&standalone_cmp_path).unwrap().len()
        };

        let ext_path = dir.join("truongchat_ext.db");
        let (ext_before_delete, ext_after_delete) = {
            let db = StateDb::open(&ext_path).unwrap();
            db.upsert_group(&sample_group("g1")).unwrap();
            let msgs: Vec<ChatMessage> = (0..1000)
                .map(|i| {
                    sample_msg(
                        &format!("m{i}"),
                        "g1",
                        "c1",
                        &format!(
                            "legacy standalone message #{i} discussing distributed storage efficiency, incremental vacuum, and deduplicated full text search indexing"
                        ),
                    )
                })
                .collect();
            db.upsert_messages_batch(&msgs).unwrap();
            db.maintenance_checkpoint_with_truncate(true).unwrap();
            let before = std::fs::metadata(&ext_path).unwrap().len();

            db.delete_group(&GroupId::new("g1")).unwrap();
            db.optimize_and_full_incremental_vacuum().unwrap();
            let after = std::fs::metadata(&ext_path).unwrap().len();
            (before, after)
        };

        println!(
            "FTS5_SIZE_BENCH standalone_same_schema_b={standalone_cmp_size} external_content_b={ext_before_delete} savings_pct={:.1}% after_delete_vacuum_b={ext_after_delete} shrunk_pct={:.1}%",
            (1.0 - (ext_before_delete as f64 / standalone_cmp_size as f64)) * 100.0,
            (1.0 - (ext_after_delete as f64 / ext_before_delete as f64)) * 100.0,
        );
        assert!(
            ext_before_delete < standalone_cmp_size,
            "external-content FTS5 ({ext_before_delete} B) must be smaller than standalone ({standalone_cmp_size} B)"
        );
        assert!(
            ext_after_delete < ext_before_delete,
            "optimize + incremental_vacuum + TRUNCATE must shrink DB file ({ext_after_delete} B vs {ext_before_delete} B)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_peers_upsert_preserves_existing_addrs() {
        let db = StateDb::open_in_memory().unwrap();
        let gid = GroupId::new("g-kp");
        let peer = PeerId("peer-alpha".into());
        db.upsert_group(&sample_group("g-kp")).unwrap();

        db.upsert_known_peer(&KnownPeerRecord {
            group_id: gid.clone(),
            peer_id: peer.clone(),
            relay_url: Some("https://relay.example.com".into()),
            direct_addrs: vec!["127.0.0.1:12345".into()],
            last_seen_ms: 100,
        })
        .unwrap();

        // Sighting with empty addrs must advance last_seen_ms without wiping relay/direct addrs.
        db.upsert_known_peer(&KnownPeerRecord {
            group_id: gid.clone(),
            peer_id: peer.clone(),
            relay_url: None,
            direct_addrs: Vec::new(),
            last_seen_ms: 500,
        })
        .unwrap();

        let peers = db.list_known_peers(&gid).unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(
            peers[0].relay_url.as_deref(),
            Some("https://relay.example.com")
        );
        assert_eq!(peers[0].direct_addrs, vec!["127.0.0.1:12345".to_owned()]);
        assert_eq!(peers[0].last_seen_ms, 500);
    }

    #[test]
    fn fts5_conflict_metadata_deleted_content_and_known_peers_cap() {
        let db = StateDb::open_in_memory().unwrap();
        let gid = GroupId::new("g-audit");
        let cid = ChannelId::new("c-audit");
        db.upsert_group(&sample_group("g-audit")).unwrap();

        let mut msg = sample_msg("m-conflict", "g-audit", "c-audit", "original alpha phrase");
        db.upsert_message(&msg).unwrap();

        // Update with mismatched author/group/channel on conflict: FTS5 must stay in sync with
        // the persisted row's original metadata and pass integrity-check.
        msg.author_id = PeerId("spoofed-author".into());
        msg.group_id = GroupId::new("other-group");
        msg.channel_id = ChannelId::new("other-channel");
        msg.content = "updated beta phrase".into();
        db.upsert_message(&msg).unwrap();

        let hits = db.search_messages(&gid, Some(&cid), "beta", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id.as_str(), "m-conflict");

        // Upsert deleted = true with non-empty content must scrub content so rebuild never indexes it.
        msg.deleted = true;
        msg.content = "secret deleted payload".into();
        db.upsert_message(&msg).unwrap();
        let stored = db.get_message(&msg.id).unwrap().unwrap();
        assert!(stored.deleted);
        assert_eq!(stored.content, "");

        db.conn
            .lock()
            .execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('integrity-check');")
            .expect("FTS5 integrity-check must pass after conflict + deleted upsert");

        // known_peers must cap at 128 per group, keeping the most recently seen.
        for i in 0..160u64 {
            db.upsert_known_peer(&KnownPeerRecord {
                group_id: gid.clone(),
                peer_id: PeerId(format!("peer-{i:03}")),
                relay_url: None,
                direct_addrs: Vec::new(),
                last_seen_ms: 1000 + i,
            })
            .unwrap();
        }
        let peers = db.list_known_peers(&gid).unwrap();
        assert_eq!(peers.len(), 128);
        assert_eq!(peers[0].peer_id.as_str(), "peer-159");
        assert_eq!(peers[127].peer_id.as_str(), "peer-032");
    }

    #[test]
    fn maintenance_prunes_stale_non_member_known_peers_only() {
        let db = StateDb::open_in_memory().unwrap();
        let gid = GroupId::new("g-hygiene");
        db.upsert_group(&sample_group("g-hygiene")).unwrap();

        let now = now_ms();
        let old_ts = now.saturating_sub(95 * 24 * 60 * 60 * 1000);
        let recent_ts = now.saturating_sub(10 * 24 * 60 * 60 * 1000);

        let active_member = PeerId("peer-active-old".into());
        let revoked_member = PeerId("peer-revoked-old".into());
        let stale_stranger = PeerId("peer-stranger-old".into());
        let recent_stranger = PeerId("peer-stranger-recent".into());

        db.upsert_member(
            &gid,
            &MemberRecord {
                peer_id: active_member.clone(),
                x25519_pubkey: X25519PublicKey::from_bytes([1u8; 32]),
                role: MemberRole::Member,
                profile: UserProfile::default(),
                joined_at_ms: old_ts,
                revoked: false,
                revoked_at_ms: None,
                devices: Vec::new(),
            },
        )
        .unwrap();
        db.upsert_member(
            &gid,
            &MemberRecord {
                peer_id: revoked_member.clone(),
                x25519_pubkey: X25519PublicKey::from_bytes([2u8; 32]),
                role: MemberRole::Member,
                profile: UserProfile::default(),
                joined_at_ms: old_ts,
                revoked: true,
                revoked_at_ms: Some(old_ts),
                devices: Vec::new(),
            },
        )
        .unwrap();

        for (pid, last_seen_ms) in [
            (&active_member, old_ts),
            (&revoked_member, old_ts),
            (&stale_stranger, old_ts),
            (&recent_stranger, recent_ts),
        ] {
            db.upsert_known_peer(&KnownPeerRecord {
                group_id: gid.clone(),
                peer_id: pid.clone(),
                relay_url: None,
                direct_addrs: vec!["127.0.0.1:9000".into()],
                last_seen_ms,
            })
            .unwrap();
        }

        db.maintenance_checkpoint_with_truncate(false).unwrap();
        let remaining: Vec<PeerId> = db
            .list_known_peers(&gid)
            .unwrap()
            .into_iter()
            .map(|r| r.peer_id)
            .collect();
        assert!(remaining.contains(&active_member));
        assert!(remaining.contains(&recent_stranger));
        assert!(!remaining.contains(&revoked_member));
        assert!(!remaining.contains(&stale_stranger));
    }
}
