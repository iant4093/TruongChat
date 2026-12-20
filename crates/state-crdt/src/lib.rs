//! Loro CRDT monthly-sharded state engine and SQLite FTS5 search projection (Phase 2 Lane B).
//!
//! Uses a sparse container schema (one `LoroDoc` per `(group_id, channel_id, YYYY-MM)` shard)
//! with two-tier persistence: fast active Loro snapshots and gzip-compressed monthly archives.

use thiserror::Error;
use truongchat_protocol::MAX_GROUP_MEMBERS;

/// Errors returned by the CRDT persistence and SQLite FTS5 indexing layer.
#[derive(Debug, Error)]
pub enum StateCrdtError {
    #[error("not yet implemented: {0}")]
    Unimplemented(&'static str),
    #[error("protocol error: {0}")]
    Protocol(#[from] truongchat_protocol::ProtocolError),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Returns the enforced maximum active member limit per group.
pub const fn max_group_members() -> usize {
    MAX_GROUP_MEMBERS
}
