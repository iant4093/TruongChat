//! SQLite WAL + FTS5 derived read store for instant queries, BM25 full-text search,
//! epoch key persistence, and LRU blob quota accounting.

use std::collections::BTreeMap;
use std::path::Path;

use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use truongchat_protocol::{
    AttachmentMeta, BlobHash, ChannelId, ChannelKind, ChannelMeta, ChatMessage, CustomEmote,
    DeviceRecord, EpochId, GroupId, GroupSummary, LinkPreview, MemberRecord, MemberRole, MessageId,
    PeerId, ReactionSummary, ReactionUpdate, SearchResult, UserProfile, X25519PublicKey,
};

use crate::StateCrdtError;
use crate::crypto::EpochKey;

/// Metadata record for a cached content-addressed blob managed by LRU quota GC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobCacheEntry {
    pub hash: BlobHash,
    pub group_id: GroupId,
    pub size_bytes: u64,
    pub last_accessed_ms: u64,
    pub pinned: bool,
}

/// Thread-safe SQLite WAL + FTS5 database handle.
pub struct StateDb {
    conn: Mutex<Connection>,
}

impl StateDb {
    /// Opens (or creates) a WAL-mode SQLite database at `path`.
    pub fn open(path: &Path) -> Result<Self, StateCrdtError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::init_conn(conn)
    }

    /// Opens an in-memory SQLite database with FTS5 enabled (ideal for tests).
    pub fn open_in_memory() -> Result<Self, StateCrdtError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn)
    }

    fn init_conn(conn: Connection) -> Result<Self, StateCrdtError> {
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
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn upsert_group(&self, group: &GroupSummary) -> Result<(), StateCrdtError> {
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
                group.name,
                group.description,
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
        conn.query_row(
            "SELECT id, name, description, icon_blob, current_epoch, member_count, unread_count, mention_count, created_at_ms
             FROM groups WHERE id = ?1",
            params![group_id.as_str()],
            row_to_group,
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn list_groups(&self) -> Result<Vec<GroupSummary>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, description, icon_blob, current_epoch, member_count, unread_count, mention_count, created_at_ms
             FROM groups ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_group)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_group(&self, group_id: &GroupId) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT rowid FROM messages WHERE group_id = ?1)",
            params![group_id.as_str()],
        )?;
        conn.execute(
            "DELETE FROM groups WHERE id = ?1",
            params![group_id.as_str()],
        )?;
        Ok(())
    }

    pub fn upsert_channel(&self, channel: &ChannelMeta) -> Result<(), StateCrdtError> {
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
                channel.name,
                channel.topic,
                kind_str,
                channel.position as i64,
                channel.created_at_ms as i64,
                channel.archived as i64,
            ],
        )?;
        Ok(())
    }

    pub fn delete_channel(&self, channel_id: &ChannelId) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        conn.execute(
            "DELETE FROM messages_fts WHERE rowid IN (SELECT rowid FROM messages WHERE channel_id = ?1)",
            params![channel_id.as_str()],
        )?;
        conn.execute(
            "DELETE FROM channels WHERE id = ?1",
            params![channel_id.as_str()],
        )?;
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
        Ok(rows)
    }

    pub fn upsert_member(
        &self,
        group_id: &GroupId,
        member: &MemberRecord,
    ) -> Result<(), StateCrdtError> {
        let profile_json = serde_json::to_string(&member.profile)
            .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
        let devices_json = serde_json::to_string(&member.devices)
            .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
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
                let role_str: String = row.get(2)?;
                let profile_json: String = row.get(3)?;
                let devices_json: String = row.get(7)?;
                let profile: UserProfile = serde_json::from_str(&profile_json).unwrap_or_default();
                let devices: Vec<DeviceRecord> =
                    serde_json::from_str(&devices_json).unwrap_or_default();
                Ok(MemberRecord {
                    peer_id: PeerId(row.get(0)?),
                    x25519_pubkey: X25519PublicKey(row.get(1)?),
                    role: str_to_role(&role_str),
                    profile,
                    joined_at_ms: row.get::<_, i64>(4)? as u64,
                    revoked: row.get::<_, i64>(5)? != 0,
                    revoked_at_ms: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
                    devices,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Inserts or updates a chat message and keeps `messages_fts` strictly synchronized.
    pub fn upsert_message(&self, msg: &ChatMessage) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        upsert_message_on_conn(&conn, msg)
    }

    /// Inserts or updates a batch of chat messages inside a single SQLite transaction.
    pub fn upsert_messages_batch(&self, msgs: &[ChatMessage]) -> Result<(), StateCrdtError> {
        if msgs.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        for msg in msgs {
            upsert_message_on_conn(&tx, msg)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn mark_message_deleted(&self, message_id: &MessageId) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        let rowid: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM messages WHERE id = ?1",
                params![message_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        conn.execute(
            "UPDATE messages SET deleted = 1, content = '' WHERE id = ?1",
            params![message_id.as_str()],
        )?;
        if let Some(rid) = rowid {
            conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![rid])?;
        }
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
        let mut msg = conn
            .query_row(
                "SELECT id, group_id, channel_id, author_id, timestamp_ms, content, edited_at_ms, deleted, reply_to, attachments_json, link_preview_json, pinned
                 FROM messages WHERE id = ?1",
                params![message_id.as_str()],
                row_to_message,
            )
            .optional()?;
        if let Some(ref mut m) = msg {
            m.reactions = load_reactions_for_messages(&conn, std::slice::from_ref(&m.id))?
                .remove(&m.id)
                .unwrap_or_default();
        }
        Ok(msg)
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
        let mut msgs = if let Some(before) = before_timestamp_ms {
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
                row_to_message,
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
                row_to_message,
            )?
            .collect::<Result<Vec<_>, _>>()?
        };

        let has_more = msgs.len() as i64 > limit.max(1) as i64;
        if has_more {
            msgs.pop();
        }
        msgs.reverse();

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
        let mut hits: Vec<(ChatMessage, String, f64)> = if let Some(ch) = channel_id {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned,
                        snippet(messages_fts, 3, '<b>', '</b>', '…', 16),
                        bm25(messages_fts)
                 FROM messages_fts
                 JOIN messages m ON m.id = messages_fts.message_id
                 WHERE messages_fts MATCH ?1 AND m.group_id = ?2 AND m.channel_id = ?3 AND m.deleted = 0
                 ORDER BY bm25(messages_fts) ASC, m.timestamp_ms DESC, m.id ASC
                 LIMIT ?4",
            )?;
            stmt.query_map(
                params![fts_query, group_id.as_str(), ch.as_str(), max_rows],
                |row| {
                    Ok((
                        row_to_message(row)?,
                        row.get::<_, String>(12)?,
                        row.get::<_, f64>(13)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned,
                        snippet(messages_fts, 3, '<b>', '</b>', '…', 16),
                        bm25(messages_fts)
                 FROM messages_fts
                 JOIN messages m ON m.id = messages_fts.message_id
                 WHERE messages_fts MATCH ?1 AND m.group_id = ?2 AND m.deleted = 0
                 ORDER BY bm25(messages_fts) ASC, m.timestamp_ms DESC, m.id ASC
                 LIMIT ?3",
            )?;
            stmt.query_map(params![fts_query, group_id.as_str(), max_rows], |row| {
                Ok((
                    row_to_message(row)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, f64>(13)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };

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
                emote.name,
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
        Ok(rows)
    }

    pub fn list_pinned(
        &self,
        group_id: &GroupId,
        channel_id: Option<&ChannelId>,
    ) -> Result<Vec<ChatMessage>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut msgs = if let Some(ch) = channel_id {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned
                 FROM pinned_messages p
                 JOIN messages m ON m.id = p.message_id
                 WHERE p.group_id = ?1 AND p.channel_id = ?2 AND m.deleted = 0
                 ORDER BY p.pinned_at_ms DESC",
            )?;
            stmt.query_map(params![group_id.as_str(), ch.as_str()], row_to_message)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.group_id, m.channel_id, m.author_id, m.timestamp_ms, m.content, m.edited_at_ms, m.deleted, m.reply_to, m.attachments_json, m.link_preview_json, m.pinned
                 FROM pinned_messages p
                 JOIN messages m ON m.id = p.message_id
                 WHERE p.group_id = ?1 AND m.deleted = 0
                 ORDER BY p.pinned_at_ms DESC",
            )?;
            stmt.query_map(params![group_id.as_str()], row_to_message)?
                .collect::<Result<Vec<_>, _>>()?
        };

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
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO epoch_keys (group_id, epoch_id, key_bytes, created_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(group_id, epoch_id) DO UPDATE SET key_bytes = excluded.key_bytes",
            params![
                group_id.as_str(),
                epoch_id.value() as i64,
                key.as_bytes().as_slice(),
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
            let arr: [u8; 32] = bytes.try_into().map_err(|_| {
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
            let arr: [u8; 32] = bytes.try_into().map_err(|_| {
                StateCrdtError::Crypto("stored epoch key has invalid byte length".into())
            })?;
            Ok((EpochId(epoch.max(1) as u64), EpochKey::from_bytes(arr)))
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
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO crdt_snapshots (shard_key, kind, data, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(shard_key) DO UPDATE SET
               kind = excluded.kind,
               data = excluded.data,
               updated_at_ms = excluded.updated_at_ms",
            params![key, kind, bytes, updated_at_ms as i64],
        )?;
        Ok(())
    }

    pub fn load_crdt_snapshot(
        &self,
        key: &str,
    ) -> Result<Option<(String, Vec<u8>)>, StateCrdtError> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT kind, data FROM crdt_snapshots WHERE shard_key = ?1",
            params![key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(Into::into)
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
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO crdt_deltas (shard_key, data) VALUES (?1, ?2)",
            params![key, bytes],
        )?;
        Ok(())
    }

    pub fn load_crdt_deltas(&self, key: &str) -> Result<Vec<Vec<u8>>, StateCrdtError> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT data FROM crdt_deltas WHERE shard_key = ?1 ORDER BY seq ASC")?;
        let rows = stmt
            .query_map(params![key], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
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

    /// Runs passive WAL checkpointing, FTS5 segment optimization, and SQLite planner optimization.
    pub fn maintenance_checkpoint(&self) -> Result<(), StateCrdtError> {
        self.maintenance_checkpoint_with_truncate(false)
    }

    /// Runs WAL checkpointing (`TRUNCATE` when idle/requested, otherwise `PASSIVE`),
    /// FTS5 segment optimization, and SQLite `PRAGMA optimize`.
    pub fn maintenance_checkpoint_with_truncate(
        &self,
        truncate: bool,
    ) -> Result<(), StateCrdtError> {
        let conn = self.conn.lock();
        let pragma = if truncate {
            "PRAGMA wal_checkpoint(TRUNCATE);"
        } else {
            "PRAGMA wal_checkpoint(PASSIVE);"
        };
        conn.execute_batch(pragma)?;
        conn.execute(
            "INSERT INTO messages_fts(messages_fts) VALUES('optimize')",
            [],
        )?;
        conn.execute_batch("PRAGMA optimize;")?;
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

CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
    message_id UNINDEXED,
    group_id UNINDEXED,
    channel_id UNINDEXED,
    content
);
";

fn row_to_group(row: &rusqlite::Row<'_>) -> rusqlite::Result<GroupSummary> {
    Ok(GroupSummary {
        id: GroupId::new(row.get::<_, String>(0)?),
        name: row.get(1)?,
        description: row.get(2)?,
        icon_blob: row.get::<_, Option<String>>(3)?.map(BlobHash),
        current_epoch: EpochId(row.get::<_, i64>(4)?.max(1) as u64),
        member_count: row.get::<_, i64>(5)? as u8,
        unread_count: row.get::<_, i64>(6)? as u32,
        mention_count: row.get::<_, i64>(7)? as u32,
        created_at_ms: row.get::<_, i64>(8)? as u64,
    })
}

fn row_to_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChatMessage> {
    let attachments_json: String = row.get(9)?;
    let link_preview_json: Option<String> = row.get(10)?;
    let attachments: Vec<AttachmentMeta> =
        serde_json::from_str(&attachments_json).unwrap_or_default();
    let link_preview: Option<LinkPreview> =
        link_preview_json.and_then(|s| serde_json::from_str(&s).ok());

    Ok(ChatMessage {
        id: MessageId::new(row.get::<_, String>(0)?),
        group_id: GroupId::new(row.get::<_, String>(1)?),
        channel_id: ChannelId::new(row.get::<_, String>(2)?),
        author_id: PeerId(row.get(3)?),
        timestamp_ms: row.get::<_, i64>(4)? as u64,
        content: row.get(5)?,
        edited_at_ms: row.get::<_, Option<i64>>(6)?.map(|v| v as u64),
        deleted: row.get::<_, i64>(7)? != 0,
        reply_to: row.get::<_, Option<String>>(8)?.map(MessageId::new),
        attachments,
        link_preview,
        reactions: Vec::new(),
        pinned: row.get::<_, i64>(11)? != 0,
    })
}

fn upsert_message_on_conn(conn: &Connection, msg: &ChatMessage) -> Result<(), StateCrdtError> {
    let attachments_json = serde_json::to_string(&msg.attachments)
        .map_err(|e| StateCrdtError::Codec(e.to_string()))?;
    let link_preview_json = msg
        .link_preview
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| StateCrdtError::Codec(e.to_string()))?;

    let existing_rowid: Option<i64> = conn
        .query_row(
            "SELECT rowid FROM messages WHERE id = ?1",
            params![msg.id.as_str()],
            |row| row.get(0),
        )
        .optional()?;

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
            msg.content,
            msg.edited_at_ms.map(|v| v as i64),
            msg.deleted as i64,
            msg.reply_to.as_ref().map(MessageId::as_str),
            attachments_json,
            link_preview_json,
            msg.pinned as i64,
        ],
    )?;

    // Keep FTS5 synchronized using O(log N) rowid lookups instead of scanning UNINDEXED message_id.
    let rowid = match existing_rowid {
        Some(rid) => {
            conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", params![rid])?;
            rid
        }
        None => conn.last_insert_rowid(),
    };
    if !msg.deleted && !msg.content.trim().is_empty() {
        conn.execute(
            "INSERT INTO messages_fts (rowid, message_id, group_id, channel_id, content)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                rowid,
                msg.id.as_str(),
                msg.group_id.as_str(),
                msg.channel_id.as_str(),
                msg.content,
            ],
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
        ] {
            assert!(
                names.iter().any(|n| n == expected),
                "missing expected index {expected}; found {names:?}"
            );
        }
    }
}
