//! Open-internet defense-in-depth security controls for `/truongchat/media/1`:
//! - Strict peer allowlist enforcement (`PeerAccessControl`) on incoming QUIC connections and frames.
//! - Application-layer `ChaCha20-Poly1305` AEAD encryption (`MediaEpochCipher`) for voice datagrams,
//!   video GoP frame payloads, and screen-share audio frames, keyed by the group's 32-byte
//!   `epoch_key` with domain-separated AAD binding `(epoch_id, sender_peer_id, seq/gop_id)`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use parking_lot::RwLock;
use rand::Rng;
use truongchat_protocol::PeerId;

use crate::transport::MediaTransportError;

/// Sealed voice datagram payload envelope magic (`"TCVM"`).
pub const MEDIA_VOICE_MAGIC: [u8; 4] = *b"TCVM";
/// Sealed video frame payload envelope magic (`"TCMV"`).
pub const MEDIA_VIDEO_MAGIC: [u8; 4] = *b"TCMV";
/// Sealed screen-share audio payload envelope magic (`"TCMA"`).
pub const MEDIA_SSAUDIO_MAGIC: [u8; 4] = *b"TCMA";

const ENVELOPE_VERSION: u8 = 1;
const NONCE_LEN: usize = 12;
/// Fixed header size: 4B magic + 1B version + 4B epoch_id (LE) + 12B nonce = 21 bytes.
pub const MEDIA_ENVELOPE_HEADER_LEN: usize = 4 + 1 + 4 + NONCE_LEN;
const TAG_LEN: usize = 16;

/// Thread-safe peer allowlist gating incoming `/truongchat/media/1` connections and frames.
///
/// When `enforced` is `true`, only peers explicitly inserted via [`Self::allow_peer`] are
/// accepted; all strangers and revoked peers are rejected immediately at QUIC accept time
/// and dropped mid-session upon [`Self::revoke_peer`].
#[derive(Debug)]
pub struct PeerAccessControl {
    enforced: AtomicBool,
    allowed: RwLock<HashSet<PeerId>>,
}

impl Default for PeerAccessControl {
    fn default() -> Self {
        Self::open()
    }
}

impl PeerAccessControl {
    /// Creates an open access policy (permits any peer until [`Self::set_enforced(true)`]).
    #[must_use]
    pub fn open() -> Self {
        Self {
            enforced: AtomicBool::new(false),
            allowed: RwLock::new(HashSet::new()),
        }
    }

    /// Creates a fail-closed strict allowlist policy (rejects every peer unless explicitly allowed).
    #[must_use]
    pub fn strict() -> Self {
        Self {
            enforced: AtomicBool::new(true),
            allowed: RwLock::new(HashSet::new()),
        }
    }

    /// Enables or disables strict allowlist enforcement.
    pub fn set_enforced(&self, enforced: bool) {
        self.enforced.store(enforced, Ordering::Release);
    }

    /// Returns whether strict allowlist enforcement is active.
    #[must_use]
    pub fn is_enforced(&self) -> bool {
        self.enforced.load(Ordering::Acquire)
    }

    /// Authorizes `peer_id` to connect and send media over `/truongchat/media/1`.
    pub fn allow_peer(&self, peer_id: PeerId) {
        self.allowed.write().insert(peer_id);
    }

    /// Revokes `peer_id` so future connections and in-flight frames are rejected immediately.
    pub fn revoke_peer(&self, peer_id: &PeerId) -> bool {
        self.allowed.write().remove(peer_id)
    }

    /// Returns `true` when `peer_id` is authorized to communicate on `/truongchat/media/1`.
    #[must_use]
    pub fn is_allowed(&self, peer_id: &PeerId) -> bool {
        if !self.enforced.load(Ordering::Acquire) {
            return true;
        }
        self.allowed.read().contains(peer_id)
    }

    /// Atomically replaces the entire allowlist with `peers` (dropping any previously allowed or
    /// revoked peers not present in the new active set).
    pub fn replace_allowed<I>(&self, peers: I)
    where
        I: IntoIterator<Item = PeerId>,
    {
        let mut allowed = self.allowed.write();
        allowed.clear();
        allowed.extend(peers);
    }

