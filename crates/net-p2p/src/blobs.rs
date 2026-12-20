//! `iroh-blobs` content-addressed file storage, multi-seeder downloads with progress callbacks,
//! seeder tracking, media security guard enforcement, and LRU quota eviction wired to `StateDb`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use futures_lite::StreamExt;
use iroh::{Endpoint, EndpointId};
use iroh_blobs::api::Store;
use iroh_blobs::api::downloader::{DownloadProgressItem, Downloader, Shuffled};
use iroh_blobs::store::fs::FsStore;
use iroh_blobs::store::mem::MemStore;
use iroh_blobs::{BlobFormat, Hash};
use parking_lot::Mutex;
use truongchat_protocol::{
    AttachmentMeta, BlobHash, BlobTransferDirection, BlobTransferProgress, BlobTransferState,
    GroupId, PeerId,
};
use truongchat_state_crdt::{StateDb, now_ms, validate_media_mime_and_bytes};

use crate::NetP2pError;
use crate::node::peer_id_to_endpoint_id;

/// Optional callback invoked on blob transfer progress transitions.
pub type BlobTransferCallback = Arc<dyn Fn(BlobTransferProgress) + Send + Sync>;

/// Backing store selection for `iroh-blobs`.
#[derive(Debug, Clone)]
pub enum BlobStoreConfig {
    /// Ephemeral in-memory blob store (ideal for headless tests).
    Memory,
    /// Persistent on-disk `FsStore` at the given directory.
    Disk(PathBuf),
}

enum BackingStore {
    Mem(MemStore),
    Fs(FsStore),
}

impl BackingStore {
    fn as_store(&self) -> &Store {
        match self {
            Self::Mem(m) => m,
            Self::Fs(f) => f,
        }
    }
}

/// Manages local `iroh-blobs` storage, multi-seeder downloads, seeder tracking, and LRU GC.
#[derive(Clone)]
pub struct BlobManager {
    backing: Arc<BackingStore>,
    downloader: Downloader,
    seeders: Arc<Mutex<BTreeMap<BlobHash, BTreeSet<PeerId>>>>,
}

impl std::fmt::Debug for BlobManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobManager")
            .field("tracked_blobs", &self.seeders.lock().len())
            .finish()
    }
}

