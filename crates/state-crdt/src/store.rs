//! Unified `StateStore` combining `StateDb` (SQLite WAL + FTS5) with a bounded LRU cache of
//! monthly-sharded Loro CRDT documents (`GroupCrdtDoc` + `ChannelShardDoc`), append-only
//! incremental delta journaling, atomic snapshot compaction, and gzip-compressed prior-month
//! `ShallowSnapshot` freezing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use truongchat_protocol::{
    BlobHash, CapabilityMutation, ChannelId, ChannelKind, ChannelMeta, ChatMessage, CustomEmote,
    EpochId, EpochKeyBundle, GroupId, GroupSummary, MemberRecord, MemberRole, MessageId, PeerId,
    PeerSafetyNumber, ReactionUpdate, SearchResult, ShardKey, SignedCapability, UserProfile,
};

use crate::StateCrdtError;
use crate::app_lock::{StorageKey, atomic_write_private};
use crate::crdt::{
    ChannelShardDoc, GroupCrdtDoc, previous_year_month, year_month_from_timestamp_ms,
};
use crate::crypto::{EpochKey, create_epoch_key_bundle, sign_capability, unwrap_epoch_key};
use crate::db::{DB_FILENAME, StateDb};
use crate::identity::LocalIdentity;
use crate::now_ms;

const SNAPSHOT_KIND_GROUP: &str = "group";
const SNAPSHOT_KIND_SHARD: &str = "shard";
const SNAPSHOT_KIND_ARCHIVE: &str = "shard_archive";

const SNAP_EXT: &str = ".snap";
const DELTA_LOG_EXT: &str = ".delta.log";
const ARCHIVE_EXT: &str = ".archive.gz";
/// 4-byte magic prefix marking a fast-gzip-compressed active `.snap` file.
const SNAP_COMPRESSED_MAGIC: &[u8; 4] = b"TCSG";
/// Safety cap when decompressing an on-disk `.snap` file (256 MiB).
const MAX_DECOMPRESSED_SNAP_BYTES: u64 = 256 * 1024 * 1024;

/// Default maximum number of active `ChannelShardDoc`s kept resident in RAM.
pub const DEFAULT_MAX_CACHED_SHARDS: usize = 8;
/// Default number of incremental delta writes before auto-compacting a shard snapshot.
pub const DEFAULT_COMPACT_DELTA_COUNT: usize = 200;
/// Default journal byte threshold before auto-compacting a shard snapshot (256 KiB).
pub const DEFAULT_COMPACT_DELTA_BYTES: usize = 256 * 1024;

/// Configuration knobs for `StateStore` shard caching, compaction, and cold-shard freezing.
#[derive(Debug, Clone)]
pub struct StateStoreConfig {
    /// Maximum number of active `ChannelShardDoc` instances retained in the LRU cache.
    pub max_cached_shards: usize,
    /// Number of appended deltas that triggers an atomic snapshot compaction.
    pub compact_delta_count: usize,
    /// Cumulative delta journal bytes that triggers an atomic snapshot compaction.
    pub compact_delta_bytes: usize,
    /// Automatically freeze older shards on month rollover. The month that just ended stays whole,
    /// so people who were offline at the turn of the month can still catch up edit by edit.
    pub auto_freeze_prior_months: bool,
}

impl Default for StateStoreConfig {
    fn default() -> Self {
        Self {
            max_cached_shards: DEFAULT_MAX_CACHED_SHARDS,
            compact_delta_count: DEFAULT_COMPACT_DELTA_COUNT,
            compact_delta_bytes: DEFAULT_COMPACT_DELTA_BYTES,
            auto_freeze_prior_months: true,
        }
    }
}

/// Snapshot of `StateStore` persistence and caching counters for telemetry and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreWriteMetrics {
    pub delta_appends: u64,
    pub delta_bytes_written: u64,
    pub snapshot_compactions: u64,
    pub snapshot_bytes_written: u64,
    pub shards_frozen: u64,
    pub shard_evictions: u64,
}

#[derive(Default)]
struct WriteCounters {
    delta_appends: AtomicU64,
    delta_bytes_written: AtomicU64,
    snapshot_compactions: AtomicU64,
    snapshot_bytes_written: AtomicU64,
    shards_frozen: AtomicU64,
    shard_evictions: AtomicU64,
}

