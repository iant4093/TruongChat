//! Pairwise group epoch key wrapping (ephemeral X25519 + BLAKE3 KDF + ChaCha20-Poly1305),
//! AEAD delta encryption bound to `(group_id, epoch_id)`, signed capabilities, and multi-peer
//! signed invite tickets.

use std::collections::BTreeSet;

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
const EPOCH_BUNDLE_SIGN_PREFIX: &[u8] = b"truongchat-epoch-bundle-v1\0";
const CAPABILITY_SIGN_PREFIX: &[u8] = b"truongchat-capability-v1\0";
const INVITE_SIGN_PREFIX: &[u8] = b"truongchat-invite-ticket-v1\0";

/// 256-bit symmetric group epoch key used to encrypt CRDT deltas for one epoch.
#[derive(Clone, PartialEq, Eq)]
pub struct EpochKey([u8; 32]);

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

    let wrap_key = derive_wrap_key(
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

    let my_pk_bytes = expected_pk.to_bytes()?;
    let wrap_key = derive_wrap_key(
        &bundle.group_id,
        bundle.epoch_id,
        eph_pk.as_bytes(),
        &my_pk_bytes,
        shared_secret.as_bytes(),
    );

    let aad = wrap_aad(&bundle.group_id, bundle.epoch_id, &my_peer_id);
    let cipher = ChaCha20Poly1305::new(&Key::from(wrap_key));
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
    let payload = invite_ticket_signing_bytes(ticket)?;
    verify_peer_signature(&ticket.inviter_peer_id, &payload, &ticket.admin_sig)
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
    let mut material = Vec::with_capacity(group_id.as_str().len() + 8 + 32 * 3);
    material.extend_from_slice(group_id.as_str().as_bytes());
    material.extend_from_slice(&epoch_id.value().to_le_bytes());
    material.extend_from_slice(ephemeral_pk);
    material.extend_from_slice(recipient_pk);
    material.extend_from_slice(shared_secret);
    blake3::derive_key(EPOCH_WRAP_CONTEXT, &material)
}

fn wrap_aad(group_id: &GroupId, epoch_id: EpochId, recipient_peer_id: &PeerId) -> Vec<u8> {
    let mut aad = Vec::with_capacity(group_id.as_str().len() + 8 + 64 + 16);
    aad.extend_from_slice(b"truongchat-wrap-aad\0");
    aad.extend_from_slice(group_id.as_str().as_bytes());
    aad.extend_from_slice(&epoch_id.value().to_le_bytes());
    aad.extend_from_slice(recipient_peer_id.as_str().as_bytes());
    aad
}

fn delta_aad(group_id: &GroupId, epoch_id: EpochId, sender_id: &PeerId) -> Vec<u8> {
    let mut aad = Vec::with_capacity(group_id.as_str().len() + 8 + 64 + 16);
    aad.extend_from_slice(b"truongchat-delta-aad\0");
    aad.extend_from_slice(group_id.as_str().as_bytes());
    aad.extend_from_slice(&epoch_id.value().to_le_bytes());
    aad.extend_from_slice(sender_id.as_str().as_bytes());
    aad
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
