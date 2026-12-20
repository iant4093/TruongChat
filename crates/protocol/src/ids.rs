//! Strongly-typed identifiers and fixed-length cryptographic encodings for TruongChat.

use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

use crate::ProtocolError;

/// Encodes a byte slice as lowercase hexadecimal.
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decodes a fixed-length lowercase or uppercase hex string into `[u8; N]`.
pub fn decode_hex_array<const N: usize>(
    hex: &str,
    label: &'static str,
) -> Result<[u8; N], ProtocolError> {
    if hex.len() != N * 2 {
        return Err(ProtocolError::InvalidHexLength {
            label,
            expected_hex_len: N * 2,
            actual_hex_len: hex.len(),
        });
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = hex_nibble(bytes[i * 2]).ok_or(ProtocolError::InvalidHexChar { label })?;
        let lo = hex_nibble(bytes[i * 2 + 1]).ok_or(ProtocolError::InvalidHexChar { label })?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn generate() -> Self {
                Self(Uuid::now_v7().to_string())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }
    };
}

string_id!(
    /// Unique identifier for a TruongChat group (UUIDv7 string).
    GroupId
);

string_id!(
    /// Unique identifier for a text or voice channel within a group (UUIDv7 string).
    ChannelId
);

string_id!(
    /// Unique identifier for a chat message (UUIDv7 string for monotonic ordering).
    MessageId
);

string_id!(
    /// Unique identifier for one of a user's paired devices (UUIDv7 string).
    DeviceId
);

/// 32-byte Ed25519 public key encoded as 64 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PeerId(pub String);

impl PeerId {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(encode_hex(&bytes))
    }

    pub fn from_hex(hex: impl Into<String>) -> Result<Self, ProtocolError> {
        let s = hex.into().to_ascii_lowercase();
        let _ = decode_hex_array::<32>(&s, "PeerId")?;
        Ok(Self(s))
    }

    pub fn to_bytes(&self) -> Result<[u8; 32], ProtocolError> {
        decode_hex_array::<32>(&self.0, "PeerId")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PeerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 32-byte X25519 public key encoded as 64 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct X25519PublicKey(pub String);

impl X25519PublicKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(encode_hex(&bytes))
    }

    pub fn from_hex(hex: impl Into<String>) -> Result<Self, ProtocolError> {
        let s = hex.into().to_ascii_lowercase();
        let _ = decode_hex_array::<32>(&s, "X25519PublicKey")?;
        Ok(Self(s))
    }

    pub fn to_bytes(&self) -> Result<[u8; 32], ProtocolError> {
        decode_hex_array::<32>(&self.0, "X25519PublicKey")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for X25519PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 64-byte Ed25519 signature encoded as 128 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SignatureHex(pub String);

impl SignatureHex {
    pub fn from_bytes(bytes: [u8; 64]) -> Self {
        Self(encode_hex(&bytes))
    }

    pub fn from_hex(hex: impl Into<String>) -> Result<Self, ProtocolError> {
        let s = hex.into().to_ascii_lowercase();
        let _ = decode_hex_array::<64>(&s, "SignatureHex")?;
        Ok(Self(s))
    }

    pub fn to_bytes(&self) -> Result<[u8; 64], ProtocolError> {
        decode_hex_array::<64>(&self.0, "SignatureHex")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SignatureHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// 32-byte BLAKE3 content hash encoded as 64 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BlobHash(pub String);

impl BlobHash {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(encode_hex(&bytes))
    }

    pub fn from_hex(hex: impl Into<String>) -> Result<Self, ProtocolError> {
        let s = hex.into().to_ascii_lowercase();
        let _ = decode_hex_array::<32>(&s, "BlobHash")?;
        Ok(Self(s))
    }

    pub fn to_bytes(&self) -> Result<[u8; 32], ProtocolError> {
        decode_hex_array::<32>(&self.0, "BlobHash")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BlobHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Monotonically increasing group encryption epoch counter.
/// Rotated immediately whenever a member is kicked/revoked.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct EpochId(pub u64);

impl EpochId {
    pub const INITIAL: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    pub fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for EpochId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Identifies a monthly Loro CRDT shard for a specific channel (`YYYY-MM`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ShardKey {
    pub group_id: GroupId,
    pub channel_id: ChannelId,
    /// Monthly shard suffix formatted as `YYYY-MM` (UTC), e.g. `"2026-12"`.
    pub year_month: String,
}

impl ShardKey {
    pub fn new(
        group_id: GroupId,
        channel_id: ChannelId,
        year_month: impl Into<String>,
    ) -> Result<Self, ProtocolError> {
        let ym = year_month.into();
        validate_year_month(&ym)?;
        Ok(Self {
            group_id,
            channel_id,
            year_month: ym,
        })
    }

    /// Stable filename stem for on-disk Loro snapshots and archives.
    pub fn storage_key(&self) -> String {
        format!("{}_{}_{}", self.group_id, self.channel_id, self.year_month)
    }
}

/// Validates that `year_month` matches `YYYY-MM` with month in `01..=12`.
pub fn validate_year_month(year_month: &str) -> Result<(), ProtocolError> {
    let bytes = year_month.as_bytes();
    if bytes.len() != 7 || bytes[4] != b'-' {
        return Err(ProtocolError::InvalidYearMonth(year_month.to_owned()));
    }
    let year_ok = bytes[0..4].iter().all(u8::is_ascii_digit);
    let month_ok = bytes[5..7].iter().all(u8::is_ascii_digit);
    if !year_ok || !month_ok {
        return Err(ProtocolError::InvalidYearMonth(year_month.to_owned()));
    }
    let month: u8 = year_month[5..7]
        .parse()
        .map_err(|_| ProtocolError::InvalidYearMonth(year_month.to_owned()))?;
    if !(1..=12).contains(&month) {
        return Err(ProtocolError::InvalidYearMonth(year_month.to_owned()));
    }
    Ok(())
}
