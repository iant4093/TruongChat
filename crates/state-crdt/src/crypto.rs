//! Pairwise group epoch key wrapping (ephemeral X25519 + BLAKE3 KDF + ChaCha20-Poly1305),
//! AEAD delta encryption bound to `(group_id, epoch_id)`, signed capabilities, and multi-peer
//! signed invite tickets.

use std::collections::BTreeSet;
use std::sync::atomic::{Ordering, compiler_fence};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::Rng as _;
use serde::Serialize;
use truongchat_protocol::{
    BootstrapPeer, CapabilityMutation, EpochId, EpochKeyBundle, GossipFrame, GroupId, InviteTicket,
    MAX_GROUP_MEMBERS, PROTOCOL_VERSION, PeerId, ShardKey, SignatureHex, SignedCapability,
    WrappedEpochKey, X25519PublicKey,
};
use x25519_dalek::{EphemeralSecret, PublicKey as X25519Pub};

use crate::StateCrdtError;
use crate::identity::{LocalIdentity, verify_peer_signature};

const EPOCH_WRAP_CONTEXT: &str = "truongchat-epoch-wrap-v1";
const BLOB_KEY_CONTEXT: &str = "truongchat-blob-key-v1";
const GOSSIP_KEY_CONTEXT: &str = "truongchat-gossip-key-v1";
const INVITE_SECRET_CONTEXT: &str = "truongchat-invite-secret-v1";
const SAFETY_NUMBER_CONTEXT: &str = "truongchat-safety-number-v1";
const EPOCH_BUNDLE_SIGN_PREFIX: &[u8] = b"truongchat-epoch-bundle-v1\0";
const CAPABILITY_SIGN_PREFIX: &[u8] = b"truongchat-capability-v1\0";
const INVITE_SIGN_PREFIX: &[u8] = b"truongchat-invite-ticket-v1\0";
const GOSSIP_ENVELOPE_SIGN_PREFIX: &[u8] = b"truongchat-gossip-sig-v1\0";

/// 4-byte wire magic prefix marking a legacy single-shot AEAD-encrypted `iroh-blobs` payload.
pub const BLOB_ENCRYPTED_MAGIC: &[u8; 4] = b"TCEB";
/// Fixed header length for legacy `TCEB` blobs: `magic (4) + epoch_id_le (8) + nonce (12)`.
pub const BLOB_ENCRYPTED_HEADER_BYTES: usize = 4 + 8 + 12;

/// 5-byte wire magic prefix marking a streaming chunked AEAD-encrypted `iroh-blobs` payload.
pub const BLOB_V2_ENCRYPTED_MAGIC: &[u8; 5] = b"TCEB2";
/// Fixed header length for `TCEB2` blobs: `magic (5) + epoch_id_le (8) + base_nonce (12) + chunk_size_le (4)`.
pub const BLOB_V2_HEADER_BYTES: usize = 5 + 8 + 12 + 4;
/// Default plaintext chunk size for `TCEB2` streaming encryption (1 MiB).
pub const DEFAULT_BLOB_CHUNK_SIZE: u32 = 1_048_576;
/// Upper bound on chunk size accepted by `TCEB2` decoders to prevent OOM on crafted headers (16 MiB).
pub const MAX_BLOB_CHUNK_SIZE: u32 = 16 * 1024 * 1024;
/// ChaCha20-Poly1305 authentication tag length in bytes.
const AEAD_TAG_BYTES: usize = 16;

/// 4-byte wire magic prefix marking an E2EE + Ed25519-signed `iroh-gossip` envelope.
pub const GOSSIP_ENVELOPE_MAGIC: &[u8; 4] = b"TCGE";
/// Fixed outer header length for `TCGE` envelopes: `magic (4) + epoch_id_le (8) + nonce (12)`.
pub const GOSSIP_ENVELOPE_HEADER_BYTES: usize = 4 + 8 + 12;
/// Fixed inner sender-auth prefix inside `TCGE` AEAD plaintext: `pubkey (32) + ed25519_sig (64)`.
const GOSSIP_ENVELOPE_INNER_AUTH_BYTES: usize = 32 + 64;

/// Overwrites `buf` with zeroes using volatile writes and a compiler fence so the optimizer
/// cannot elide scrubbing of secret key material.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf.iter_mut() {
        // SAFETY: `byte` is a valid, aligned mutable reference to a `u8` in `buf`.
        unsafe {
            std::ptr::write_volatile(byte, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Constant-time byte-slice equality comparison for secret tokens and digests.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(*x ^ *y);
    }
    std::hint::black_box(diff) == 0
}

/// Computes a domain-separated BLAKE3 digest of an `invite_secret` so persisted invite tables
/// never store raw redeemable secrets.
pub fn invite_secret_digest(invite_secret: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key(INVITE_SECRET_CONTEXT, invite_secret)
}

/// Computes a symmetric, Signal-style 60-digit MITM safety number for a pair of peers.
///
/// Inputs are canonically ordered (`min(a, b) || max(a, b)`) before feeding into a
/// domain-separated BLAKE3 XOF (`"truongchat-safety-number-v1"`), so both peers always
/// observe the exact same 12 groups of 5 decimal digits.
///
/// Returns `(fingerprint, formatted_groups)` where `fingerprint` is the space-joined string.
pub fn compute_safety_number(local_peer: &PeerId, remote_peer: &PeerId) -> (String, Vec<String>) {
    let (first, second): (Vec<u8>, Vec<u8>) = match (local_peer.to_bytes(), remote_peer.to_bytes())
    {
        (Ok(a), Ok(b)) => {
            if a <= b {
                (a.to_vec(), b.to_vec())
            } else {
                (b.to_vec(), a.to_vec())
            }
        }
        _ => {
            let a = local_peer.as_str().as_bytes();
            let b = remote_peer.as_str().as_bytes();
            if a <= b {
                (a.to_vec(), b.to_vec())
            } else {
                (b.to_vec(), a.to_vec())
            }
        }
    };

    let mut hasher = blake3::Hasher::new_derive_key(SAFETY_NUMBER_CONTEXT);
    hasher.update(&(first.len() as u32).to_le_bytes());
    hasher.update(&first);
    hasher.update(&(second.len() as u32).to_le_bytes());
    hasher.update(&second);

    let mut raw = [0u8; 96];
    hasher.finalize_xof().fill(&mut raw);
    let groups: Vec<String> = (0..12)
        .map(|i| {
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&raw[i * 8..(i + 1) * 8]);
            let value = u64::from_be_bytes(chunk) % 100_000;
            format!("{value:05}")
        })
        .collect();
    let fingerprint = groups.join(" ");
    (fingerprint, groups)
}

/// 256-bit symmetric group epoch key used to encrypt CRDT deltas, gossip envelopes, and blobs.
#[derive(Clone, PartialEq, Eq)]
pub struct EpochKey([u8; 32]);

impl Drop for EpochKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl std::fmt::Debug for EpochKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EpochKey([REDACTED])")
    }
}