impl BlobManager {
    /// Opens an `iroh-blobs` store (`MemStore` or `FsStore`) attached to `endpoint`.
    pub async fn open(config: BlobStoreConfig, endpoint: &Endpoint) -> Result<Self, NetP2pError> {
        let backing = match config {
            BlobStoreConfig::Memory => BackingStore::Mem(MemStore::new()),
            BlobStoreConfig::Disk(path) => {
                std::fs::create_dir_all(&path)?;
                let fs = FsStore::load(&path)
                    .await
                    .map_err(|e| NetP2pError::Blob(format!("load FsStore: {e}")))?;
                BackingStore::Fs(fs)
            }
        };
        let downloader = backing.as_store().downloader(endpoint);
        Ok(Self {
            backing: Arc::new(backing),
            downloader,
            seeders: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    /// Underlying `iroh_blobs::api::Store` handle (for registering `BlobsProtocol` on the router).
    pub fn store(&self) -> &Store {
        self.backing.as_store()
    }

    /// Tracks that `peer_id` is seeding `hash`.
    pub fn register_seeder(&self, hash: &BlobHash, peer_id: PeerId) {
        self.seeders
            .lock()
            .entry(hash.clone())
            .or_default()
            .insert(peer_id);
    }

    /// Returns currently tracked seeders for `hash`.
    pub fn seeders_for(&self, hash: &BlobHash) -> Vec<PeerId> {
        self.seeders
            .lock()
            .get(hash)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Validates a local file's MIME/header against SVG and decompression bombs, streams it into
    /// `iroh-blobs`, records it in `blob_cache`, and returns its [`AttachmentMeta`].
    pub async fn add_file(
        &self,
        file_path: &Path,
        group_id: &GroupId,
        mime_type: &str,
        pinned: bool,
        local_peer: &PeerId,
        state_db: &StateDb,
    ) -> Result<AttachmentMeta, NetP2pError> {
        let meta = std::fs::metadata(file_path)?;
        let size_bytes = meta.len();

        // Read header prefix (up to 64 KiB) for SVG/XML and dimension-bomb checks without
        // buffering multi-GB video files into RAM.
        let header_bytes = read_header_prefix(file_path, 64 * 1024)?;
        let dims = validate_media_mime_and_bytes(mime_type, &header_bytes)?;

        let temp_tag = self
            .store()
            .blobs()
            .add_path(file_path)
            .temp_tag()
            .await
            .map_err(|e| NetP2pError::Blob(format!("add_path failed: {e}")))?;
        let haf = temp_tag.hash_and_format();
        let blob_hash = BlobHash::from_bytes(*haf.hash.as_bytes());
        self.store()
            .tags()
            .set(blob_tag_name(&blob_hash), haf)
            .await
            .map_err(|e| NetP2pError::Blob(format!("set tag failed: {e}")))?;
        drop(temp_tag);

        self.register_seeder(&blob_hash, local_peer.clone());
        state_db.record_blob_access(&blob_hash, group_id, size_bytes, now_ms(), pinned)?;

        let filename = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("attachment")
            .to_owned();

        Ok(AttachmentMeta {
            blob_hash,
            filename,
            mime_type: mime_type.to_owned(),
            size_bytes,
            width: dims.map(|d| d.width),
            height: dims.map(|d| d.height),
            blurhash: None,
            thumb_blob_hash: None,
            seeder_count: 1,
        })
    }

    /// Validates raw bytes, inserts them into `iroh-blobs`, and records cache metadata.
    pub async fn add_bytes(
        &self,
        data: impl Into<Bytes>,
        group_id: &GroupId,
        mime_type: &str,
        pinned: bool,
        local_peer: &PeerId,
        state_db: &StateDb,
    ) -> Result<(BlobHash, u64), NetP2pError> {
        let bytes: Bytes = data.into();
        let _ = validate_media_mime_and_bytes(mime_type, &bytes)?;
        let size_bytes = bytes.len() as u64;

        let temp_tag = self
            .store()
            .blobs()
            .add_bytes(bytes)
            .temp_tag()
            .await
            .map_err(|e| NetP2pError::Blob(format!("add_bytes failed: {e}")))?;
        let haf = temp_tag.hash_and_format();
        let blob_hash = BlobHash::from_bytes(*haf.hash.as_bytes());
        self.store()
            .tags()
            .set(blob_tag_name(&blob_hash), haf)
            .await
            .map_err(|e| NetP2pError::Blob(format!("set tag failed: {e}")))?;
        drop(temp_tag);

        self.register_seeder(&blob_hash, local_peer.clone());
        state_db.record_blob_access(&blob_hash, group_id, size_bytes, now_ms(), pinned)?;
        Ok((blob_hash, size_bytes))
    }

    /// Checks whether `blob_hash` is stored completely in the local `iroh-blobs` store.
    pub async fn has_blob(&self, blob_hash: &BlobHash) -> Result<bool, NetP2pError> {
        let hash = hash_from_blob_hash(blob_hash)?;
        self.store()
            .blobs()
            .has(hash)
            .await
            .map_err(|e| NetP2pError::Blob(format!("has check failed: {e}")))
    }

    /// Reads the complete verified bytes of a local blob.
    pub async fn read_blob_bytes(&self, blob_hash: &BlobHash) -> Result<Vec<u8>, NetP2pError> {
        let hash = hash_from_blob_hash(blob_hash)?;
        let bytes = self
            .store()
            .blobs()
            .get_bytes(hash)
            .await
            .map_err(|e| NetP2pError::Blob(format!("get_bytes failed: {e}")))?;
        Ok(bytes.to_vec())
    }

    /// Downloads a blob from one or more known seeders with verified BLAKE3 hashing and
    /// progress callbacks. Optionally exports the verified file to `destination_path`.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_blob(
        &self,
        blob_hash: &BlobHash,
        filename: &str,
        group_id: &GroupId,
        explicit_seeders: &[PeerId],
        total_bytes_hint: u64,
        destination_path: Option<&Path>,
        pinned: bool,
        state_db: &StateDb,
        on_progress: Option<BlobTransferCallback>,
    ) -> Result<u64, NetP2pError> {
        let hash = hash_from_blob_hash(blob_hash)?;
        let mut provider_peers = explicit_seeders.to_vec();
        if provider_peers.is_empty() {
            provider_peers = self.seeders_for(blob_hash);
        }

        let seeder_count = provider_peers.len().min(u8::MAX as usize) as u8;
        let emit = |state, transferred, error| {
            if let Some(cb) = &on_progress {
                cb(BlobTransferProgress {
                    blob_hash: blob_hash.clone(),
                    filename: filename.to_owned(),
                    direction: BlobTransferDirection::Download,
                    state,
                    bytes_transferred: transferred,
                    total_bytes: total_bytes_hint,
                    seeder_count,
                    error,
                });
            }
        };

        emit(BlobTransferState::Queued, 0, None);

        let already_have = self.has_blob(blob_hash).await?;
        if !already_have {
            if provider_peers.is_empty() {
                emit(
                    BlobTransferState::Unavailable,
                    0,
                    Some("no online seeders known".into()),
                );
                return Err(NetP2pError::Blob("no online seeders known".into()));
            }
            let endpoint_ids: Vec<EndpointId> = provider_peers
                .iter()
                .filter_map(|p| peer_id_to_endpoint_id(p).ok())
                .collect();
            if endpoint_ids.is_empty() {
                emit(
                    BlobTransferState::Failed,
                    0,
                    Some("invalid seeder peer IDs".into()),
                );
                return Err(NetP2pError::Blob("invalid seeder peer IDs".into()));
            }

            let mut stream = self
                .downloader
                .download(hash, Shuffled::new(endpoint_ids))
                .stream()
                .await
                .map_err(|e| NetP2pError::Blob(format!("download stream failed: {e}")))?;

            let mut last_progress = 0u64;
            let mut failed_err: Option<String> = None;
            while let Some(item) = stream.next().await {
                match item {
                    DownloadProgressItem::Progress(bytes) => {
                        last_progress = bytes;
                        emit(BlobTransferState::Transferring, bytes, None);
                    }
                    DownloadProgressItem::Error(err) => {
                        failed_err = Some(err.to_string());
                    }
                    DownloadProgressItem::DownloadError => {
                        failed_err = Some("blob download failed from all providers".into());
                    }
                    DownloadProgressItem::PartComplete { .. }
                    | DownloadProgressItem::TryProvider { .. }
                    | DownloadProgressItem::ProviderFailed { .. } => {}
                }
            }

            if let Some(err) = failed_err {
                emit(BlobTransferState::Failed, last_progress, Some(err.clone()));
                return Err(NetP2pError::Blob(err));
            }

            // Pin via named tag so iroh-blobs retains it until our LRU quota evicts it.
            self.store()
                .tags()
                .set(
                    blob_tag_name(blob_hash),
                    iroh_blobs::HashAndFormat::new(hash, BlobFormat::Raw),
                )
                .await
                .map_err(|e| NetP2pError::Blob(format!("tag downloaded blob: {e}")))?;
        }

        let size_bytes = self.read_blob_bytes(blob_hash).await?.len() as u64;
        if let Some(dest) = destination_path {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            self.store()
                .blobs()
                .export(hash, dest)
                .await
                .map_err(|e| NetP2pError::Blob(format!("export failed: {e}")))?;
        }

        state_db.record_blob_access(blob_hash, group_id, size_bytes, now_ms(), pinned)?;
        emit(BlobTransferState::Completed, size_bytes, None);
        Ok(size_bytes)
    }

    /// Runs LRU quota eviction against `state_db`'s `blob_cache` table (respecting pinned blobs)
    /// and deletes the corresponding `iroh-blobs` named tags so GC can reclaim disk space.
    pub async fn evict_lru_blobs(
        &self,
        group_id: Option<&GroupId>,
        max_bytes: u64,
        max_age_ms: Option<u64>,
        state_db: &StateDb,
    ) -> Result<Vec<BlobHash>, NetP2pError> {
        let evicted = state_db.evict_lru_blobs(group_id, max_bytes, max_age_ms, now_ms())?;
        for hash in &evicted {
            let _ = self.store().tags().delete(blob_tag_name(hash)).await;
        }
        Ok(evicted)
    }
}

fn hash_from_blob_hash(blob_hash: &BlobHash) -> Result<Hash, NetP2pError> {
    let bytes = blob_hash.to_bytes()?;
    Ok(Hash::from_bytes(bytes))
}

fn blob_tag_name(blob_hash: &BlobHash) -> Vec<u8> {
    format!("truongchat:{}", blob_hash.as_str()).into_bytes()
}

fn read_header_prefix(path: &Path, max_bytes: usize) -> Result<Vec<u8>, std::io::Error> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; max_bytes];
    let n = file.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}