impl WriteCounters {
    fn snapshot(&self) -> StoreWriteMetrics {
        StoreWriteMetrics {
            delta_appends: self.delta_appends.load(Ordering::Relaxed),
            delta_bytes_written: self.delta_bytes_written.load(Ordering::Relaxed),
            snapshot_compactions: self.snapshot_compactions.load(Ordering::Relaxed),
            snapshot_bytes_written: self.snapshot_bytes_written.load(Ordering::Relaxed),
            shards_frozen: self.shards_frozen.load(Ordering::Relaxed),
            shard_evictions: self.shard_evictions.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct JournalStats {
    count: usize,
    bytes: usize,
}

struct CachedShard {
    doc: Arc<ChannelShardDoc>,
    last_used_seq: u64,
}

struct ShardLruCache {
    max_shards: usize,
    next_seq: u64,
    entries: BTreeMap<String, CachedShard>,
}

impl ShardLruCache {
    fn new(max_shards: usize) -> Self {
        Self {
            max_shards: max_shards.max(1),
            next_seq: 0,
            entries: BTreeMap::new(),
        }
    }

    fn bump(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn get(&mut self, key: &str) -> Option<Arc<ChannelShardDoc>> {
        let seq = self.bump();
        let entry = self.entries.get_mut(key)?;
        entry.last_used_seq = seq;
        Some(Arc::clone(&entry.doc))
    }

    fn insert(
        &mut self,
        key: String,
        doc: Arc<ChannelShardDoc>,
    ) -> Option<(String, Arc<ChannelShardDoc>)> {
        let seq = self.bump();
        if let Some(existing) = self.entries.get_mut(&key) {
            existing.doc = doc;
            existing.last_used_seq = seq;
            return None;
        }
        let evicted = if self.entries.len() >= self.max_shards {
            let lru_key = self
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used_seq)
                .map(|(k, _)| k.clone());
            lru_key.and_then(|k| self.entries.remove(&k).map(|v| (k, v.doc)))
        } else {
            None
        };
        self.entries.insert(
            key,
            CachedShard {
                doc,
                last_used_seq: seq,
            },
        );
        evicted
    }

    fn remove(&mut self, key: &str) -> Option<Arc<ChannelShardDoc>> {
        self.entries.remove(key).map(|v| v.doc)
    }

    fn remove_with_prefix(&mut self, prefix: &str) -> usize {
        let before = self.entries.len();
        self.entries.retain(|k, _| !k.starts_with(prefix));
        before - self.entries.len()
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn values(&self) -> Vec<Arc<ChannelShardDoc>> {
        self.entries.values().map(|v| Arc::clone(&v.doc)).collect()
    }

    fn keys(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }
}

/// Unified local state engine holding both authoritative Loro CRDT docs and the derived SQLite FTS5 read index.
pub struct StateStore {
    db: Arc<StateDb>,
    local_peer: PeerId,
    shards_dir: Option<PathBuf>,
    storage_key: Option<StorageKey>,
    config: StateStoreConfig,
    groups: Mutex<BTreeMap<GroupId, Arc<GroupCrdtDoc>>>,
    shards: Mutex<ShardLruCache>,
    journal_stats: Mutex<BTreeMap<String, JournalStats>>,
    latest_ym: Mutex<Option<String>>,
    counters: WriteCounters,
}

impl StateStore {
    /// Opens a persistent `StateStore` inside `data_dir` (creating `truongchat.db` in WAL mode
    /// and a `shards/` directory for append-only delta logs, snapshots, and compressed archives).
    pub fn open(data_dir: &Path, local_peer: PeerId) -> Result<Self, StateCrdtError> {
        Self::open_with_config(data_dir, local_peer, StateStoreConfig::default())
    }

    /// Opens a persistent `StateStore` with custom LRU cache and compaction thresholds.
    pub fn open_with_config(
        data_dir: &Path,
        local_peer: PeerId,
        config: StateStoreConfig,
    ) -> Result<Self, StateCrdtError> {
        Self::open_internal(data_dir, local_peer, config, None)
    }

    /// Opens a zero-plaintext encrypted-at-rest `StateStore` inside `data_dir`.
    ///
    /// Encrypts sensitive SQLite columns, runs FTS5 strictly in `:memory:`, wraps all `.snap`,
    /// `.delta.log` frames, and `.archive.gz` files in `TCAT` AEAD envelopes, and seamlessly
    /// migrates any legacy unencrypted v1.0.7 files on open.
    pub fn open_encrypted(
        data_dir: &Path,
        local_peer: PeerId,
        storage_key: StorageKey,
    ) -> Result<Self, StateCrdtError> {
        Self::open_with_config_and_key(
            data_dir,
            local_peer,
            StateStoreConfig::default(),
            storage_key,
        )
    }

    /// Opens an encrypted-at-rest `StateStore` with custom LRU cache and compaction thresholds.
    pub fn open_with_config_and_key(
        data_dir: &Path,
        local_peer: PeerId,
        config: StateStoreConfig,
        storage_key: StorageKey,
    ) -> Result<Self, StateCrdtError> {
        Self::open_internal(data_dir, local_peer, config, Some(storage_key))
    }

    fn open_internal(
        data_dir: &Path,
        local_peer: PeerId,
        config: StateStoreConfig,
        storage_key: Option<StorageKey>,
    ) -> Result<Self, StateCrdtError> {
        fs::create_dir_all(data_dir)?;
        let shards_dir = data_dir.join("shards");
        fs::create_dir_all(&shards_dir)?;
        let swept_root = sweep_orphan_temp_files(data_dir);
        let swept_shards = sweep_orphan_temp_files(&shards_dir);
        if swept_root + swept_shards > 0 {
            tracing::info!(
                swept_root,
                swept_shards,
                "swept orphaned atomic-write temp files during StateStore startup"
            );
        }
        let db = match storage_key.clone() {
            Some(key) => Arc::new(StateDb::open_encrypted(&data_dir.join(DB_FILENAME), key)?),
            None => Arc::new(StateDb::open(&data_dir.join(DB_FILENAME))?),
        };
        if let Some(ref key) = storage_key {
            migrate_legacy_shard_files(&shards_dir, key)?;
        }
        let max_shards = config.max_cached_shards.max(1);
        Ok(Self {
            db,
            local_peer,
            shards_dir: Some(shards_dir),
            storage_key,
            config,
            groups: Mutex::new(BTreeMap::new()),
            shards: Mutex::new(ShardLruCache::new(max_shards)),
            journal_stats: Mutex::new(BTreeMap::new()),
            latest_ym: Mutex::new(None),
            counters: WriteCounters::default(),
        })
    }

    /// Opens an ephemeral in-memory `StateStore` for unit and loopback integration tests.
    pub fn open_in_memory(local_peer: PeerId) -> Result<Self, StateCrdtError> {
        Self::open_in_memory_with_config(local_peer, StateStoreConfig::default())
    }

    /// Opens an ephemeral in-memory `StateStore` with custom LRU cache and compaction thresholds.
    pub fn open_in_memory_with_config(
        local_peer: PeerId,
        config: StateStoreConfig,
    ) -> Result<Self, StateCrdtError> {
        Self::open_in_memory_internal(local_peer, config, None)
    }

    /// Opens an ephemeral in-memory `StateStore` with encryption-at-rest and `:memory:` FTS5.
    pub fn open_in_memory_encrypted(
        local_peer: PeerId,
        storage_key: StorageKey,
    ) -> Result<Self, StateCrdtError> {
        Self::open_in_memory_with_config_and_key(
            local_peer,
            StateStoreConfig::default(),
            storage_key,
        )
    }

    /// Opens an ephemeral in-memory encrypted `StateStore` with custom cache/compaction thresholds.
    pub fn open_in_memory_with_config_and_key(
        local_peer: PeerId,
        config: StateStoreConfig,
        storage_key: StorageKey,
    ) -> Result<Self, StateCrdtError> {
        Self::open_in_memory_internal(local_peer, config, Some(storage_key))
    }

    fn open_in_memory_internal(
        local_peer: PeerId,
        config: StateStoreConfig,
        storage_key: Option<StorageKey>,
    ) -> Result<Self, StateCrdtError> {
        let db = match storage_key.clone() {
            Some(key) => Arc::new(StateDb::open_in_memory_encrypted(key)?),
            None => Arc::new(StateDb::open_in_memory()?),
        };
        let max_shards = config.max_cached_shards.max(1);
        Ok(Self {
            db,
            local_peer,
            shards_dir: None,
            storage_key,
            config,
            groups: Mutex::new(BTreeMap::new()),
            shards: Mutex::new(ShardLruCache::new(max_shards)),
            journal_stats: Mutex::new(BTreeMap::new()),
            latest_ym: Mutex::new(None),
            counters: WriteCounters::default(),
        })
    }

    /// Returns `true` when this store encrypts SQLite columns and shard files at rest.
    pub fn is_encrypted_at_rest(&self) -> bool {
        self.storage_key.is_some()
    }

    /// Computes the symmetric Signal-style safety number for `remote_peer` and checks whether
    /// it is pinned as verified in SQLite.
    pub fn get_peer_safety_number(
        &self,
        remote_peer: &PeerId,
    ) -> Result<PeerSafetyNumber, StateCrdtError> {
        self.db
            .get_peer_safety_number(&self.local_peer, remote_peer)
    }

    /// Marks `remote_peer` as verified (or unverified) against the current safety number.
    pub fn set_peer_verified(
        &self,
        remote_peer: &PeerId,
        verified: bool,
    ) -> Result<PeerSafetyNumber, StateCrdtError> {
        self.db
            .set_peer_verified(&self.local_peer, remote_peer, verified)
    }

    pub fn db(&self) -> &Arc<StateDb> {
        &self.db
    }

    pub fn local_peer(&self) -> &PeerId {
        &self.local_peer
    }

    /// Directory containing on-disk shard snapshots, delta logs, and gzip archives (`None` in memory).
    pub fn shards_dir(&self) -> Option<&Path> {
        self.shards_dir.as_deref()
    }

    /// Current number of active `ChannelShardDoc`s resident in the RAM LRU cache.
    pub fn cached_shard_count(&self) -> usize {
        self.shards.lock().len()
    }

    /// Configured maximum number of active `ChannelShardDoc`s retained in RAM.
    pub fn max_cached_shards(&self) -> usize {
        self.config.max_cached_shards.max(1)
    }

    /// Returns cumulative persistence, compaction, freeze, and eviction metrics.
    pub fn write_metrics(&self) -> StoreWriteMetrics {
        self.counters.snapshot()
    }

    /// Runs passive SQLite WAL checkpointing, FTS5 segment optimization, and `PRAGMA optimize`.
    pub fn maintenance_checkpoint(&self) -> Result<(), StateCrdtError> {
        self.db.maintenance_checkpoint()
    }

    /// Runs FTS5 optimization, `PRAGMA optimize`, and WAL checkpointing.
    /// When `truncate` is `true`, also runs `PRAGMA incremental_vacuum(200);` and
    /// `PRAGMA wal_checkpoint(TRUNCATE);` to physically shrink `.db` and `-wal` files on disk.
    pub fn maintenance_checkpoint_with_truncate(
        &self,
        truncate: bool,
    ) -> Result<(), StateCrdtError> {
        self.db.maintenance_checkpoint_with_truncate(truncate)
    }

    /// Completely purges ALL persisted state for `group_id`:
    /// - evicts cached shards & group CRDT docs from RAM
    /// - deletes all `.snap`, `.delta.log`, `.archive.gz`, and `.tmp.*` files for the group
    /// - removes SQLite `crdt_snapshots`, `crdt_deltas`, `blob_cache`, `known_peers`,
    ///   group rows, and external-content FTS5 entries
    /// - runs `incremental_vacuum` + `wal_checkpoint(TRUNCATE)` so disk space is reclaimed immediately
    ///
    /// Returns the purged group's cached [`BlobHash`]es so `iroh-blobs` can untag them.
    pub fn purge_group(&self, group_id: &GroupId) -> Result<Vec<BlobHash>, StateCrdtError> {
        let prefix = format!("{group_id}_");
        self.groups.lock().remove(group_id);
        self.shards.lock().remove_with_prefix(&prefix);
        self.journal_stats
            .lock()
            .retain(|k, _| !k.starts_with(&prefix));

        if let Some(dir) = &self.shards_dir
            && let Ok(rd) = fs::read_dir(dir)
        {
            for entry in rd.flatten() {
                let path = entry.path();
                if let Some(name) = path.file_name().and_then(|n| n.to_str())
                    && name.starts_with(&prefix)
                {
                    let _ = fs::remove_file(&path);
                }
            }
        }

        let blob_hashes = self.db.delete_blob_cache_for_group(group_id)?;
        self.db.delete_crdt_group_data(group_id)?;
        self.db.delete_group(group_id)?;
        self.db.optimize_and_full_incremental_vacuum()?;
        Ok(blob_hashes)
    }

    /// Lists all known [`ShardKey`]s for `group_id` from RAM cache, disk shard files,
    /// SQLite CRDT tables, and current UTC month shards for every channel in the group.
    pub fn list_group_shards(&self, group_id: &GroupId) -> Result<Vec<ShardKey>, StateCrdtError> {
        let prefix = format!("{group_id}_");
        let mut keys = BTreeSet::new();

        for k in self.shards.lock().keys() {
            if k.starts_with(&prefix) {
                keys.insert(k);
            }
        }
        if let Some(dir) = &self.shards_dir
            && let Ok(rd) = fs::read_dir(dir)
        {
            for entry in rd.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if !name.starts_with(&prefix) {
                    continue;
                }
                if let Some(stem) = name
                    .strip_suffix(SNAP_EXT)
                    .or_else(|| name.strip_suffix(DELTA_LOG_EXT))
                    .or_else(|| name.strip_suffix(ARCHIVE_EXT))
                {
                    keys.insert(stem.to_owned());
                }
            }
        }
        for k in self.db.list_crdt_snapshot_keys(SNAPSHOT_KIND_SHARD)? {
            if k.starts_with(&prefix) {
                keys.insert(k);
            }
        }
        for k in self.db.list_crdt_snapshot_keys(SNAPSHOT_KIND_ARCHIVE)? {
            if k.starts_with(&prefix) {
                keys.insert(k);
            }
        }
        for k in self.db.list_crdt_delta_keys()? {
            if k.starts_with(&prefix) {
                keys.insert(k);
            }
        }

        let current_ym = year_month_from_timestamp_ms(now_ms());
        for ch in self.db.list_channels(group_id)? {
            if let Ok(sk) = ShardKey::new(group_id.clone(), ch.id, &current_ym) {
                keys.insert(sk.storage_key());
            }
        }

        Ok(keys
            .into_iter()
            .filter_map(|k| parse_shard_storage_key(&k))
            .collect())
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
        self.db.store_epoch_key_bundle(&bundle)?;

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
        if let Some(doc) = self.group_doc(&bundle.group_id)? {
            let issuer = doc.get_member(&bundle.issuer_peer_id).ok_or_else(|| {
                StateCrdtError::Unauthorized(format!(
                    "epoch bundle issuer {} is not a member of group {}",
                    bundle.issuer_peer_id, bundle.group_id
                ))
            })?;
            if issuer.revoked {
                return Err(StateCrdtError::RevokedPeer(issuer.peer_id));
            }
            if !issuer.role.can_create_invite() {
                return Err(StateCrdtError::Unauthorized(format!(
                    "role {:?} cannot issue epoch key bundles",
                    issuer.role
                )));
            }
        }
        let key = unwrap_epoch_key(bundle, identity)?;
        self.db
            .store_epoch_key(&bundle.group_id, bundle.epoch_id, &key, bundle.issued_at_ms)?;
        self.db.store_epoch_key_bundle(bundle)?;
        Ok(key)
    }

    /// Persists a signed [`EpochKeyBundle`] encrypted at rest for offline-member catch-up.
    pub fn store_epoch_key_bundle(&self, bundle: &EpochKeyBundle) -> Result<(), StateCrdtError> {
        self.db.store_epoch_key_bundle(bundle)
    }

    /// Loads the latest persisted [`EpochKeyBundle`] for `group_id`.
    pub fn latest_epoch_key_bundle(
        &self,
        group_id: &GroupId,
    ) -> Result<Option<EpochKeyBundle>, StateCrdtError> {
        self.db.latest_epoch_key_bundle(group_id)
    }

    /// Registers a newly issued invite ticket's secret digest so `/truongchat/sync/1` can
    /// verify presented secrets in constant time without persisting raw secrets.
    pub fn register_invite_secret(
        &self,
        group_id: &GroupId,
        invite_secret: &[u8; 32],
        expires_at_ms: u64,
    ) -> Result<(), StateCrdtError> {
        let digest = crate::crypto::invite_secret_digest(invite_secret);
        self.db
            .store_invite_secret_digest(group_id, &digest, expires_at_ms, now_ms())
    }

    /// Constant-time check whether `invite_secret` matches an active issued invite for `group_id`.
    pub fn verify_invite_secret(
        &self,
        group_id: &GroupId,
        invite_secret: &[u8; 32],
        now_ms: u64,
    ) -> Result<bool, StateCrdtError> {
        let digest = crate::crypto::invite_secret_digest(invite_secret);
        self.db
            .verify_invite_secret_digest(group_id, &digest, now_ms)
    }

    /// Returns `true` if `peer_id` is an active, non-revoked member of `group_id`.
    pub fn is_active_member(
        &self,
        group_id: &GroupId,
        peer_id: &PeerId,
    ) -> Result<bool, StateCrdtError> {
        if let Some(doc) = self.group_doc(group_id)? {
            return Ok(doc.get_member(peer_id).is_some_and(|m| !m.revoked));
        }
        Ok(false)
    }

    /// Returns `true` if `peer_id` is an active, non-revoked member of at least one group.
    pub fn is_active_member_of_any_group(&self, peer_id: &PeerId) -> Result<bool, StateCrdtError> {
        {
            let guard = self.groups.lock();
            for doc in guard.values() {
                if doc.get_member(peer_id).is_some_and(|m| !m.revoked) {
                    return Ok(true);
                }
            }
        }
        self.db.is_active_member_of_any_group(peer_id)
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

    /// Writes a message into the appropriate monthly CRDT shard via append-only delta journaling
    /// (with automatic threshold compaction and optional prior-month freezing) and updates SQLite + FTS5.
    /// Returns `(shard_key, delta_bytes)` so the caller can encrypt and broadcast over gossip.
    pub fn record_message(&self, msg: &ChatMessage) -> Result<(ShardKey, Vec<u8>), StateCrdtError> {
        let ym = year_month_from_timestamp_ms(msg.timestamp_ms);
        let shard_key = ShardKey::new(msg.group_id.clone(), msg.channel_id.clone(), ym.clone())?;
        let shard = self.get_or_load_shard(&shard_key)?;
        let before_vv = shard.export_version_vector();
        shard.upsert_message(msg)?;
        let delta = shard.export_delta_since(&before_vv)?;
        self.append_shard_delta(&shard, &delta)?;
        self.db.upsert_message(msg)?;
        self.maybe_freeze_on_month_rollover(&ym)?;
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
        self.append_shard_delta(&shard, &delta)?;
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
        self.append_shard_delta(&shard, &delta)?;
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
        self.append_shard_delta(&shard, &delta)?;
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
        self.append_shard_delta(&shard, &delta)?;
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

    /// Merges a decrypted remote shard delta via append-only delta journaling and projects all
    /// updated messages & reactions into SQLite inside a single transaction.
    pub fn apply_remote_shard_delta(
        &self,
        shard_key: &ShardKey,
        delta_bytes: &[u8],
    ) -> Result<Vec<ChatMessage>, StateCrdtError> {
        let shard = self.get_or_load_shard(shard_key)?;
        let before = shard.export_version_vector();
        shard.import_delta(delta_bytes)?;
        let messages = shard.list_messages();
        // A sync that brought nothing new leaves no trace on disk.
        if shard.export_version_vector() != before {
            self.append_shard_delta(&shard, delta_bytes)?;
            self.db.upsert_messages_batch(&messages)?;
        }
        Ok(messages)
    }

    /// Takes a peer's full copy of a month whose single changes no longer fit ours, because one
    /// side archived it. Messages that only we hold stay.
    pub fn apply_full_shard(
        &self,
        shard_key: &ShardKey,
        full_bytes: &[u8],
    ) -> Result<Vec<ChatMessage>, StateCrdtError> {
        let full = Arc::new(ChannelShardDoc::from_snapshot(
            shard_key.clone(),
            Some(&self.local_peer),
            full_bytes,
        )?);
        let local = self.get_or_load_shard(shard_key)?;
        let mut messages = full.list_messages();
        if full.includes(&local) {
            self.compact_shard_doc(&full)?;
            self.shards.lock().insert(shard_key.storage_key(), full);
        } else {
            let ours: BTreeSet<_> = local.list_messages().into_iter().map(|m| m.id).collect();
            messages.retain(|m| !ours.contains(&m.id));
        }
        self.db.upsert_messages_batch(&messages)?;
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

    /// Explicitly compacts `shard_key` into an atomic `ExportMode::Snapshot` and clears its
    /// incremental delta log.
    pub fn compact_shard(&self, shard_key: &ShardKey) -> Result<(), StateCrdtError> {
        let shard = self.get_or_load_shard(shard_key)?;
        self.compact_shard_doc(&shard)
    }

    /// Flushes a cached shard to a compacted snapshot if it has any pending journal entries.
    pub fn flush_shard(&self, shard_key: &ShardKey) -> Result<(), StateCrdtError> {
        let key = shard_key.storage_key();
        let has_deltas = self
            .journal_stats
            .lock()
            .get(&key)
            .is_some_and(|s| s.count > 0 || s.bytes > 0);
        if has_deltas {
            self.compact_shard(shard_key)?;
        }
        Ok(())
    }

    /// Flushes all cached shards that have pending delta journal entries.
    pub fn flush_all_shards(&self) -> Result<(), StateCrdtError> {
        let docs = self.shards.lock().values();
        for doc in docs {
            let key = doc.shard().storage_key();
            let has_deltas = self
                .journal_stats
                .lock()
                .get(&key)
                .is_some_and(|s| s.count > 0 || s.bytes > 0);
            if has_deltas {
                self.compact_shard_doc(&doc)?;
            }
        }
        Ok(())
    }

    /// Freezes a shard into gzip-compressed Loro `ShallowSnapshot` bytes for `iroh-blobs` archival,
    /// atomically replacing any active snapshot/delta log on disk or in SQLite.
    pub fn archive_shard(&self, shard_key: &ShardKey) -> Result<Vec<u8>, StateCrdtError> {
        let shard = self.get_or_load_shard(shard_key)?;
        self.freeze_shard_doc(&shard)
    }

    /// Freezes all shards whose `YYYY-MM` suffix is strictly older than `current_ym` into
    /// gzip-compressed `ShallowSnapshot` archive files, removes redundant uncompressed `.snap`
    /// and `.delta.log` files, and evicts them from RAM. Returns the count of frozen shards.
    pub fn freeze_cold_shards(&self, current_ym: &str) -> Result<usize, StateCrdtError> {
        let mut candidate_keys = BTreeSet::new();
        for k in self.shards.lock().keys() {
            candidate_keys.insert(k);
        }
        if let Some(dir) = &self.shards_dir {
            if let Ok(rd) = fs::read_dir(dir) {
                for entry in rd.flatten() {
                    let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                        continue;
                    };
                    if let Some(stem) = name
                        .strip_suffix(SNAP_EXT)
                        .or_else(|| name.strip_suffix(DELTA_LOG_EXT))
                    {
                        candidate_keys.insert(stem.to_owned());
                    }
                }
            }
        } else {
            for k in self.db.list_crdt_snapshot_keys(SNAPSHOT_KIND_SHARD)? {
                candidate_keys.insert(k);
            }
            for k in self.db.list_crdt_delta_keys()? {
                candidate_keys.insert(k);
            }
        }

        let mut frozen = 0usize;
        for key in candidate_keys {
            let Some(ym) = extract_year_month(&key) else {
                continue;
            };
            if ym >= current_ym {
                continue;
            }
            let Some(shard_key) = parse_shard_storage_key(&key) else {
                continue;
            };
            let shard = self.get_or_load_shard(&shard_key)?;
            // A month that a peer only asked about has nothing to keep.
            if !shard.list_messages().is_empty() {
                self.freeze_shard_doc(&shard)?;
                frozen += 1;
            }
            self.shards.lock().remove(&key);
        }
        Ok(frozen)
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

    /// Loads a `ChannelShardDoc` from the bounded LRU cache or reconstructs it from disk/SQLite
    /// (snapshot or gzip archive + replaying any tail incremental delta frames).
    pub fn get_or_load_shard(
        &self,
        shard_key: &ShardKey,
    ) -> Result<Arc<ChannelShardDoc>, StateCrdtError> {
        let key = shard_key.storage_key();
        if let Some(doc) = self.shards.lock().get(&key) {
            return Ok(doc);
        }

        let (doc, stats) = self.load_shard_from_storage(shard_key, &key)?;
        self.journal_stats.lock().insert(key.clone(), stats);

        let evicted = self.shards.lock().insert(key, Arc::clone(&doc));
        if let Some((_evicted_key, _evicted_doc)) = evicted {
            self.counters
                .shard_evictions
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(doc)
    }

    fn load_shard_from_storage(
        &self,
        shard_key: &ShardKey,
        key: &str,
    ) -> Result<(Arc<ChannelShardDoc>, JournalStats), StateCrdtError> {
        let mut stats = JournalStats::default();
        let doc = if let Some(dir) = &self.shards_dir {
            let snap_path = dir.join(format!("{key}{SNAP_EXT}"));
            let archive_path = dir.join(format!("{key}{ARCHIVE_EXT}"));
            let delta_path = dir.join(format!("{key}{DELTA_LOG_EXT}"));

            let base = if snap_path.exists() {
                let raw = fs::read(&snap_path)?;
                let decoded_enc = decode_shard_file_bytes(
                    &snap_path,
                    &aad_shard_snap(key),
                    &raw,
                    self.storage_key.as_ref(),
                )?;
                let bytes = decode_snapshot_bytes(&decoded_enc)?;
                Arc::new(ChannelShardDoc::from_snapshot(
                    shard_key.clone(),
                    Some(&self.local_peer),
                    &bytes,
                )?)
            } else if archive_path.exists() {
                let raw = fs::read(&archive_path)?;
                let bytes = decode_shard_file_bytes(
                    &archive_path,
                    &aad_shard_archive(key),
                    &raw,
                    self.storage_key.as_ref(),
                )?;
                Arc::new(ChannelShardDoc::from_archived_shallow_snapshot(
                    shard_key.clone(),
                    Some(&self.local_peer),
                    &bytes,
                )?)
            } else {
                // Backward-compatibility fallback for stores created before file-based shard logs.
                match self.db.load_crdt_snapshot(key)? {
                    Some((kind, bytes)) if kind == SNAPSHOT_KIND_ARCHIVE => {
                        Arc::new(ChannelShardDoc::from_archived_shallow_snapshot(
                            shard_key.clone(),
                            Some(&self.local_peer),
                            &bytes,
                        )?)
                    }
                    Some((_, raw)) => {
                        let bytes = decode_snapshot_bytes(&raw)?;
                        Arc::new(ChannelShardDoc::from_snapshot(
                            shard_key.clone(),
                            Some(&self.local_peer),
                            &bytes,
                        )?)
                    }
                    None => Arc::new(ChannelShardDoc::new(
                        shard_key.clone(),
                        Some(&self.local_peer),
                    )),
                }
            };

            if delta_path.exists() {
                let raw_log = fs::read(&delta_path)?;
                let delta_aad = aad_shard_delta(key);
                let mut rewritten_frames: Option<Vec<u8>> = None;
                let mut saw_legacy_frame = false;
                let mut offset = 0usize;
                while offset + 4 <= raw_log.len() {
                    let len = u32::from_le_bytes([
                        raw_log[offset],
                        raw_log[offset + 1],
                        raw_log[offset + 2],
                        raw_log[offset + 3],
                    ]) as usize;
                    offset += 4;
                    if offset + len > raw_log.len() {
                        // Ignore truncated trailing frame from an interrupted write.
                        tracing::warn!(
                            shard = %key,
                            truncated_bytes = raw_log.len() - (offset - 4),
                            "ignoring truncated tail frame in delta journal"
                        );
                        break;
                    }
                    let frame = &raw_log[offset..offset + len];
                    offset += len;
                    let plain_delta = match &self.storage_key {
                        Some(sk) if StorageKey::is_encrypted_at_rest(frame) => {
                            sk.decrypt_at_rest(&delta_aad, frame)?
                        }
                        Some(_) => {
                            saw_legacy_frame = true;
                            frame.to_vec()
                        }
                        None => frame.to_vec(),
                    };
                    base.import_delta(&plain_delta)?;
                    if let Some(ref sk) = self.storage_key {
                        let buf = rewritten_frames.get_or_insert_with(Vec::new);
                        let enc_frame = if StorageKey::is_encrypted_at_rest(frame) {
                            frame.to_vec()
                        } else {
                            sk.encrypt_at_rest(&delta_aad, &plain_delta)?
                        };
                        buf.extend_from_slice(&(enc_frame.len() as u32).to_le_bytes());
                        buf.extend_from_slice(&enc_frame);
                        stats.bytes += 4 + enc_frame.len();
                    } else {
                        stats.bytes += 4 + len;
                    }
                    stats.count += 1;
                }
                if saw_legacy_frame && let Some(buf) = rewritten_frames {
                    atomic_write_private(&delta_path, &buf)?;
                }
            }
            base
        } else {
            let base = match self.db.load_crdt_snapshot(key)? {
                Some((kind, bytes)) if kind == SNAPSHOT_KIND_ARCHIVE => {
                    Arc::new(ChannelShardDoc::from_archived_shallow_snapshot(
                        shard_key.clone(),
                        Some(&self.local_peer),
                        &bytes,
                    )?)
                }
                Some((_, raw)) => {
                    let bytes = decode_snapshot_bytes(&raw)?;
                    Arc::new(ChannelShardDoc::from_snapshot(
                        shard_key.clone(),
                        Some(&self.local_peer),
                        &bytes,
                    )?)
                }
                None => Arc::new(ChannelShardDoc::new(
                    shard_key.clone(),
                    Some(&self.local_peer),
                )),
            };
            for delta in self.db.load_crdt_deltas(key)? {
                stats.count += 1;
                stats.bytes += 4 + delta.len();
                base.import_delta(&delta)?;
            }
            base
        };

        Ok((doc, stats))
    }

    fn append_shard_delta(
        &self,
        shard: &ChannelShardDoc,
        delta: &[u8],
    ) -> Result<(), StateCrdtError> {
        if delta.is_empty() {
            return Ok(());
        }
        let key = shard.shard().storage_key();
        let disk_payload = if self.shards_dir.is_some()
            && let Some(ref sk) = self.storage_key
        {
            sk.encrypt_at_rest(&aad_shard_delta(&key), delta)?
        } else {
            delta.to_vec()
        };
        let frame_len = 4usize.saturating_add(disk_payload.len());

        if let Some(dir) = &self.shards_dir {
            let delta_path = dir.join(format!("{key}{DELTA_LOG_EXT}"));
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&delta_path)?;
            file.write_all(&(disk_payload.len() as u32).to_le_bytes())?;
            file.write_all(&disk_payload)?;
        } else {
            self.db.append_crdt_delta(&key, delta)?;
        }

        self.counters.delta_appends.fetch_add(1, Ordering::Relaxed);
        self.counters
            .delta_bytes_written
            .fetch_add(frame_len as u64, Ordering::Relaxed);

        let should_compact = {
            let mut stats_map = self.journal_stats.lock();
            let entry = stats_map.entry(key).or_default();
            entry.count += 1;
            entry.bytes += frame_len;
            entry.count >= self.config.compact_delta_count.max(1)
                || entry.bytes >= self.config.compact_delta_bytes.max(1)
        };

        if should_compact {
            self.compact_shard_doc(shard)?;
        }
        Ok(())
    }

    fn compact_shard_doc(&self, shard: &ChannelShardDoc) -> Result<(), StateCrdtError> {
        let key = shard.shard().storage_key();
        let raw_snap = shard.export_snapshot()?;
        let snap = encode_snapshot_bytes(&raw_snap)?;

        let bytes_written = if let Some(dir) = &self.shards_dir {
            let snap_path = dir.join(format!("{key}{SNAP_EXT}"));
            let delta_path = dir.join(format!("{key}{DELTA_LOG_EXT}"));
            let disk_snap = match &self.storage_key {
                Some(sk) => sk.encrypt_at_rest(&aad_shard_snap(&key), &snap)?,
                None => snap,
            };
            atomic_write_private(&snap_path, &disk_snap)?;
            let _ = fs::remove_file(&delta_path);
            let _ = self.db.delete_crdt_snapshot(&key);
            let _ = self.db.delete_crdt_deltas(&key);
            disk_snap.len() as u64
        } else {
            self.db
                .save_crdt_snapshot(&key, SNAPSHOT_KIND_SHARD, &snap, now_ms())?;
            self.db.delete_crdt_deltas(&key)?;
            snap.len() as u64
        };

        self.journal_stats.lock().remove(&key);
        self.counters
            .snapshot_compactions
            .fetch_add(1, Ordering::Relaxed);
        self.counters
            .snapshot_bytes_written
            .fetch_add(bytes_written, Ordering::Relaxed);
        Ok(())
    }

    fn freeze_shard_doc(&self, shard: &ChannelShardDoc) -> Result<Vec<u8>, StateCrdtError> {
        let key = shard.shard().storage_key();
        let archive = shard.export_archived_shallow_snapshot()?;

        if let Some(dir) = &self.shards_dir {
            let archive_path = dir.join(format!("{key}{ARCHIVE_EXT}"));
            let snap_path = dir.join(format!("{key}{SNAP_EXT}"));
            let delta_path = dir.join(format!("{key}{DELTA_LOG_EXT}"));
            let disk_archive = match &self.storage_key {
                Some(sk) => sk.encrypt_at_rest(&aad_shard_archive(&key), &archive)?,
                None => archive.clone(),
            };
            atomic_write_private(&archive_path, &disk_archive)?;
            let _ = fs::remove_file(&snap_path);
            let _ = fs::remove_file(&delta_path);
            // Eliminate duplicate archive storage on disk-backed stores.
            let _ = self.db.delete_crdt_snapshot(&key);
            let _ = self.db.delete_crdt_deltas(&key);
        } else {
            self.db
                .save_crdt_snapshot(&key, SNAPSHOT_KIND_ARCHIVE, &archive, now_ms())?;
            let _ = self.db.delete_crdt_deltas(&key);
        }

        self.journal_stats.lock().remove(&key);
        self.counters.shards_frozen.fetch_add(1, Ordering::Relaxed);
        Ok(archive)
    }

    fn maybe_freeze_on_month_rollover(&self, ym: &str) -> Result<(), StateCrdtError> {
        if !self.config.auto_freeze_prior_months {
            return Ok(());
        }
        let rolled_over = {
            let mut latest = self.latest_ym.lock();
            match latest.as_deref() {
                None => {
                    *latest = Some(ym.to_owned());
                    false
                }
                Some(prev) if ym > prev => {
                    *latest = Some(ym.to_owned());
                    true
                }
                _ => false,
            }
        };
        if rolled_over {
            self.freeze_cold_shards(&previous_year_month(ym).unwrap_or_else(|| ym.to_owned()))?;
        }
        Ok(())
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

fn encode_snapshot_bytes(raw: &[u8]) -> Result<Vec<u8>, StateCrdtError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 4), Compression::default());
    encoder.write_all(raw)?;
    let gz = encoder.finish()?;
    if SNAP_COMPRESSED_MAGIC.len().saturating_add(gz.len()) < raw.len() {
        let mut out = Vec::with_capacity(SNAP_COMPRESSED_MAGIC.len() + gz.len());
        out.extend_from_slice(SNAP_COMPRESSED_MAGIC);
        out.extend_from_slice(&gz);
        Ok(out)
    } else {
        Ok(raw.to_vec())
    }
}

fn decode_snapshot_bytes(bytes: &[u8]) -> Result<Vec<u8>, StateCrdtError> {
    let gz_body = if let Some(body) = bytes.strip_prefix(SNAP_COMPRESSED_MAGIC) {
        Some(body)
    } else if bytes.starts_with(&[0x1f, 0x8b]) {
        // Transparent raw gzip fallback.
        Some(bytes)
    } else {
        None
    };
    let Some(body) = gz_body else {
        return Ok(bytes.to_vec());
    };
    let mut decoder = GzDecoder::new(body).take(MAX_DECOMPRESSED_SNAP_BYTES + 1);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .map_err(|e| StateCrdtError::Codec(format!("decompress shard snapshot: {e}")))?;
    if (out.len() as u64) > MAX_DECOMPRESSED_SNAP_BYTES {
        return Err(StateCrdtError::Codec(
            "decompressed shard snapshot exceeds safety cap".into(),
        ));
    }
    Ok(out)
}

fn aad_shard_snap(shard_key: &str) -> Vec<u8> {
    format!("shard.snap:{shard_key}").into_bytes()
}

fn aad_shard_delta(shard_key: &str) -> Vec<u8> {
    format!("shard.delta:{shard_key}").into_bytes()
}

fn aad_shard_archive(shard_key: &str) -> Vec<u8> {
    format!("shard.archive:{shard_key}").into_bytes()
}

fn decode_shard_file_bytes(
    path: &Path,
    aad: &[u8],
    raw: &[u8],
    storage_key: Option<&StorageKey>,
) -> Result<Vec<u8>, StateCrdtError> {
    let Some(sk) = storage_key else {
        return Ok(raw.to_vec());
    };
    if StorageKey::is_encrypted_at_rest(raw) {
        sk.decrypt_at_rest(aad, raw)
    } else {
        let encrypted = sk.encrypt_at_rest(aad, raw)?;
        atomic_write_private(path, &encrypted)?;
        Ok(raw.to_vec())
    }
}

/// Transparently encrypts any legacy unencrypted `.snap`, `.archive.gz`, or `.delta.log` files
/// inside `shards_dir` immediately when opening a `StateStore` with a `StorageKey`.
fn migrate_legacy_shard_files(
    shards_dir: &Path,
    storage_key: &StorageKey,
) -> Result<(), StateCrdtError> {
    let Ok(rd) = fs::read_dir(shards_dir) else {
        return Ok(());
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        if let Some(stem) = name.strip_suffix(SNAP_EXT) {
            let raw = fs::read(&path)?;
            if !StorageKey::is_encrypted_at_rest(&raw) {
                let enc = storage_key.encrypt_at_rest(&aad_shard_snap(stem), &raw)?;
                atomic_write_private(&path, &enc)?;
            }
        } else if let Some(stem) = name.strip_suffix(ARCHIVE_EXT) {
            let raw = fs::read(&path)?;
            if !StorageKey::is_encrypted_at_rest(&raw) {
                let enc = storage_key.encrypt_at_rest(&aad_shard_archive(stem), &raw)?;
                atomic_write_private(&path, &enc)?;
            }
        } else if let Some(stem) = name.strip_suffix(DELTA_LOG_EXT) {
            let raw_log = fs::read(&path)?;
            let delta_aad = aad_shard_delta(stem);
            let mut needs_rewrite = false;
            let mut out = Vec::with_capacity(raw_log.len() + 64);
            let mut offset = 0usize;
            while offset + 4 <= raw_log.len() {
                let len = u32::from_le_bytes([
                    raw_log[offset],
                    raw_log[offset + 1],
                    raw_log[offset + 2],
                    raw_log[offset + 3],
                ]) as usize;
                offset += 4;
                if offset + len > raw_log.len() {
                    break;
                }
                let frame = &raw_log[offset..offset + len];
                offset += len;
                let enc_frame = if StorageKey::is_encrypted_at_rest(frame) {
                    frame.to_vec()
                } else {
                    needs_rewrite = true;
                    storage_key.encrypt_at_rest(&delta_aad, frame)?
                };
                out.extend_from_slice(&(enc_frame.len() as u32).to_le_bytes());
                out.extend_from_slice(&enc_frame);
            }
            if needs_rewrite {
                atomic_write_private(&path, &out)?;
            }
        }
    }
    Ok(())
}

fn extract_year_month(storage_key: &str) -> Option<&str> {
    let ym = storage_key.rsplit('_').next()?;
    if ym.len() == 7 && ym.as_bytes()[4] == b'-' {
        Some(ym)
    } else {
        None
    }
}

fn parse_shard_storage_key(storage_key: &str) -> Option<ShardKey> {
    let mut parts = storage_key.rsplitn(3, '_');
    let ym = parts.next()?;
    let channel = parts.next()?;
    let group = parts.next()?;
    ShardKey::new(GroupId::new(group), ChannelId::new(channel), ym).ok()
}

fn group_snapshot_key(group_id: &GroupId) -> String {
    format!("group_{group_id}")
}

/// Removes orphaned atomic-write temp files (`*.tmp.<pid>` or `*.tmp.<pid>.<seq>`) left behind
/// in `dir` after a crash or power loss.
///
/// Never deletes active files (`.db`, `.snap`, `.delta.log`, `.archive.gz`, `vault.json`,
/// `ipc.token`), directories, symlinks, or temp files belonging to the current process PID.
pub fn sweep_orphan_temp_files(dir: &Path) -> usize {
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    let self_pid = std::process::id();
    let mut removed = 0usize;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if is_orphan_temp_file_name(name_str, self_pid) && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn is_orphan_temp_file_name(name: &str, self_pid: u32) -> bool {
    let Some((prefix, suffix)) = name.rsplit_once(".tmp.") else {
        return false;
    };
    if prefix.is_empty() || suffix.is_empty() {
        return false;
    }
    let mut parts = suffix.split('.');
    let Some(pid_part) = parts.next() else {
        return false;
    };
    if pid_part.is_empty() || !pid_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if pid_part.parse::<u32>().ok() == Some(self_pid) {
        return false;
    }
    if let Some(seq_part) = parts.next() {
        if seq_part.is_empty() || !seq_part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if parts.next().is_some() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_sweep_removes_only_orphan_temp_files() {
        let dir =
            std::env::temp_dir().join(format!("truongchat-orphan-sweep-{}", uuid::Uuid::now_v7()));
        let shards = dir.join("shards");
        fs::create_dir_all(&shards).unwrap();

        let root_orphan = dir.join("orphan.tmp.99999");
        let root_orphan_seq = dir.join("vault.json.tmp.99998.1");
        let shard_orphan = shards.join("g1_c1_2026-12.snap.tmp.99997.4");
        let keep_vault = dir.join("vault.json");
        let keep_token = dir.join("ipc.token");
        let keep_snap = shards.join("g1_c1_2026-12.snap");
        let keep_delta = shards.join("g1_c1_2026-12.delta.log");
        let keep_archive = shards.join("g1_c1_2026-01.archive.gz");
        let keep_non_numeric = dir.join("notes.tmp.keep");

        for p in [
            &root_orphan,
            &root_orphan_seq,
            &shard_orphan,
            &keep_vault,
            &keep_token,
            &keep_snap,
            &keep_delta,
            &keep_archive,
            &keep_non_numeric,
        ] {
            fs::write(p, b"data").unwrap();
        }

        let store = StateStore::open(&dir, PeerId("peer-sweep".into())).unwrap();
        assert!(dir.join("truongchat.db").exists());
        assert!(!root_orphan.exists(), "root orphan.tmp.99999 must be swept");
        assert!(
            !root_orphan_seq.exists(),
            "root vault.json.tmp.<pid>.<seq> must be swept"
        );
        assert!(
            !shard_orphan.exists(),
            "shard orphan temp file must be swept"
        );
        for p in [
            &keep_vault,
            &keep_token,
            &keep_snap,
            &keep_delta,
            &keep_archive,
            &keep_non_numeric,
        ] {
            assert!(
                p.exists(),
                "active file {} must NEVER be deleted",
                p.display()
            );
        }

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }
}