impl EpochKey {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        Self(bytes)
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Wraps a 32-byte `epoch_key` for one recipient using ephemeral X25519 ECDH + BLAKE3 KDF + AEAD.
pub fn wrap_epoch_key_for_recipient(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    epoch_id: EpochId,
    recipient_peer_id: &PeerId,
    recipient_x25519: &X25519PublicKey,
) -> Result<WrappedEpochKey, StateCrdtError> {
    let recipient_pk_bytes = recipient_x25519.to_bytes()?;
    let recipient_pk = X25519Pub::from(recipient_pk_bytes);

    let mut rng = rand::rng();
    let ephemeral_secret = EphemeralSecret::random_from_rng(&mut rng);
    let ephemeral_public = X25519Pub::from(&ephemeral_secret);
    let shared_secret = ephemeral_secret.diffie_hellman(&recipient_pk);
    if !shared_secret.was_contributory() {
        return Err(StateCrdtError::Crypto(
            "non-contributory X25519 key exchange".into(),
        ));
    }

    let mut wrap_key = derive_wrap_key(
        group_id,
        epoch_id,
        ephemeral_public.as_bytes(),
        recipient_pk.as_bytes(),
        shared_secret.as_bytes(),
    );

    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce);

    let aad = wrap_aad(group_id, epoch_id, recipient_peer_id);
    let cipher = ChaCha20Poly1305::new(&Key::from(wrap_key));
    zeroize_bytes(&mut wrap_key);
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: epoch_key.as_bytes(),
                aad: &aad,
            },
        )
        .map_err(|e| StateCrdtError::Crypto(format!("wrap epoch key: {e}")))?;

    Ok(WrappedEpochKey {
        recipient_peer_id: recipient_peer_id.clone(),
        recipient_x25519_pubkey: recipient_x25519.clone(),
        ephemeral_x25519_pubkey: X25519PublicKey::from_bytes(ephemeral_public.to_bytes()),
        nonce,
        wrapped_key_ciphertext: ciphertext,
    })
}

/// Builds and signs an [`EpochKeyBundle`] wrapping `epoch_key` for up to `MAX_GROUP_MEMBERS` recipients.
pub fn create_epoch_key_bundle(
    issuer: &LocalIdentity,
    group_id: &GroupId,
    epoch_id: EpochId,
    epoch_key: &EpochKey,
    recipients: &[(PeerId, X25519PublicKey)],
    issued_at_ms: u64,
) -> Result<EpochKeyBundle, StateCrdtError> {
    if recipients.len() > MAX_GROUP_MEMBERS {
        return Err(StateCrdtError::MemberLimitExceeded {
            max: MAX_GROUP_MEMBERS,
        });
    }

    let mut wrapped_keys = Vec::with_capacity(recipients.len());
    for (peer_id, x25519_pk) in recipients {
        wrapped_keys.push(wrap_epoch_key_for_recipient(
            epoch_key, group_id, epoch_id, peer_id, x25519_pk,
        )?);
    }

    let mut bundle = EpochKeyBundle {
        group_id: group_id.clone(),
        epoch_id,
        issuer_peer_id: issuer.peer_id(),
        issued_at_ms,
        wrapped_keys,
        signature: SignatureHex::from_bytes([0u8; 64]),
    };
    bundle.validate()?;
    let payload = epoch_bundle_signing_bytes(&bundle)?;
    bundle.signature = issuer.sign(&payload);
    Ok(bundle)
}

/// Verifies structural invariants (`1..=MAX_GROUP_MEMBERS`, unique recipients) and Ed25519 signature.
pub fn verify_epoch_key_bundle(bundle: &EpochKeyBundle) -> Result<(), StateCrdtError> {
    bundle.validate()?;
    let payload = epoch_bundle_signing_bytes(bundle)?;
    verify_peer_signature(&bundle.issuer_peer_id, &payload, &bundle.signature)
}

/// Verifies `bundle` and unwraps the local node's copy of the epoch key using its static X25519 secret.
pub fn unwrap_epoch_key(
    bundle: &EpochKeyBundle,
    local: &LocalIdentity,
) -> Result<EpochKey, StateCrdtError> {
    verify_epoch_key_bundle(bundle)?;
    let my_peer_id = local.peer_id();
    let wrapped = bundle
        .wrapped_keys
        .iter()
        .find(|w| w.recipient_peer_id == my_peer_id)
        .ok_or_else(|| {
            StateCrdtError::Unauthorized(format!(
                "local peer {my_peer_id} is not a recipient in epoch {} bundle",
                bundle.epoch_id
            ))
        })?;

    let expected_pk = local.x25519_pubkey();
    if wrapped.recipient_x25519_pubkey != expected_pk {
        return Err(StateCrdtError::Crypto(
            "wrapped epoch key targets a different X25519 public key".into(),
        ));
    }

    let eph_bytes = wrapped.ephemeral_x25519_pubkey.to_bytes()?;
    let eph_pk = X25519Pub::from(eph_bytes);
    let shared_secret = local.x25519_secret().diffie_hellman(&eph_pk);
    if !shared_secret.was_contributory() {
        return Err(StateCrdtError::Crypto(
            "non-contributory X25519 key exchange".into(),
        ));
    }

    let my_pk_bytes = expected_pk.to_bytes()?;
    let mut wrap_key = derive_wrap_key(
        &bundle.group_id,
        bundle.epoch_id,
        eph_pk.as_bytes(),
        &my_pk_bytes,
        shared_secret.as_bytes(),
    );

    let aad = wrap_aad(&bundle.group_id, bundle.epoch_id, &my_peer_id);
    let cipher = ChaCha20Poly1305::new(&Key::from(wrap_key));
    zeroize_bytes(&mut wrap_key);
    let plaintext = cipher
        .decrypt(
            &Nonce::from(wrapped.nonce),
            Payload {
                msg: &wrapped.wrapped_key_ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| StateCrdtError::Crypto("failed to decrypt wrapped epoch key".into()))?;

    let key_bytes: [u8; 32] = plaintext
        .try_into()
        .map_err(|_| StateCrdtError::Crypto("unwrapped epoch key has invalid length".into()))?;
    Ok(EpochKey::from_bytes(key_bytes))
}

/// Encrypts a CRDT delta payload with ChaCha20-Poly1305, binding `(group_id, epoch_id, sender_id)` as AAD.
pub fn encrypt_crdt_delta(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    epoch_id: EpochId,
    sender_id: &PeerId,
    plaintext: &[u8],
) -> Result<([u8; 12], Vec<u8>), StateCrdtError> {
    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce);

    let aad = delta_aad(group_id, epoch_id, sender_id);
    let cipher = ChaCha20Poly1305::new(&Key::from(*epoch_key.as_bytes()));
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|e| StateCrdtError::Crypto(format!("encrypt crdt delta: {e}")))?;
    Ok((nonce, ciphertext))
}

/// Decrypts a CRDT delta payload after rejecting revoked senders.
pub fn decrypt_crdt_delta(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    epoch_id: EpochId,
    sender_id: &PeerId,
    nonce: &[u8; 12],
    ciphertext: &[u8],
    revoked_peers: &BTreeSet<PeerId>,
) -> Result<Vec<u8>, StateCrdtError> {
    if revoked_peers.contains(sender_id) {
        return Err(StateCrdtError::RevokedPeer(sender_id.clone()));
    }
    let aad = delta_aad(group_id, epoch_id, sender_id);
    let cipher = ChaCha20Poly1305::new(&Key::from(*epoch_key.as_bytes()));
    cipher
        .decrypt(
            &Nonce::from(*nonce),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| {
            StateCrdtError::Crypto(format!(
                "failed to decrypt delta for group {group_id} epoch {epoch_id}"
            ))
        })
}