    /// Returns the number of peers currently in the allowlist.
    #[must_use]
    pub fn allowed_count(&self) -> usize {
        self.allowed.read().len()
    }
}

/// Application-layer `ChaCha20-Poly1305` AEAD media cipher keyed by group epoch keys.
///
/// Key material is intentionally omitted from [`fmt::Debug`] so secrets never leak to logs.
pub struct MediaEpochCipher {
    require_encryption: AtomicBool,
    active_epoch_id: AtomicU32,
    keys: RwLock<HashMap<u32, [u8; 32]>>,
}

impl fmt::Debug for MediaEpochCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaEpochCipher")
            .field("require_encryption", &self.require_encryption())
            .field("active_epoch_id", &self.active_epoch_id())
            .field("key_count", &self.keys.read().len())
            .finish()
    }
}

impl Default for MediaEpochCipher {
    fn default() -> Self {
        Self::new(false)
    }
}

impl MediaEpochCipher {
    /// Creates a new empty epoch cipher.
    ///
    /// When `require_encryption` is `true`, inbound plaintext frames lacking a valid AEAD
    /// envelope are rejected strictly.
    #[must_use]
    pub fn new(require_encryption: bool) -> Self {
        Self {
            require_encryption: AtomicBool::new(require_encryption),
            active_epoch_id: AtomicU32::new(0),
            keys: RwLock::new(HashMap::new()),
        }
    }

    /// Enables or disables mandatory inbound media encryption.
    pub fn set_require_encryption(&self, required: bool) {
        self.require_encryption.store(required, Ordering::Release);
    }

    /// Returns whether mandatory inbound encryption is enabled.
    #[must_use]
    pub fn require_encryption(&self) -> bool {
        self.require_encryption.load(Ordering::Acquire)
    }

    /// Returns `true` when at least one epoch key is installed.
    #[must_use]
    pub fn has_active_key(&self) -> bool {
        !self.keys.read().is_empty()
    }

    /// Returns the currently active outbound epoch ID.
    #[must_use]
    pub fn active_epoch_id(&self) -> u32 {
        self.active_epoch_id.load(Ordering::Acquire)
    }

    /// Installs or updates a 256-bit group epoch key and promotes it as active if newer.
    pub fn set_epoch_key(&self, epoch_id: u32, key: [u8; 32]) {
        self.keys.write().insert(epoch_id, key);
        let cur = self.active_epoch_id.load(Ordering::Acquire);
        if epoch_id >= cur {
            self.active_epoch_id.store(epoch_id, Ordering::Release);
        }
    }

    /// Rotates strictly to `new_epoch_id`, zeroizing and removing all earlier epoch keys so
    /// kicked/revoked members lose media decryption/injection capability immediately.
    pub fn rotate_to_epoch(&self, new_epoch_id: u32, key: [u8; 32]) {
        let mut keys = self.keys.write();
        keys.retain(|&id, k| {
            if id < new_epoch_id {
                k.fill(0);
                false
            } else {
                true
            }
        });
        keys.insert(new_epoch_id, key);
        self.active_epoch_id.store(new_epoch_id, Ordering::Release);
    }

    /// Revokes and zeroizes a specific epoch key.
    pub fn revoke_epoch(&self, epoch_id: u32) {
        if let Some(mut key) = self.keys.write().remove(&epoch_id) {
            key.fill(0);
        }
    }

    /// Zeroizes and removes all installed epoch keys and resets the active epoch ID to `0`.
    pub fn clear_all_keys(&self) {
        let mut keys = self.keys.write();
        for key in keys.values_mut() {
            key.fill(0);
        }
        keys.clear();
        self.active_epoch_id.store(0, Ordering::Release);
    }

    /// Returns `true` if `data` begins with the given 4-byte envelope magic.
    #[must_use]
    pub fn is_envelope(data: &[u8], magic: [u8; 4]) -> bool {
        data.len() >= MEDIA_ENVELOPE_HEADER_LEN + TAG_LEN
            && data[0..4] == magic
            && data[4] == ENVELOPE_VERSION
    }

