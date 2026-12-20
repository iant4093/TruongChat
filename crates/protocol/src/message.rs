//! Chat messages, content-addressed attachments, sender-generated link previews, reactions, and custom emotes.

use serde::{Deserialize, Serialize};

use crate::ids::{BlobHash, ChannelId, GroupId, MessageId, PeerId};

/// Content-addressed attachment metadata (actual bytes transferred via `iroh-blobs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    pub blob_hash: BlobHash,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub blurhash: Option<String>,
    pub thumb_blob_hash: Option<BlobHash>,
    /// Number of currently known online group peers seeding this blob.
    pub seeder_count: u8,
}

/// Sender-generated link preview embedded directly into a `ChatMessage`.
///
/// Privacy rule: Receivers MUST NEVER perform outbound HTTP requests to generate link previews;
/// only the sender may opt-in to attach a sanitized preview (`thumb_data_url` capped at 64 KiB).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkPreview {
    pub url: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub site_name: Option<String>,
    /// Optional sender-embedded `data:image/...` thumbnail (bounded by `MAX_LINK_PREVIEW_THUMB_BYTES`).
    pub thumb_data_url: Option<String>,
}

/// Aggregated reactions for a single emoji on a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionSummary {
    pub emoji: String,
    pub emote_id: Option<String>,
    pub reactors: Vec<PeerId>,
}

/// Incremental reaction toggle event emitted when a peer adds or removes a reaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionUpdate {
    pub group_id: GroupId,
    pub channel_id: ChannelId,
    pub message_id: MessageId,
    pub emoji: String,
    pub emote_id: Option<String>,
    pub reactor_id: PeerId,
    pub added: bool,
    pub timestamp_ms: u64,
}

/// Group-scoped custom static or animated emote backed by a content-addressed blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomEmote {
    pub id: String,
    pub group_id: GroupId,
    pub name: String,
    pub blob_hash: BlobHash,
    pub animated: bool,
    pub mime_type: String,
    pub uploader_id: PeerId,
    pub created_at_ms: u64,
}

/// A single chat message stored in a monthly Loro CRDT shard and indexed in SQLite FTS5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: MessageId,
    pub group_id: GroupId,
    pub channel_id: ChannelId,
    pub author_id: PeerId,
    pub timestamp_ms: u64,
    pub content: String,
    pub edited_at_ms: Option<u64>,
    pub deleted: bool,
    pub reply_to: Option<MessageId>,
    pub attachments: Vec<AttachmentMeta>,
    pub link_preview: Option<LinkPreview>,
    pub reactions: Vec<ReactionSummary>,
    pub pinned: bool,
}