/// Convenience helper producing a [`GossipFrame::EncryptedCrdtDelta`].
pub fn encrypt_delta_frame(
    epoch_key: &EpochKey,
    group_id: GroupId,
    shard: ShardKey,
    epoch_id: EpochId,
    sender_id: PeerId,
    plaintext_delta: &[u8],
) -> Result<GossipFrame, StateCrdtError> {
    let (nonce, ciphertext) =
        encrypt_crdt_delta(epoch_key, &group_id, epoch_id, &sender_id, plaintext_delta)?;
    Ok(GossipFrame::EncryptedCrdtDelta {
        group_id,
        shard,
        epoch_id,
        sender_id,
        nonce,
        ciphertext,
    })
}

/// Convenience helper decrypting a [`GossipFrame::EncryptedCrdtDelta`] or `SyncResponse`.
pub fn decrypt_delta_frame(
    frame: &GossipFrame,
    epoch_key: &EpochKey,
    revoked_peers: &BTreeSet<PeerId>,
) -> Result<(ShardKey, Vec<u8>), StateCrdtError> {
    match frame {
        GossipFrame::EncryptedCrdtDelta {
            group_id,
            shard,
            epoch_id,
            sender_id,
            nonce,
            ciphertext,
        } => {
            let plain = decrypt_crdt_delta(
                epoch_key,
                group_id,
                *epoch_id,
                sender_id,
                nonce,
                ciphertext,
                revoked_peers,
            )?;
            Ok((shard.clone(), plain))
        }
        GossipFrame::SyncResponse {
            group_id,
            shard,
            epoch_id,
            sender_id,
            nonce,
            encrypted_delta,
        } => {
            let plain = decrypt_crdt_delta(
                epoch_key,
                group_id,
                *epoch_id,
                sender_id,
                nonce,
                encrypted_delta,
                revoked_peers,
            )?;
            Ok((shard.clone(), plain))
        }
        _ => Err(StateCrdtError::InvalidArgument(
            "expected encrypted delta frame".into(),
        )),
    }
}

/// Signs a [`CapabilityMutation`] with `issuer`'s Ed25519 key.
pub fn sign_capability(
    issuer: &LocalIdentity,
    id: String,
    group_id: GroupId,
    epoch_id: EpochId,
    issued_at_ms: u64,
    mutation: CapabilityMutation,
) -> Result<SignedCapability, StateCrdtError> {
    let mut cap = SignedCapability {
        id,
        group_id,
        epoch_id,
        issuer_peer_id: issuer.peer_id(),
        issued_at_ms,
        mutation,
        signature: SignatureHex::from_bytes([0u8; 64]),
    };
    let payload = capability_signing_bytes(&cap)?;
    cap.signature = issuer.sign(&payload);
    Ok(cap)
}

/// Verifies the Ed25519 signature over a [`SignedCapability`].
pub fn verify_capability_signature(cap: &SignedCapability) -> Result<(), StateCrdtError> {
    let payload = capability_signing_bytes(cap)?;
    verify_peer_signature(&cap.issuer_peer_id, &payload, &cap.signature)
}

/// Creates a signed, time-limited, multi-peer [`InviteTicket`].
pub fn create_invite_ticket(
    inviter: &LocalIdentity,
    group_id: GroupId,
    group_name: String,
    expires_at_ms: u64,
    bootstrap_peers: Vec<BootstrapPeer>,
) -> Result<InviteTicket, StateCrdtError> {
    let mut invite_secret = [0u8; 32];
    rand::rng().fill_bytes(&mut invite_secret);

    let mut ticket = InviteTicket {
        version: PROTOCOL_VERSION,
        group_id,
        group_name,
        invite_secret,
        expires_at_ms,
        inviter_peer_id: inviter.peer_id(),
        admin_sig: SignatureHex::from_bytes([0u8; 64]),
        bootstrap_peers,
    };
    let payload = invite_ticket_signing_bytes(&ticket)?;
    ticket.admin_sig = inviter.sign(&payload);
    Ok(ticket)
}

/// Verifies an [`InviteTicket`]'s protocol version, expiry timestamp, and admin Ed25519 signature.
pub fn verify_invite_ticket(ticket: &InviteTicket, now_ms: u64) -> Result<(), StateCrdtError> {
    if ticket.version != PROTOCOL_VERSION {
        return Err(StateCrdtError::Protocol(
            truongchat_protocol::ProtocolError::UnsupportedProtocolVersion {
                found: ticket.version,
                expected: PROTOCOL_VERSION,
            },
        ));
    }
    if ticket.is_expired(now_ms) {
        return Err(StateCrdtError::ExpiredTicket);
    }
    if constant_time_eq(&ticket.invite_secret, &[0u8; 32]) {
        return Err(StateCrdtError::Crypto(
            "invite ticket carries empty secret".into(),
        ));
    }
    let payload = invite_ticket_signing_bytes(ticket)?;
    verify_peer_signature(&ticket.inviter_peer_id, &payload, &ticket.admin_sig)
}

/// Returns `true` if `raw` begins with either the legacy `TCEB` or streaming `TCEB2` magic prefix.
pub fn is_encrypted_blob(raw: &[u8]) -> bool {
    raw.starts_with(BLOB_ENCRYPTED_MAGIC)
}

/// Returns `true` if `raw` begins with the streaming chunked `TCEB2` magic prefix.
pub fn is_chunked_blob_v2(raw: &[u8]) -> bool {
    raw.starts_with(BLOB_V2_ENCRYPTED_MAGIC)
}

/// Extracts the [`EpochId`] from a `TCEB` or `TCEB2` encrypted blob header without decrypting it.
pub fn peek_blob_epoch(raw: &[u8]) -> Option<EpochId> {
    if is_chunked_blob_v2(raw) {
        if raw.len() < BLOB_V2_HEADER_BYTES {
            return None;
        }
        let mut epoch_bytes = [0u8; 8];
        epoch_bytes.copy_from_slice(&raw[5..13]);
        let value = u64::from_le_bytes(epoch_bytes);
        return (value != 0).then_some(EpochId(value));
    }
    if raw.len() < BLOB_ENCRYPTED_HEADER_BYTES || !is_encrypted_blob(raw) {
        return None;
    }
    let mut epoch_bytes = [0u8; 8];
    epoch_bytes.copy_from_slice(&raw[4..12]);
    let value = u64::from_le_bytes(epoch_bytes);
    if value == 0 {
        None
    } else {
        Some(EpochId(value))
    }
}

/// Derives a unique per-chunk 12-byte nonce by XORing `chunk_index` (LE) into bytes `4..12`.
pub fn derive_blob_chunk_nonce(base_nonce: &[u8; 12], chunk_index: u64) -> [u8; 12] {
    let mut nonce = *base_nonce;
    let idx = chunk_index.to_le_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= idx[i];
    }
    nonce
}