    /// Encrypts a voice datagram Opus payload bound to `(epoch_id, sender_peer_id, seq)`.
    pub fn encrypt_voice_payload(
        &self,
        sender_peer_id: &PeerId,
        seq: u16,
        plaintext: &[u8],
    ) -> Result<(u32, Vec<u8>), MediaTransportError> {
        let epoch_id = self.active_epoch_id();
        let aad = build_voice_aad(epoch_id, sender_peer_id, seq);
        let sealed = self.seal_with_epoch(MEDIA_VOICE_MAGIC, epoch_id, &aad, plaintext)?;
        Ok((epoch_id, sealed))
    }

    /// Decrypts and authenticates a voice datagram payload bound to `(sender_peer_id, seq)`.
    pub fn decrypt_voice_payload(
        &self,
        sender_peer_id: &PeerId,
        seq: u16,
        sealed: &[u8],
    ) -> Result<(u32, Vec<u8>), MediaTransportError> {
        let epoch_id = parse_envelope_epoch(MEDIA_VOICE_MAGIC, sealed)?;
        let aad = build_voice_aad(epoch_id, sender_peer_id, seq);
        let plaintext = self.open_with_epoch(MEDIA_VOICE_MAGIC, epoch_id, &aad, sealed)?;
        Ok((epoch_id, plaintext))
    }