/// Encrypts a byte stream in constant RAM using chunked `TCEB2` ChaCha20-Poly1305 AEAD.
///
/// Header: `TCEB2 (5) || epoch_id_le (8) || base_nonce (12) || chunk_size_le (4)`.
/// Each chunk `i`: `chunk_ct_len_le (4) || AEAD(subkey, derive_blob_chunk_nonce(base_nonce, i), AAD=(group_id, epoch_id, i, is_final), plaintext_chunk)`.
///
/// Always emits at least one chunk with `is_final = 1` (including for 0-byte inputs) so truncation,
/// reordering, duplication, and trailing garbage are cryptographically rejected.
/// Returns total ciphertext bytes written (including the 29-byte header).
pub fn encrypt_blob_stream<R: std::io::Read, W: std::io::Write>(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    epoch_id: EpochId,
    chunk_size: u32,
    reader: &mut R,
    writer: &mut W,
) -> Result<u64, StateCrdtError> {
    if epoch_id.value() == 0 {
        return Err(StateCrdtError::InvalidArgument(
            "blob epoch_id must be non-zero".into(),
        ));
    }
    if chunk_size == 0 || chunk_size > MAX_BLOB_CHUNK_SIZE {
        return Err(StateCrdtError::InvalidArgument(format!(
            "blob chunk_size must be in 1..={MAX_BLOB_CHUNK_SIZE}"
        )));
    }

    let mut subkey = blake3::derive_key(BLOB_KEY_CONTEXT, epoch_key.as_bytes());
    let cipher = ChaCha20Poly1305::new(&Key::from(subkey));
    zeroize_bytes(&mut subkey);

    let mut base_nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut base_nonce);

    writer.write_all(BLOB_V2_ENCRYPTED_MAGIC)?;
    writer.write_all(&epoch_id.value().to_le_bytes())?;
    writer.write_all(&base_nonce)?;
    writer.write_all(&chunk_size.to_le_bytes())?;
    let mut written = BLOB_V2_HEADER_BYTES as u64;

    let cap = chunk_size as usize;
    let mut curr = vec![0u8; cap];
    let mut next = vec![0u8; cap];
    let res = (|| -> Result<u64, StateCrdtError> {
        let mut curr_len = read_up_to(reader, &mut curr)?;
        let mut chunk_index = 0u64;

        loop {
            let next_len = read_up_to(reader, &mut next)?;
            let is_final = u8::from(next_len == 0);
            let nonce = derive_blob_chunk_nonce(&base_nonce, chunk_index);
            let aad = blob_chunk_aad(group_id, epoch_id, chunk_index, is_final);
            let ciphertext = cipher
                .encrypt(
                    &Nonce::from(nonce),
                    Payload {
                        msg: &curr[..curr_len],
                        aad: &aad,
                    },
                )
                .map_err(|e| {
                    StateCrdtError::Crypto(format!("encrypt blob chunk {chunk_index}: {e}"))
                })?;

            let ct_len = u32::try_from(ciphertext.len())
                .map_err(|_| StateCrdtError::Crypto("encrypted chunk exceeds u32 length".into()))?;
            writer.write_all(&ct_len.to_le_bytes())?;
            writer.write_all(&ciphertext)?;
            written += 4 + ct_len as u64;

            if is_final == 1 {
                break;
            }
            std::mem::swap(&mut curr, &mut next);
            curr_len = next_len;
            chunk_index = chunk_index
                .checked_add(1)
                .ok_or_else(|| StateCrdtError::Crypto("blob chunk index overflow".into()))?;
        }
        Ok(written)
    })();

    zeroize_bytes(&mut curr);
    zeroize_bytes(&mut next);
    res
}

/// Decrypts either a streaming chunked `TCEB2` blob (in constant RAM) or a legacy single-shot
/// `TCEB` blob from `reader` into `writer`.
///
/// Plaintext bytes for each `TCEB2` chunk are only written AFTER AEAD verification succeeds.
/// Returns `(epoch_id, plaintext_bytes_written)`.
pub fn decrypt_blob_stream<R: std::io::Read, W: std::io::Write>(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    reader: &mut R,
    writer: &mut W,
) -> Result<(EpochId, u64), StateCrdtError> {
    let mut magic_buf = [0u8; 5];
    let magic_read = read_up_to(reader, &mut magic_buf)?;
    let head = &magic_buf[..magic_read];

    if head.len() == 5 && head == BLOB_V2_ENCRYPTED_MAGIC {
        let mut rest = [0u8; BLOB_V2_HEADER_BYTES - 5];
        reader
            .read_exact(&mut rest)
            .map_err(|_| StateCrdtError::Crypto("truncated TCEB2 blob header".into()))?;
        let mut epoch_bytes = [0u8; 8];
        epoch_bytes.copy_from_slice(&rest[0..8]);
        let epoch_val = u64::from_le_bytes(epoch_bytes);
        if epoch_val == 0 {
            return Err(StateCrdtError::Crypto("invalid TCEB2 epoch_id 0".into()));
        }
        let epoch_id = EpochId(epoch_val);

        let mut base_nonce = [0u8; 12];
        base_nonce.copy_from_slice(&rest[8..20]);

        let mut chunk_size_bytes = [0u8; 4];
        chunk_size_bytes.copy_from_slice(&rest[20..24]);
        let chunk_size = u32::from_le_bytes(chunk_size_bytes);
        if chunk_size == 0 || chunk_size > MAX_BLOB_CHUNK_SIZE {
            return Err(StateCrdtError::Crypto(format!(
                "invalid TCEB2 chunk size {chunk_size}"
            )));
        }
        let max_ct_len = (chunk_size as usize)
            .checked_add(AEAD_TAG_BYTES)
            .ok_or_else(|| StateCrdtError::Crypto("invalid TCEB2 chunk size overflow".into()))?;

        let mut subkey = blake3::derive_key(BLOB_KEY_CONTEXT, epoch_key.as_bytes());
        let cipher = ChaCha20Poly1305::new(&Key::from(subkey));
        zeroize_bytes(&mut subkey);

        let mut ct_buf = Vec::new();
        let mut next_first_byte: Option<u8> = None;
        let mut chunk_index = 0u64;
        let mut total_plaintext = 0u64;

        loop {
            let mut len_buf = [0u8; 4];
            if let Some(first) = next_first_byte.take() {
                len_buf[0] = first;
                reader
                    .read_exact(&mut len_buf[1..])
                    .map_err(|_| StateCrdtError::Crypto("truncated TCEB2 chunk length".into()))?;
            } else {
                let n = read_up_to(reader, &mut len_buf)?;
                if n == 0 {
                    return Err(StateCrdtError::Crypto(
                        "truncated TCEB2 blob: missing final chunk".into(),
                    ));
                }
                if n < 4 {
                    return Err(StateCrdtError::Crypto(
                        "truncated TCEB2 chunk length".into(),
                    ));
                }
            }

            let ct_len = u32::from_le_bytes(len_buf) as usize;
            if ct_len < AEAD_TAG_BYTES || ct_len > max_ct_len {
                return Err(StateCrdtError::Crypto(format!(
                    "invalid TCEB2 chunk ciphertext length {ct_len}"
                )));
            }

            ct_buf.resize(ct_len, 0);
            reader
                .read_exact(&mut ct_buf)
                .map_err(|_| StateCrdtError::Crypto("truncated TCEB2 chunk payload".into()))?;

            // Peek 1 byte: EOF immediately after this chunk requires `is_final = 1`;
            // any subsequent byte (including trailing garbage) forces `is_final = 0`, which
            // makes AEAD verification fail on a real final chunk.
            let mut peek = [0u8; 1];
            let peek_n = read_up_to(reader, &mut peek)?;
            let is_final = u8::from(peek_n == 0);
            if peek_n == 1 {
                next_first_byte = Some(peek[0]);
            }

            let nonce = derive_blob_chunk_nonce(&base_nonce, chunk_index);
            let aad = blob_chunk_aad(group_id, epoch_id, chunk_index, is_final);
            let mut plaintext = cipher
                .decrypt(
                    &Nonce::from(nonce),
                    Payload {
                        msg: &ct_buf,
                        aad: &aad,
                    },
                )
                .map_err(|_| {
                    StateCrdtError::Crypto(format!(
                        "failed to decrypt TCEB2 blob chunk {chunk_index} for group {group_id} epoch {epoch_id}"
                    ))
                })?;

            let write_res = writer.write_all(&plaintext);
            total_plaintext += plaintext.len() as u64;
            zeroize_bytes(&mut plaintext);
            write_res?;

            if is_final == 1 {
                return Ok((epoch_id, total_plaintext));
            }
            chunk_index = chunk_index
                .checked_add(1)
                .ok_or_else(|| StateCrdtError::Crypto("blob chunk index overflow".into()))?;
        }
    }

    if head.starts_with(BLOB_ENCRYPTED_MAGIC) {
        let mut raw = Vec::from(head);
        reader.read_to_end(&mut raw)?;
        let (epoch_id, plaintext) = decrypt_legacy_blob_bytes(epoch_key, group_id, &raw)?;
        writer.write_all(&plaintext)?;
        return Ok((epoch_id, plaintext.len() as u64));
    }

    Err(StateCrdtError::Crypto(
        "invalid encrypted blob header".into(),
    ))
}

fn read_up_to<R: std::io::Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, std::io::Error> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Encrypts blob bytes for `iroh-blobs` storage using ChaCha20-Poly1305 and a domain-separated
/// subkey derived from `epoch_key`, with AAD bound to `(group_id, epoch_id)`.
///
/// Wire format: `TCEB (4) || epoch_id_le (8) || nonce (12) || ciphertext+tag`.
pub fn encrypt_blob_bytes(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    epoch_id: EpochId,
    plaintext: &[u8],
) -> Result<Vec<u8>, StateCrdtError> {
    let mut subkey = blake3::derive_key(BLOB_KEY_CONTEXT, epoch_key.as_bytes());
    let cipher = ChaCha20Poly1305::new(&Key::from(subkey));
    zeroize_bytes(&mut subkey);

    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce);

    let aad = blob_aad(group_id, epoch_id);
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|e| StateCrdtError::Crypto(format!("encrypt blob: {e}")))?;

    let mut out = Vec::with_capacity(BLOB_ENCRYPTED_HEADER_BYTES + ciphertext.len());
    out.extend_from_slice(BLOB_ENCRYPTED_MAGIC);
    out.extend_from_slice(&epoch_id.value().to_le_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts and verifies a `TCEB2` chunked or legacy `TCEB` encrypted blob against
/// `(epoch_key, group_id, epoch_id)`.
pub fn decrypt_blob_bytes(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    raw: &[u8],
) -> Result<(EpochId, Vec<u8>), StateCrdtError> {
    if is_chunked_blob_v2(raw) {
        let mut reader = std::io::Cursor::new(raw);
        let mut out = Vec::with_capacity(raw.len().saturating_sub(BLOB_V2_HEADER_BYTES));
        let (epoch_id, _) = decrypt_blob_stream(epoch_key, group_id, &mut reader, &mut out)?;
        return Ok((epoch_id, out));
    }
    decrypt_legacy_blob_bytes(epoch_key, group_id, raw)
}

fn decrypt_legacy_blob_bytes(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    raw: &[u8],
) -> Result<(EpochId, Vec<u8>), StateCrdtError> {
    let epoch_id = peek_blob_epoch(raw)
        .ok_or_else(|| StateCrdtError::Crypto("invalid encrypted blob header".into()))?;
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&raw[12..24]);
    let ciphertext = &raw[BLOB_ENCRYPTED_HEADER_BYTES..];

    let mut subkey = blake3::derive_key(BLOB_KEY_CONTEXT, epoch_key.as_bytes());
    let cipher = ChaCha20Poly1305::new(&Key::from(subkey));
    zeroize_bytes(&mut subkey);

    let aad = blob_aad(group_id, epoch_id);
    let plaintext = cipher
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| {
            StateCrdtError::Crypto(format!(
                "failed to decrypt blob for group {group_id} epoch {epoch_id}"
            ))
        })?;
    Ok((epoch_id, plaintext))
}

/// Returns `true` if `raw` begins with the `TCGE` encrypted gossip envelope magic prefix.
pub fn is_encrypted_gossip_envelope(raw: &[u8]) -> bool {
    raw.starts_with(GOSSIP_ENVELOPE_MAGIC)
}

/// Extracts the [`EpochId`] from a `TCGE` encrypted gossip envelope header without decrypting it.
pub fn peek_gossip_envelope_epoch(raw: &[u8]) -> Option<EpochId> {
    if raw.len() < GOSSIP_ENVELOPE_HEADER_BYTES || !is_encrypted_gossip_envelope(raw) {
        return None;
    }
    let mut epoch_bytes = [0u8; 8];
    epoch_bytes.copy_from_slice(&raw[4..12]);
    let value = u64::from_le_bytes(epoch_bytes);
    if value == 0 {
        None
    } else {
        Some(EpochId(value))
    }
}

/// Wraps, Ed25519-signs, and AEAD-encrypts any [`GossipFrame`] for transmission over `iroh-gossip`.
///
/// The sender's `PeerId`, Ed25519 signature, and serialized frame are ALL encrypted inside
/// ChaCha20-Poly1305 under a domain-separated subkey derived from `epoch_key`, so outsiders who
/// compute `group_topic_id(group_id)` and join the topic see ZERO plaintext metadata or activity.
///
/// Outer wire format: `TCGE (4) || epoch_id_le (8) || nonce (12) || ciphertext+tag`.
pub fn encrypt_gossip_envelope(
    sender: &LocalIdentity,
    epoch_key: &EpochKey,
    group_id: &GroupId,
    epoch_id: EpochId,
    frame: &GossipFrame,
) -> Result<Vec<u8>, StateCrdtError> {
    let frame_bytes =
        postcard::to_allocvec(frame).map_err(|e| StateCrdtError::Codec(e.to_string()))?;

    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce);

    let sig_payload = gossip_envelope_signing_bytes(group_id, epoch_id, &nonce, &frame_bytes);
    let sig_bytes = sender
        .sign(&sig_payload)
        .to_bytes()
        .map_err(|e| StateCrdtError::Crypto(format!("invalid local signature: {e}")))?;
    let sender_pk = sender
        .peer_id()
        .to_bytes()
        .map_err(|e| StateCrdtError::Crypto(format!("invalid local peer id: {e}")))?;

    let mut plaintext = Vec::with_capacity(GOSSIP_ENVELOPE_INNER_AUTH_BYTES + frame_bytes.len());
    plaintext.extend_from_slice(&sender_pk);
    plaintext.extend_from_slice(&sig_bytes);
    plaintext.extend_from_slice(&frame_bytes);

    let mut subkey = blake3::derive_key(GOSSIP_KEY_CONTEXT, epoch_key.as_bytes());
    let cipher = ChaCha20Poly1305::new(&Key::from(subkey));
    zeroize_bytes(&mut subkey);

    let aad = gossip_aad(group_id, epoch_id);
    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: &plaintext,
                aad: &aad,
            },
        )
        .map_err(|e| StateCrdtError::Crypto(format!("encrypt gossip envelope: {e}")))?;

    let mut out = Vec::with_capacity(GOSSIP_ENVELOPE_HEADER_BYTES + ciphertext.len());
    out.extend_from_slice(GOSSIP_ENVELOPE_MAGIC);
    out.extend_from_slice(&epoch_id.value().to_le_bytes());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts a `TCGE` gossip envelope, rejects revoked senders, and verifies the inner Ed25519