    /// Encrypts a video GoP frame payload bound to `(epoch_id, sender_peer_id, gop_id, frame_index)`.
    pub fn encrypt_video_payload(
        &self,
        sender_peer_id: &PeerId,
        gop_id: u32,
        frame_index: u32,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, MediaTransportError> {
        let epoch_id = self.active_epoch_id();
        let aad = build_video_aad(epoch_id, sender_peer_id, gop_id, frame_index);
        self.seal_with_epoch(MEDIA_VIDEO_MAGIC, epoch_id, &aad, plaintext)
    }

    /// Decrypts and authenticates a video GoP frame payload bound to
    /// `(sender_peer_id, gop_id, frame_index)`.
    pub fn decrypt_video_payload(
        &self,
        sender_peer_id: &PeerId,
        gop_id: u32,
        frame_index: u32,
        sealed: &[u8],
    ) -> Result<(u32, Vec<u8>), MediaTransportError> {
        let epoch_id = parse_envelope_epoch(MEDIA_VIDEO_MAGIC, sealed)?;
        let aad = build_video_aad(epoch_id, sender_peer_id, gop_id, frame_index);
        let plaintext = self.open_with_epoch(MEDIA_VIDEO_MAGIC, epoch_id, &aad, sealed)?;
        Ok((epoch_id, plaintext))
    }

    /// Encrypts a screen-share audio Opus payload bound to `(epoch_id, sender_peer_id, seq)`.
    pub fn encrypt_ssaudio_payload(
        &self,
        sender_peer_id: &PeerId,
        seq: u32,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, MediaTransportError> {
        let epoch_id = self.active_epoch_id();
        let aad = build_ssaudio_aad(epoch_id, sender_peer_id, seq);
        self.seal_with_epoch(MEDIA_SSAUDIO_MAGIC, epoch_id, &aad, plaintext)
    }

    /// Decrypts and authenticates a screen-share audio payload bound to `(sender_peer_id, seq)`.
    pub fn decrypt_ssaudio_payload(
        &self,
        sender_peer_id: &PeerId,
        seq: u32,
        sealed: &[u8],
    ) -> Result<(u32, Vec<u8>), MediaTransportError> {
        let epoch_id = parse_envelope_epoch(MEDIA_SSAUDIO_MAGIC, sealed)?;
        let aad = build_ssaudio_aad(epoch_id, sender_peer_id, seq);
        let plaintext = self.open_with_epoch(MEDIA_SSAUDIO_MAGIC, epoch_id, &aad, sealed)?;
        Ok((epoch_id, plaintext))
    }

    fn seal_with_epoch(
        &self,
        magic: [u8; 4],
        epoch_id: u32,
        aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, MediaTransportError> {
        let key = self.keys.read().get(&epoch_id).copied().ok_or_else(|| {
            MediaTransportError::Encryption(format!("no epoch key installed for epoch {epoch_id}"))
        })?;
        let cipher = ChaCha20Poly1305::new((&key).into());
        let mut nonce_bytes = [0u8; NONCE_LEN];
        rand::rng().fill_bytes(&mut nonce_bytes);
        let ciphertext = cipher
            .encrypt(
                &Nonce::from(nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad,
                },
            )
            .map_err(|_| MediaTransportError::Encryption("AEAD encrypt failed".into()))?;

        let mut out = Vec::with_capacity(MEDIA_ENVELOPE_HEADER_LEN + ciphertext.len());
        out.extend_from_slice(&magic);
        out.push(ENVELOPE_VERSION);
        out.extend_from_slice(&epoch_id.to_le_bytes());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    fn open_with_epoch(
        &self,
        magic: [u8; 4],
        epoch_id: u32,
        aad: &[u8],
        sealed: &[u8],
    ) -> Result<Vec<u8>, MediaTransportError> {
        if !Self::is_envelope(sealed, magic) {
            return Err(MediaTransportError::Encryption(
                "invalid media AEAD envelope".into(),
            ));
        }
        let key = self.keys.read().get(&epoch_id).copied().ok_or_else(|| {
            MediaTransportError::Encryption(format!("unknown or revoked epoch {epoch_id}"))
        })?;
        let cipher = ChaCha20Poly1305::new((&key).into());
        let nonce = Nonce::try_from(&sealed[9..MEDIA_ENVELOPE_HEADER_LEN])
            .map_err(|_| MediaTransportError::Encryption("invalid nonce length".into()))?;
        let ciphertext = &sealed[MEDIA_ENVELOPE_HEADER_LEN..];
        cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: ciphertext,
                    aad,
                },
            )
            .map_err(|_| MediaTransportError::Encryption("AEAD authentication failed".into()))
    }
}

fn parse_envelope_epoch(magic: [u8; 4], sealed: &[u8]) -> Result<u32, MediaTransportError> {
    if !MediaEpochCipher::is_envelope(sealed, magic) {
        return Err(MediaTransportError::Encryption(
            "invalid or truncated media AEAD envelope".into(),
        ));
    }
    Ok(u32::from_le_bytes([
        sealed[5], sealed[6], sealed[7], sealed[8],
    ]))
}

fn push_sender_aad(out: &mut Vec<u8>, domain: &[u8], epoch_id: u32, sender_peer_id: &PeerId) {
    out.extend_from_slice(domain);
    out.extend_from_slice(&epoch_id.to_le_bytes());
    let sender_bytes = sender_peer_id.0.as_bytes();
    out.extend_from_slice(&(sender_bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(sender_bytes);
}

fn build_voice_aad(epoch_id: u32, sender_peer_id: &PeerId, seq: u16) -> Vec<u8> {
    let mut aad = Vec::with_capacity(32 + sender_peer_id.0.len());
    push_sender_aad(
        &mut aad,
        b"truongchat-media-voice-v1",
        epoch_id,
        sender_peer_id,
    );
    aad.extend_from_slice(&seq.to_le_bytes());
    aad
}

fn build_video_aad(
    epoch_id: u32,
    sender_peer_id: &PeerId,
    gop_id: u32,
    frame_index: u32,
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(40 + sender_peer_id.0.len());
    push_sender_aad(
        &mut aad,
        b"truongchat-media-video-v1",
        epoch_id,
        sender_peer_id,
    );
    aad.extend_from_slice(&gop_id.to_le_bytes());
    aad.extend_from_slice(&frame_index.to_le_bytes());
    aad
}

fn build_ssaudio_aad(epoch_id: u32, sender_peer_id: &PeerId, seq: u32) -> Vec<u8> {
    let mut aad = Vec::with_capacity(36 + sender_peer_id.0.len());
    push_sender_aad(
        &mut aad,
        b"truongchat-media-ssaudio-v1",
        epoch_id,
        sender_peer_id,
    );
    aad.extend_from_slice(&seq.to_le_bytes());
    aad
}