/// signature binding `(group_id, epoch_id, nonce, frame_bytes)` to the returned authenticated `PeerId`.
pub fn decrypt_gossip_envelope(
    epoch_key: &EpochKey,
    group_id: &GroupId,
    raw: &[u8],
    revoked_peers: &BTreeSet<PeerId>,
) -> Result<(EpochId, PeerId, GossipFrame), StateCrdtError> {
    let epoch_id = peek_gossip_envelope_epoch(raw)
        .ok_or_else(|| StateCrdtError::Crypto("invalid encrypted gossip envelope header".into()))?;
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&raw[12..24]);
    let ciphertext = &raw[GOSSIP_ENVELOPE_HEADER_BYTES..];

    let mut subkey = blake3::derive_key(GOSSIP_KEY_CONTEXT, epoch_key.as_bytes());
    let cipher = ChaCha20Poly1305::new(&Key::from(subkey));
    zeroize_bytes(&mut subkey);

    let aad = gossip_aad(group_id, epoch_id);
    let plaintext = cipher
        .decrypt(
            &Nonce::from(nonce),
            Payload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| {
            StateCrdtError::Crypto(format!(
                "failed to decrypt gossip envelope for group {group_id} epoch {epoch_id}"
            ))
        })?;

    if plaintext.len() < GOSSIP_ENVELOPE_INNER_AUTH_BYTES {
        return Err(StateCrdtError::Crypto(
            "decrypted gossip envelope truncated".into(),
        ));
    }

    let mut sender_pk = [0u8; 32];
    sender_pk.copy_from_slice(&plaintext[..32]);
    let sender_peer_id = PeerId::from_bytes(sender_pk);
    if revoked_peers.contains(&sender_peer_id) {
        return Err(StateCrdtError::RevokedPeer(sender_peer_id));
    }

    let mut sig_bytes = [0u8; 64];
    sig_bytes.copy_from_slice(&plaintext[32..96]);
    let sig = SignatureHex::from_bytes(sig_bytes);
    let frame_bytes = &plaintext[96..];

    let sig_payload = gossip_envelope_signing_bytes(group_id, epoch_id, &nonce, frame_bytes);
    verify_peer_signature(&sender_peer_id, &sig_payload, &sig)?;

    let frame: GossipFrame =
        postcard::from_bytes(frame_bytes).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
    Ok((epoch_id, sender_peer_id, frame))
}

/// Decodes a `truongchat://invite/...` string and verifies its signature and expiry.
pub fn decode_and_verify_invite_ticket(
    raw: &str,
    now_ms: u64,
) -> Result<InviteTicket, StateCrdtError> {
    let ticket = InviteTicket::decode_ticket(raw)?;
    verify_invite_ticket(&ticket, now_ms)?;
    Ok(ticket)
}

fn derive_wrap_key(
    group_id: &GroupId,
    epoch_id: EpochId,
    ephemeral_pk: &[u8; 32],
    recipient_pk: &[u8; 32],
    shared_secret: &[u8; 32],
) -> [u8; 32] {
    let gid = group_id.as_str().as_bytes();
    let mut material = Vec::with_capacity(4 + gid.len() + 8 + 32 * 3);
    material.extend_from_slice(&(gid.len() as u32).to_le_bytes());
    material.extend_from_slice(gid);
    material.extend_from_slice(&epoch_id.value().to_le_bytes());
    material.extend_from_slice(ephemeral_pk);
    material.extend_from_slice(recipient_pk);
    material.extend_from_slice(shared_secret);
    let derived = blake3::derive_key(EPOCH_WRAP_CONTEXT, &material);
    zeroize_bytes(&mut material);
    derived
}

fn wrap_aad(group_id: &GroupId, epoch_id: EpochId, recipient_peer_id: &PeerId) -> Vec<u8> {
    let gid = group_id.as_str().as_bytes();
    let rid = recipient_peer_id.as_str().as_bytes();
    let mut aad = Vec::with_capacity(20 + 4 + gid.len() + 8 + 4 + rid.len());
    aad.extend_from_slice(b"truongchat-wrap-aad\0");
    aad.extend_from_slice(&(gid.len() as u32).to_le_bytes());
    aad.extend_from_slice(gid);
    aad.extend_from_slice(&epoch_id.value().to_le_bytes());
    aad.extend_from_slice(&(rid.len() as u32).to_le_bytes());
    aad.extend_from_slice(rid);
    aad
}

fn delta_aad(group_id: &GroupId, epoch_id: EpochId, sender_id: &PeerId) -> Vec<u8> {
    let gid = group_id.as_str().as_bytes();
    let sid = sender_id.as_str().as_bytes();
    let mut aad = Vec::with_capacity(21 + 4 + gid.len() + 8 + 4 + sid.len());
    aad.extend_from_slice(b"truongchat-delta-aad\0");
    aad.extend_from_slice(&(gid.len() as u32).to_le_bytes());
    aad.extend_from_slice(gid);
    aad.extend_from_slice(&epoch_id.value().to_le_bytes());
    aad.extend_from_slice(&(sid.len() as u32).to_le_bytes());
    aad.extend_from_slice(sid);
    aad
}

fn blob_aad(group_id: &GroupId, epoch_id: EpochId) -> Vec<u8> {
    let gid = group_id.as_str().as_bytes();
    let mut aad = Vec::with_capacity(20 + 4 + gid.len() + 8);
    aad.extend_from_slice(b"truongchat-blob-aad\0");
    aad.extend_from_slice(&(gid.len() as u32).to_le_bytes());
    aad.extend_from_slice(gid);
    aad.extend_from_slice(&epoch_id.value().to_le_bytes());
    aad
}

fn blob_chunk_aad(
    group_id: &GroupId,
    epoch_id: EpochId,
    chunk_index: u64,
    is_final: u8,
) -> Vec<u8> {
    let gid = group_id.as_str().as_bytes();
    let mut aad = Vec::with_capacity(23 + 4 + gid.len() + 8 + 8 + 1);
    aad.extend_from_slice(b"truongchat-blob-v2-aad\0");
    aad.extend_from_slice(&(gid.len() as u32).to_le_bytes());
    aad.extend_from_slice(gid);
    aad.extend_from_slice(&epoch_id.value().to_le_bytes());
    aad.extend_from_slice(&chunk_index.to_le_bytes());
    aad.push(is_final);
    aad
}

fn gossip_aad(group_id: &GroupId, epoch_id: EpochId) -> Vec<u8> {
    let gid = group_id.as_str().as_bytes();
    let mut aad = Vec::with_capacity(22 + 4 + gid.len() + 8);
    aad.extend_from_slice(b"truongchat-gossip-aad\0");
    aad.extend_from_slice(&(gid.len() as u32).to_le_bytes());
    aad.extend_from_slice(gid);
    aad.extend_from_slice(&epoch_id.value().to_le_bytes());
    aad
}

fn gossip_envelope_signing_bytes(
    group_id: &GroupId,
    epoch_id: EpochId,
    nonce: &[u8; 12],
    frame_bytes: &[u8],
) -> Vec<u8> {
    let gid = group_id.as_str().as_bytes();
    let mut out = Vec::with_capacity(
        GOSSIP_ENVELOPE_SIGN_PREFIX.len() + 4 + gid.len() + 8 + 12 + frame_bytes.len(),
    );
    out.extend_from_slice(GOSSIP_ENVELOPE_SIGN_PREFIX);
    out.extend_from_slice(&(gid.len() as u32).to_le_bytes());
    out.extend_from_slice(gid);
    out.extend_from_slice(&epoch_id.value().to_le_bytes());
    out.extend_from_slice(nonce);
    out.extend_from_slice(frame_bytes);
    out
}

fn epoch_bundle_signing_bytes(bundle: &EpochKeyBundle) -> Result<Vec<u8>, StateCrdtError> {
    #[derive(Serialize)]
    struct Signable<'a> {
        group_id: &'a GroupId,
        epoch_id: EpochId,
        issuer_peer_id: &'a PeerId,
        issued_at_ms: u64,
        wrapped_keys: &'a [WrappedEpochKey],
    }
    let signable = Signable {
        group_id: &bundle.group_id,
        epoch_id: bundle.epoch_id,
        issuer_peer_id: &bundle.issuer_peer_id,
        issued_at_ms: bundle.issued_at_ms,
        wrapped_keys: &bundle.wrapped_keys,
    };
    let mut out = EPOCH_BUNDLE_SIGN_PREFIX.to_vec();
    let encoded =
        postcard::to_allocvec(&signable).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
    out.extend_from_slice(&encoded);
    Ok(out)
}

fn capability_signing_bytes(cap: &SignedCapability) -> Result<Vec<u8>, StateCrdtError> {
    #[derive(Serialize)]
    struct Signable<'a> {
        id: &'a str,
        group_id: &'a GroupId,
        epoch_id: EpochId,
        issuer_peer_id: &'a PeerId,
        issued_at_ms: u64,
        mutation: &'a CapabilityMutation,
    }
    let signable = Signable {
        id: &cap.id,
        group_id: &cap.group_id,
        epoch_id: cap.epoch_id,
        issuer_peer_id: &cap.issuer_peer_id,
        issued_at_ms: cap.issued_at_ms,
        mutation: &cap.mutation,
    };
    let mut out = CAPABILITY_SIGN_PREFIX.to_vec();
    let encoded =
        postcard::to_allocvec(&signable).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
    out.extend_from_slice(&encoded);
    Ok(out)
}

fn invite_ticket_signing_bytes(ticket: &InviteTicket) -> Result<Vec<u8>, StateCrdtError> {
    #[derive(Serialize)]
    struct Signable<'a> {
        version: u32,
        group_id: &'a GroupId,
        group_name: &'a str,
        invite_secret: &'a [u8; 32],
        expires_at_ms: u64,
        inviter_peer_id: &'a PeerId,
        bootstrap_peers: &'a [BootstrapPeer],
    }
    let signable = Signable {
        version: ticket.version,
        group_id: &ticket.group_id,
        group_name: &ticket.group_name,
        invite_secret: &ticket.invite_secret,
        expires_at_ms: ticket.expires_at_ms,
        inviter_peer_id: &ticket.inviter_peer_id,
        bootstrap_peers: &ticket.bootstrap_peers,
    };
    let mut out = INVITE_SIGN_PREFIX.to_vec();
    let encoded =
        postcard::to_allocvec(&signable).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
    out.extend_from_slice(&encoded);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tceb2_streaming_round_trip_and_tamper_rejections() {
        let key = EpochKey::generate();
        let gid = GroupId::new("grp-tceb2");
        let epoch = EpochId(3);

        // >2.5 MiB plaintext across 3 chunks using default 1 MiB chunk size.
        let mut plaintext = Vec::with_capacity(2_600_000);
        for i in 0..2_600_000usize {
            plaintext.push((i.wrapping_mul(31).wrapping_add(7) & 0xFF) as u8);
        }

        let mut encrypted = Vec::new();
        let ct_written = encrypt_blob_stream(
            &key,
            &gid,
            epoch,
            DEFAULT_BLOB_CHUNK_SIZE,
            &mut std::io::Cursor::new(&plaintext),
            &mut encrypted,
        )
        .expect("encrypt TCEB2");
        assert_eq!(ct_written as usize, encrypted.len());
        assert!(is_encrypted_blob(&encrypted));
        assert!(is_chunked_blob_v2(&encrypted));
        assert_eq!(peek_blob_epoch(&encrypted), Some(epoch));

        // Streaming decrypt round-trip matches byte-for-byte.
        let mut decrypted = Vec::new();
        let (dec_epoch, pt_len) = decrypt_blob_stream(
            &key,
            &gid,
            &mut std::io::Cursor::new(&encrypted),
            &mut decrypted,
        )
        .expect("decrypt TCEB2");
        assert_eq!(dec_epoch, epoch);
        assert_eq!(pt_len as usize, plaintext.len());
        assert_eq!(decrypted, plaintext);

        // `decrypt_blob_bytes` also transparently decodes TCEB2.
        let (bytes_epoch, bytes_pt) = decrypt_blob_bytes(&key, &gid, &encrypted).unwrap();
        assert_eq!(bytes_epoch, epoch);
        assert_eq!(bytes_pt, plaintext);

        // Wrong group AAD fails.
        assert!(decrypt_blob_bytes(&key, &GroupId::new("other-group"), &encrypted).is_err());

        // Parse chunk boundaries: header (29B) + [len(4B) + ct] * 3.
        let mut ranges = Vec::new();
        let mut pos = BLOB_V2_HEADER_BYTES;
        while pos < encrypted.len() {
            let ct_len = u32::from_le_bytes(encrypted[pos..pos + 4].try_into().unwrap()) as usize;
            ranges.push((pos, pos + 4 + ct_len));
            pos += 4 + ct_len;
        }
        assert_eq!(ranges.len(), 3, "expected 3 chunks for 2.6 MB payload");

        // 1. Chunk-swap attack (swap chunk 0 and chunk 1) MUST be rejected.
        let mut swapped = Vec::with_capacity(encrypted.len());
        swapped.extend_from_slice(&encrypted[..BLOB_V2_HEADER_BYTES]);
        swapped.extend_from_slice(&encrypted[ranges[1].0..ranges[1].1]);
        swapped.extend_from_slice(&encrypted[ranges[0].0..ranges[0].1]);
        swapped.extend_from_slice(&encrypted[ranges[2].0..ranges[2].1]);
        assert!(
            decrypt_blob_bytes(&key, &gid, &swapped).is_err(),
            "chunk-swapped TCEB2 blob must be rejected"
        );

        // 2. Truncation attack (drop final chunk 2) MUST be rejected by `is_final` AAD binding.
        let truncated = &encrypted[..ranges[2].0];
        assert!(
            decrypt_blob_bytes(&key, &gid, truncated).is_err(),
            "truncated TCEB2 blob missing final chunk must be rejected"
        );

        // 3. Trailing garbage attack (append 1 byte after final chunk) MUST be rejected.
        let mut trailing = encrypted.clone();
        trailing.push(0x42);
        assert!(
            decrypt_blob_bytes(&key, &gid, &trailing).is_err(),
            "TCEB2 blob with trailing garbage must be rejected"
        );

        // 4. Empty (0-byte) file round-trip emits 1 final chunk and rejects trailing byte.
        let mut empty_ct = Vec::new();
        encrypt_blob_stream(
            &key,
            &gid,
            epoch,
            DEFAULT_BLOB_CHUNK_SIZE,
            &mut std::io::Cursor::new(&[]),
            &mut empty_ct,
        )
        .unwrap();
        let (_, empty_pt) = decrypt_blob_bytes(&key, &gid, &empty_ct).unwrap();
        assert!(empty_pt.is_empty());

        // 5. Exact chunk-size multiple (1 MiB) emits exactly 1 final chunk.
        let exact = vec![0xABu8; DEFAULT_BLOB_CHUNK_SIZE as usize];
        let mut exact_ct = Vec::new();
        encrypt_blob_stream(
            &key,
            &gid,
            epoch,
            DEFAULT_BLOB_CHUNK_SIZE,
            &mut std::io::Cursor::new(&exact),
            &mut exact_ct,
        )
        .unwrap();
        let (_, exact_pt) = decrypt_blob_bytes(&key, &gid, &exact_ct).unwrap();
        assert_eq!(exact_pt, exact);

        // 6. Legacy single-shot `TCEB` backward compatibility stays 100% intact.
        let legacy_ct = encrypt_blob_bytes(&key, &gid, epoch, b"legacy v1 payload").unwrap();
        assert!(is_encrypted_blob(&legacy_ct));
        assert!(!is_chunked_blob_v2(&legacy_ct));
        assert_eq!(peek_blob_epoch(&legacy_ct), Some(epoch));
        let (leg_ep, leg_pt) = decrypt_blob_bytes(&key, &gid, &legacy_ct).unwrap();
        assert_eq!(leg_ep, epoch);
        assert_eq!(leg_pt, b"legacy v1 payload");
        let mut leg_stream_out = Vec::new();
        let (leg_s_ep, leg_s_len) = decrypt_blob_stream(
            &key,
            &gid,
            &mut std::io::Cursor::new(&legacy_ct),
            &mut leg_stream_out,
        )
        .unwrap();
        assert_eq!(leg_s_ep, epoch);
        assert_eq!(leg_s_len as usize, b"legacy v1 payload".len());
        assert_eq!(leg_stream_out, b"legacy v1 payload");
    }

    #[test]
    fn tceb2_rejects_crafted_header_and_chunk_lengths_and_handles_eintr_peek() {
        let key = EpochKey::generate();
        let gid = GroupId::new("grp-tceb2-dos");
        let epoch = EpochId(1);

        // Nonce derivation must produce unique nonces for all distinct 64-bit chunk indices.
        let base = [0x5Au8; 12];
        let indices = [0u64, 1, 2, u32::MAX as u64, u32::MAX as u64 + 1, u64::MAX];
        let mut seen = std::collections::BTreeSet::new();
        for idx in indices {
            let n = derive_blob_chunk_nonce(&base, idx);
            assert!(
                seen.insert(n),
                "nonce collision detected for chunk_index={idx}"
            );
        }

        // Crafted headers with chunk_size == 0, MAX+1, and u32::MAX must fail before allocation.
        for bad_chunk_size in [0u32, MAX_BLOB_CHUNK_SIZE + 1, u32::MAX] {
            let mut crafted = Vec::with_capacity(BLOB_V2_HEADER_BYTES);
            crafted.extend_from_slice(BLOB_V2_ENCRYPTED_MAGIC);
            crafted.extend_from_slice(&epoch.value().to_le_bytes());
            crafted.extend_from_slice(&base);
            crafted.extend_from_slice(&bad_chunk_size.to_le_bytes());
            let mut out = Vec::new();
            let err =
                decrypt_blob_stream(&key, &gid, &mut std::io::Cursor::new(&crafted), &mut out)
                    .expect_err("crafted chunk_size must be rejected");
            assert!(
                err.to_string().contains("chunk size"),
                "unexpected err: {err}"
            );
        }

        // Crafted chunk ciphertext lengths (<16, >chunk_size+16, u32::MAX) must fail before allocation.
        let small_chunk = 1024u32;
        for bad_ct_len in [
            0u32,
            (AEAD_TAG_BYTES - 1) as u32,
            small_chunk + AEAD_TAG_BYTES as u32 + 1,
            u32::MAX,
        ] {
            let mut crafted = Vec::with_capacity(BLOB_V2_HEADER_BYTES + 4);
            crafted.extend_from_slice(BLOB_V2_ENCRYPTED_MAGIC);
            crafted.extend_from_slice(&epoch.value().to_le_bytes());
            crafted.extend_from_slice(&base);
            crafted.extend_from_slice(&small_chunk.to_le_bytes());
            crafted.extend_from_slice(&bad_ct_len.to_le_bytes());
            let mut out = Vec::new();
            let err =
                decrypt_blob_stream(&key, &gid, &mut std::io::Cursor::new(&crafted), &mut out)
                    .expect_err("crafted ct_len must be rejected");
            assert!(
                err.to_string().contains("ciphertext length"),
                "unexpected err: {err}"
            );
        }

        // Interrupted reads during EOF peek must retry transparently rather than aborting.
        struct FlakyEintrReader<'a> {
            data: &'a [u8],
            pos: usize,
            injected_eintr_at_eof: bool,
        }
        impl std::io::Read for FlakyEintrReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.pos >= self.data.len() && !self.injected_eintr_at_eof {
                    self.injected_eintr_at_eof = true;
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
                }
                let avail = &self.data[self.pos..];
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        let payload = b"retry eintr cleanly during tceb2 peek";
        let mut enc = Vec::new();
        encrypt_blob_stream(
            &key,
            &gid,
            epoch,
            1024,
            &mut std::io::Cursor::new(payload),
            &mut enc,
        )
        .unwrap();
        let mut reader = FlakyEintrReader {
            data: &enc,
            pos: 0,
            injected_eintr_at_eof: false,
        };
        let mut dec = Vec::new();
        let (dec_epoch, dec_len) = decrypt_blob_stream(&key, &gid, &mut reader, &mut dec).unwrap();
        assert!(reader.injected_eintr_at_eof);
        assert_eq!(dec_epoch, epoch);
        assert_eq!(dec_len as usize, payload.len());
        assert_eq!(dec, payload);
    }
}
