//! Local encryption-at-rest (`StorageKey` with `TCAT` + ChaCha20-Poly1305) and
//! Argon2id passcode-protected [`AppVault`] with OS keychain integration and
//! progressive brute-force rate limiting.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chacha20poly1305::aead::{Aead, AeadInOut, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use truongchat_protocol::AppLockStatus;

use crate::StateCrdtError;
use crate::crypto::zeroize_bytes;
use crate::db::{DB_FILENAME, SavedData, inspect_saved_data};
use crate::identity::{
    DEFAULT_ARGON2_M_COST_KIB, DEFAULT_ARGON2_P_COST, DEFAULT_ARGON2_T_COST, SecretStore,
    derive_recovery_key,
};
use crate::now_ms;

/// OS keychain service name storing the transparent at-rest `StorageKey` when passcode lock is OFF.
pub const STORAGE_KEY_SERVICE: &str = "truongchat-storage-key";
/// Default account name under [`STORAGE_KEY_SERVICE`].
pub const DEFAULT_STORAGE_KEY_ACCOUNT: &str = "default";
/// Filename of the persisted vault metadata inside `<data_dir>`.
pub const VAULT_FILENAME: &str = "vault.json";

/// 4-byte binary magic prefix marking a `TCAT` AEAD-encrypted at-rest payload.
pub const AT_REST_MAGIC: &[u8; 4] = b"TCAT";
/// Fixed header length for binary `TCAT` payloads: `magic (4) + nonce (12)`.
pub const AT_REST_HEADER_BYTES: usize = 4 + 12;
/// Poly1305 authentication tag length in bytes.
const AEAD_TAG_BYTES: usize = 16;
/// Prefix marking a base64-encoded `TCAT` ciphertext stored inside a SQLite `TEXT` column.
pub const AT_REST_TEXT_PREFIX: &str = "TCAT1:";

/// Minimum allowed passcode length (Unicode scalar count).
pub const MIN_PASSCODE_LEN: usize = 4;
/// Maximum allowed idle auto-lock timeout in minutes (`24h`).
pub const MAX_AUTO_LOCK_MINUTES: u32 = 1440;

const VAULT_FILE_VERSION: u32 = 1;
const VAULT_WRAP_AAD: &[u8] = b"truongchat-app-vault-v1\0";
const ARGON2_SALT_LEN: usize = 16;

/// 256-bit symmetric key protecting all local SQLite columns and Loro CRDT shard files at rest.
///
/// Key material is scrubbed via volatile writes on `Drop` and redacted from `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct StorageKey([u8; 32]);

impl Drop for StorageKey {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.0);
    }
}

impl std::fmt::Debug for StorageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StorageKey([REDACTED])")
    }
}

impl StorageKey {
    /// Generates a brand-new random 256-bit storage key from the OS CSPRNG.
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        Self(bytes)
    }

    /// Wraps an existing 32-byte key.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Raw 32-byte key reference.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Returns `true` if `data` starts with the `TCAT` header and is long enough to contain a tag.
    pub fn is_encrypted_at_rest(data: &[u8]) -> bool {
        data.len() >= AT_REST_HEADER_BYTES + AEAD_TAG_BYTES && data.starts_with(AT_REST_MAGIC)
    }

    /// Returns `true` if `stored` uses the `TCAT1:` base64 text-column envelope.
    pub fn is_encrypted_text(stored: &str) -> bool {
        stored.starts_with(AT_REST_TEXT_PREFIX)
    }

    /// Encrypts `plaintext` into `TCAT (4B) || nonce (12B) || ChaCha20-Poly1305 ciphertext`.
    pub fn encrypt_at_rest(
        &self,
        domain_aad: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, StateCrdtError> {
        let mut nonce = [0u8; 12];
        rand::rng().fill_bytes(&mut nonce);
        let cipher = ChaCha20Poly1305::new(&Key::from(self.0));
        let ciphertext = cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: domain_aad,
                },
            )
            .map_err(|e| StateCrdtError::Crypto(format!("encrypt at rest failed: {e}")))?;

        let mut out = Vec::with_capacity(AT_REST_HEADER_BYTES + ciphertext.len());
        out.extend_from_slice(AT_REST_MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Verifies and decrypts a `TCAT` envelope bound to `domain_aad`.
    pub fn decrypt_at_rest(
        &self,
        domain_aad: &[u8],
        data: &[u8],
    ) -> Result<Vec<u8>, StateCrdtError> {
        if !Self::is_encrypted_at_rest(data) {
            return Err(StateCrdtError::Crypto(
                "invalid or truncated TCAT encrypted-at-rest payload".into(),
            ));
        }
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&data[AT_REST_MAGIC.len()..AT_REST_HEADER_BYTES]);
        let ciphertext = &data[AT_REST_HEADER_BYTES..];

        let cipher = ChaCha20Poly1305::new(&Key::from(self.0));
        cipher
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad: domain_aad,
                },
            )
            .map_err(|_| {
                StateCrdtError::Crypto(
                    "failed to decrypt local data (wrong key or corrupted file)".into(),
                )
            })
    }

    /// Encrypts a UTF-8 string into `"TCAT1:" + standard_base64(TCAT envelope)` for SQLite `TEXT`.
    pub fn encrypt_text_at_rest(
        &self,
        domain_aad: &[u8],
        plaintext: &str,
    ) -> Result<String, StateCrdtError> {
        let raw = self.encrypt_at_rest(domain_aad, plaintext.as_bytes())?;
        Ok(format!("{AT_REST_TEXT_PREFIX}{}", BASE64_STD.encode(raw)))
    }

    /// Decrypts a `"TCAT1:"`-prefixed SQLite `TEXT` value back into UTF-8 plaintext.
    pub fn decrypt_text_at_rest(
        &self,
        domain_aad: &[u8],
        stored: &str,
    ) -> Result<String, StateCrdtError> {
        let b64 = stored.strip_prefix(AT_REST_TEXT_PREFIX).ok_or_else(|| {
            StateCrdtError::Crypto("expected TCAT1: prefix on encrypted text column".into())
        })?;
        let raw = BASE64_STD
            .decode(b64)
            .map_err(|e| StateCrdtError::Crypto(format!("invalid base64 in TCAT1 column: {e}")))?;
        let plaintext = self.decrypt_at_rest(domain_aad, &raw)?;
        String::from_utf8(plaintext)
            .map_err(|e| StateCrdtError::Crypto(format!("decrypted column is invalid UTF-8: {e}")))
    }

    /// Encrypts an optional UTF-8 string column, preserving `None` as SQL `NULL`.
    pub fn encrypt_opt_text_at_rest(
        &self,
        domain_aad: &[u8],
        value: Option<&str>,
    ) -> Result<Option<String>, StateCrdtError> {
        value
            .map(|v| self.encrypt_text_at_rest(domain_aad, v))
            .transpose()
    }

    /// Creates a reusable zero-allocation text decryptor that amortizes ChaCha20-Poly1305 key
    /// schedule setup across bulk unlock / `:memory:` FTS5 rebuild loops and zeroizes its scratch
    /// buffer on drop.
    #[must_use]
    pub fn new_text_decryptor(&self) -> StorageTextDecryptor {
        StorageTextDecryptor {
            cipher: ChaCha20Poly1305::new(&Key::from(self.0)),
            buf: Vec::with_capacity(512),
        }
    }

    /// Decrypts an optional UTF-8 string column, preserving `None` as SQL `NULL`.
    pub fn decrypt_opt_text_at_rest(
        &self,
        domain_aad: &[u8],
        stored: Option<String>,
    ) -> Result<Option<String>, StateCrdtError> {
        stored
            .map(|s| self.decrypt_text_at_rest(domain_aad, &s))
            .transpose()
    }
}

/// Reusable bulk decryptor for `"TCAT1:"` columns with zero per-row heap allocations and
/// automatic scratch buffer zeroization on drop.
pub struct StorageTextDecryptor {
    cipher: ChaCha20Poly1305,
    buf: Vec<u8>,
}

impl StorageTextDecryptor {
    /// Decrypts `stored` in place using `domain_aad`, returning a `&str` borrowed from the
    /// reusable internal scratch buffer.
    pub fn decrypt_str<'a>(
        &'a mut self,
        domain_aad: &[u8],
        stored: &str,
    ) -> Result<&'a str, StateCrdtError> {
        let b64 = stored.strip_prefix(AT_REST_TEXT_PREFIX).ok_or_else(|| {
            StateCrdtError::Crypto("expected TCAT1: prefix on encrypted text column".into())
        })?;
        self.buf.clear();
        BASE64_STD
            .decode_vec(b64, &mut self.buf)
            .map_err(|e| StateCrdtError::Crypto(format!("invalid base64 in TCAT1 column: {e}")))?;
        if !StorageKey::is_encrypted_at_rest(&self.buf)
            || self.buf.len() < AT_REST_HEADER_BYTES + 16
        {
            return Err(StateCrdtError::Crypto(
                "invalid or truncated TCAT encrypted-at-rest payload".into(),
            ));
        }
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes.copy_from_slice(&self.buf[AT_REST_MAGIC.len()..AT_REST_HEADER_BYTES]);
        let tag_start = self.buf.len() - 16;
        let mut tag_bytes = [0u8; 16];
        tag_bytes.copy_from_slice(&self.buf[tag_start..]);
        let ct = &mut self.buf[AT_REST_HEADER_BYTES..tag_start];
        if self
            .cipher
            .decrypt_inout_detached(
                &Nonce::from(nonce_bytes),
                domain_aad,
                ct.into(),
                &Tag::from(tag_bytes),
            )
            .is_err()
        {
            zeroize_bytes(&mut self.buf);
            self.buf.clear();
            return Err(StateCrdtError::Crypto(
                "failed to decrypt local data (wrong key or corrupted file)".into(),
            ));
        }
        std::str::from_utf8(&self.buf[AT_REST_HEADER_BYTES..tag_start])
            .map_err(|e| StateCrdtError::Crypto(format!("decrypted column is invalid UTF-8: {e}")))
    }
}

impl Drop for StorageTextDecryptor {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.buf);
    }
}

/// Configurable Argon2id KDF cost parameters for [`AppVault`] key wrapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultKdfParams {
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for VaultKdfParams {
    fn default() -> Self {
        Self {
            m_cost_kib: DEFAULT_ARGON2_M_COST_KIB,
            t_cost: DEFAULT_ARGON2_T_COST,
            p_cost: DEFAULT_ARGON2_P_COST,
        }
    }
}

impl VaultKdfParams {
    /// Fast, spec-valid Argon2id parameters strictly for unit and integration tests.
    pub const fn for_tests() -> Self {
        Self {
            m_cost_kib: 1024,
            t_cost: 1,
            p_cost: 1,
        }
    }
}

/// Maximum brute-force cooldown duration (60 seconds). Also caps backward clock-skew lockouts.
pub const MAX_COOLDOWN_MS: u64 = 60_000;

/// Progressive brute-force cooldown after consecutive failed passcode attempts.
///
/// - 0..=2 failures: `0 ms`
/// - 3: `1 s`, 4: `2 s`, 5: `4 s`, 6: `8 s`, 7: `15 s`, 8: `30 s`, 9+: `60 s` (cap)
pub const fn brute_force_cooldown_ms(failed_attempts: u32) -> u64 {
    match failed_attempts {
        0..=2 => 0,
        3 => 1_000,
        4 => 2_000,
        5 => 4_000,
        6 => 8_000,
        7 => 15_000,
        8 => 30_000,
        _ => MAX_COOLDOWN_MS,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WrappedStorageKey {
    kdf_salt: Vec<u8>,
    kdf_m_cost_kib: u32,
    kdf_t_cost: u32,
    kdf_p_cost: u32,
    nonce: [u8; 12],
    ciphertext: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VaultFile {
    version: u32,
    passcode_enabled: bool,
    auto_lock_minutes: u32,
    failed_attempts: u32,
    #[serde(default)]
    cooldown_until_ms: Option<u64>,
    #[serde(default)]
    wrapped_key: Option<WrappedStorageKey>,
}

impl Default for VaultFile {
    fn default() -> Self {
        Self {
            version: VAULT_FILE_VERSION,
            passcode_enabled: false,
            auto_lock_minutes: 0,
            failed_attempts: 0,
            cooldown_until_ms: None,
            wrapped_key: None,
        }
    }
}

/// Atomic `<data_dir>/vault.json` manager governing transparent and passcode-locked
/// [`StorageKey`] modes with Argon2id key wrapping and persisted brute-force rate limits.
#[derive(Debug, Clone)]
pub struct AppVault {
    path: PathBuf,
    account: String,
    kdf_params: VaultKdfParams,
    file: VaultFile,
}

impl AppVault {
    /// Opens (or initializes in-memory defaults for) `<data_dir>/vault.json` using OWASP-strong
    /// default Argon2id parameters (`64 MiB`, `t=3`, `p=1`).
    pub fn open(data_dir: &Path, account: impl Into<String>) -> Result<Self, StateCrdtError> {
        Self::open_with_kdf(data_dir, account, VaultKdfParams::default())
    }

    /// Opens `<data_dir>/vault.json` with explicit Argon2id parameters (useful for fast tests).
    pub fn open_with_kdf(
        data_dir: &Path,
        account: impl Into<String>,
        kdf_params: VaultKdfParams,
    ) -> Result<Self, StateCrdtError> {
        let path = data_dir.join(VAULT_FILENAME);
        let file = if path.exists() {
            let raw = fs::read_to_string(&path)?;
            let parsed: VaultFile = serde_json::from_str(&raw)
                .map_err(|e| StateCrdtError::Codec(format!("corrupt vault.json: {e}")))?;
            if parsed.version != VAULT_FILE_VERSION {
                return Err(StateCrdtError::InvalidArgument(format!(
                    "Unsupported vault version {}",
                    parsed.version
                )));
            }
            parsed
        } else {
            VaultFile::default()
        };
        Ok(Self {
            path,
            account: account.into(),
            kdf_params,
            file,
        })
    }

    /// Path to `vault.json`.
    pub fn vault_path(&self) -> &Path {
        &self.path
    }

    /// Secret-store account key under [`STORAGE_KEY_SERVICE`].
    pub fn account(&self) -> &str {
        &self.account
    }

    /// Whether passcode lock is currently enabled.
    pub fn is_passcode_enabled(&self) -> bool {
        self.file.passcode_enabled
    }

    /// Configured idle auto-lock timeout in minutes (`0` disables idle auto-lock).
    pub fn auto_lock_minutes(&self) -> u32 {
        self.file.auto_lock_minutes
    }

    /// Current lock status snapshot using wall-clock time.
    pub fn status(&self, locked: bool) -> AppLockStatus {
        self.status_at(locked, now_ms())
    }

    /// Current lock status snapshot evaluated at explicit `now` epoch milliseconds.
    pub fn status_at(&self, locked: bool, now: u64) -> AppLockStatus {
        let retry_after_ms = self
            .file
            .cooldown_until_ms
            .map(|until| until.saturating_sub(now).min(MAX_COOLDOWN_MS))
            .unwrap_or(0);
        AppLockStatus {
            enabled: self.file.passcode_enabled,
            locked: self.file.passcode_enabled && locked,
            auto_lock_minutes: self.file.auto_lock_minutes,
            failed_attempts: self.file.failed_attempts,
            retry_after_ms,
            storage_encrypted_at_rest: true,
        }
    }

    /// Loads or creates the random 256-bit [`StorageKey`] for transparent mode (passcode OFF).
    ///
    /// Fails closed if passcode lock is ON so callers can never bypass the passcode by reading
    /// any stale secret-store entry.
    pub fn load_or_init_transparent(
        &mut self,
        secret_store: &dyn SecretStore,
    ) -> Result<StorageKey, StateCrdtError> {
        if self.file.passcode_enabled {
            return Err(StateCrdtError::Unauthorized(
                "App is locked. Enter your passcode to unlock.".into(),
            ));
        }

        if let Some(raw) = secret_store.get(STORAGE_KEY_SERVICE, &self.account)? {
            let bytes: [u8; 32] = raw.try_into().map_err(|_| {
                StateCrdtError::SecretStore("stored storage key has invalid length".into())
            })?;
            if !self.path.exists() {
                self.persist()?;
            }
            return Ok(StorageKey::from_bytes(bytes));
        }

        // A new key can't open chats saved with another one, and storing it would hide the loss.
        let db = self.path.with_file_name(DB_FILENAME);
        if inspect_saved_data(&db, None)? == SavedData::NeedsOtherKey {
            return Err(StateCrdtError::NotFound(
                "the key that opens the saved chats".into(),
            ));
        }

        let key = StorageKey::generate();
        secret_store.set(STORAGE_KEY_SERVICE, &self.account, key.as_bytes())?;
        self.persist()?;
        Ok(key)
    }

    /// Enables passcode lock using the existing [`StorageKey`] currently stored in `secret_store`,
    /// writes the Argon2id-wrapped `vault.json` atomically (`0600`), and deletes the raw key from
    /// `secret_store`.
    pub fn enable_passcode(
        &mut self,
        passcode: &str,
        auto_lock_minutes: u32,
        secret_store: &dyn SecretStore,
    ) -> Result<(), StateCrdtError> {
        if self.file.passcode_enabled {
            return Err(StateCrdtError::InvalidArgument(
                "Passcode is already enabled. Change it instead.".into(),
            ));
        }
        validate_passcode(passcode)?;
        validate_auto_lock_minutes(auto_lock_minutes)?;

        let raw = secret_store
            .get(STORAGE_KEY_SERVICE, &self.account)?
            .ok_or_else(|| {
                StateCrdtError::NotFound("storage key not found in secret store".into())
            })?;
        let bytes: [u8; 32] = raw.try_into().map_err(|_| {
            StateCrdtError::SecretStore("stored storage key has invalid length".into())
        })?;
        let storage_key = StorageKey::from_bytes(bytes);
        self.enable_passcode_with_key(&storage_key, passcode, auto_lock_minutes, secret_store)
    }

    /// Enables passcode lock by wrapping the supplied `storage_key` with Argon2id + AEAD,
    /// atomically persisting `vault.json` (`0600`), and deleting the key from `secret_store`.
    pub fn enable_passcode_with_key(
        &mut self,
        storage_key: &StorageKey,
        passcode: &str,
        auto_lock_minutes: u32,
        secret_store: &dyn SecretStore,
    ) -> Result<(), StateCrdtError> {
        if self.file.passcode_enabled {
            return Err(StateCrdtError::InvalidArgument(
                "Passcode is already enabled. Change it instead.".into(),
            ));
        }
        validate_passcode(passcode)?;
        validate_auto_lock_minutes(auto_lock_minutes)?;

        let wrapped = wrap_storage_key(storage_key, passcode, self.kdf_params)?;
        self.file = VaultFile {
            version: VAULT_FILE_VERSION,
            passcode_enabled: true,
            auto_lock_minutes,
            failed_attempts: 0,
            cooldown_until_ms: None,
            wrapped_key: Some(wrapped),
        };
        // Persist the wrapped vault BEFORE deleting from the OS keychain so a crash never loses the key.
        self.persist()?;
        secret_store.delete(STORAGE_KEY_SERVICE, &self.account)?;
        Ok(())
    }

    /// Verifies `passcode` (enforcing progressive brute-force cooldown) and unwraps [`StorageKey`].
    pub fn unlock(&mut self, passcode: &str) -> Result<StorageKey, StateCrdtError> {
        self.unlock_at(passcode, now_ms())
    }

    /// Same as [`Self::unlock`] evaluated at an explicit `now` timestamp (for deterministic tests).
    pub fn unlock_at(&mut self, passcode: &str, now: u64) -> Result<StorageKey, StateCrdtError> {
        if !self.file.passcode_enabled {
            return Err(StateCrdtError::InvalidArgument(
                "Passcode lock is not enabled.".into(),
            ));
        }
        self.clamp_backward_clock_cooldown(now)?;
        self.check_cooldown(now)?;

        let wrapped =
            self.file.wrapped_key.clone().ok_or_else(|| {
                StateCrdtError::Crypto("vault is missing wrapped storage key".into())
            })?;

        match unwrap_storage_key(&wrapped, passcode) {
            Ok(key) => {
                self.file.failed_attempts = 0;
                self.file.cooldown_until_ms = None;
                self.persist()?;
                Ok(key)
            }
            Err(_) => {
                self.file.failed_attempts = self.file.failed_attempts.saturating_add(1);
                let cooldown = brute_force_cooldown_ms(self.file.failed_attempts);
                self.file.cooldown_until_ms = if cooldown > 0 {
                    Some(now.saturating_add(cooldown))
                } else {
                    None
                };
                self.persist()?;
                if cooldown > 0 {
                    let secs = cooldown.div_ceil(1_000);
                    Err(StateCrdtError::Unauthorized(format!(
                        "Incorrect passcode. Too many failed attempts; try again in {secs} seconds."
                    )))
                } else {
                    Err(StateCrdtError::Unauthorized("Incorrect passcode.".into()))
                }
            }
        }
    }

    /// Re-wraps the exact same [`StorageKey`] under `new_passcode` without re-encrypting data.
    pub fn change_passcode(
        &mut self,
        current_passcode: &str,
        new_passcode: &str,
    ) -> Result<(), StateCrdtError> {
        self.change_passcode_at(current_passcode, new_passcode, now_ms())
    }

    /// Same as [`Self::change_passcode`] evaluated at an explicit `now` timestamp.
    pub fn change_passcode_at(
        &mut self,
        current_passcode: &str,
        new_passcode: &str,
        now: u64,
    ) -> Result<(), StateCrdtError> {
        if !self.file.passcode_enabled {
            return Err(StateCrdtError::InvalidArgument(
                "Passcode lock is not enabled.".into(),
            ));
        }
        self.clamp_backward_clock_cooldown(now)?;
        self.check_cooldown(now)?;
        validate_passcode(new_passcode)?;

        let storage_key = self.unlock_at(current_passcode, now)?;
        let wrapped = wrap_storage_key(&storage_key, new_passcode, self.kdf_params)?;
        self.file.wrapped_key = Some(wrapped);
        self.file.failed_attempts = 0;
        self.file.cooldown_until_ms = None;
        self.persist()
    }

    /// Verifies `current_passcode`, restores the [`StorageKey`] to `secret_store`, and switches
    /// the vault back to transparent at-rest encryption mode.
    pub fn disable_passcode(
        &mut self,
        current_passcode: &str,
        secret_store: &dyn SecretStore,
    ) -> Result<(), StateCrdtError> {
        self.disable_passcode_at(current_passcode, secret_store, now_ms())
    }

    /// Same as [`Self::disable_passcode`] evaluated at an explicit `now` timestamp.
    pub fn disable_passcode_at(
        &mut self,
        current_passcode: &str,
        secret_store: &dyn SecretStore,
        now: u64,
    ) -> Result<(), StateCrdtError> {
        if !self.file.passcode_enabled {
            return Err(StateCrdtError::InvalidArgument(
                "Passcode lock is not enabled.".into(),
            ));
        }
        let storage_key = self.unlock_at(current_passcode, now)?;
        // Store back into the OS keychain BEFORE clearing wrapped_key on disk.
        secret_store.set(STORAGE_KEY_SERVICE, &self.account, storage_key.as_bytes())?;
        self.file.passcode_enabled = false;
        self.file.wrapped_key = None;
        self.file.failed_attempts = 0;
        self.file.cooldown_until_ms = None;
        self.persist()
    }

    /// Updates the idle auto-lock timeout (`0..=1440` minutes; `0` disables auto-lock).
    pub fn set_auto_lock_minutes(&mut self, minutes: u32) -> Result<(), StateCrdtError> {
        validate_auto_lock_minutes(minutes)?;
        self.file.auto_lock_minutes = minutes;
        self.persist()
    }

    fn clamp_backward_clock_cooldown(&mut self, now: u64) -> Result<(), StateCrdtError> {
        if let Some(until) = self.file.cooldown_until_ms {
            let max_until = now.saturating_add(MAX_COOLDOWN_MS);
            if until > max_until {
                self.file.cooldown_until_ms = Some(max_until);
                self.persist()?;
            }
        }
        Ok(())
    }

    fn check_cooldown(&self, now: u64) -> Result<(), StateCrdtError> {
        if let Some(until) = self.file.cooldown_until_ms
            && now < until
        {
            let remaining_ms = until.saturating_sub(now).min(MAX_COOLDOWN_MS);
            let secs = remaining_ms.div_ceil(1_000);
            return Err(StateCrdtError::Unauthorized(format!(
                "Too many failed attempts. Try again in {secs} seconds."
            )));
        }
        Ok(())
    }

    fn persist(&self) -> Result<(), StateCrdtError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let bytes = serde_json::to_vec_pretty(&self.file)
            .map_err(|e| StateCrdtError::Codec(format!("encode vault.json: {e}")))?;
        atomic_write_private(&self.path, &bytes)
    }
}

fn validate_passcode(passcode: &str) -> Result<(), StateCrdtError> {
    if passcode.trim().is_empty() || passcode.chars().count() < MIN_PASSCODE_LEN {
        return Err(StateCrdtError::InvalidArgument(
            "Passcode must be at least 4 characters.".into(),
        ));
    }
    Ok(())
}

fn validate_auto_lock_minutes(minutes: u32) -> Result<(), StateCrdtError> {
    if minutes > MAX_AUTO_LOCK_MINUTES {
        return Err(StateCrdtError::InvalidArgument(format!(
            "Auto-lock timeout must be between 0 and {MAX_AUTO_LOCK_MINUTES} minutes."
        )));
    }
    Ok(())
}

fn wrap_storage_key(
    storage_key: &StorageKey,
    passcode: &str,
    kdf_params: VaultKdfParams,
) -> Result<WrappedStorageKey, StateCrdtError> {
    let mut kdf_salt = vec![0u8; ARGON2_SALT_LEN];
    let mut nonce = [0u8; 12];
    rand::rng().fill_bytes(&mut kdf_salt);
    rand::rng().fill_bytes(&mut nonce);

    let mut derived = derive_recovery_key(
        passcode,
        &kdf_salt,
        kdf_params.m_cost_kib,
        kdf_params.t_cost,
        kdf_params.p_cost,
    )?;
    let cipher = ChaCha20Poly1305::new(&Key::from(derived));
    zeroize_bytes(&mut derived);

    let ciphertext = cipher
        .encrypt(
            &Nonce::from(nonce),
            Payload {
                msg: storage_key.as_bytes(),
                aad: VAULT_WRAP_AAD,
            },
        )
        .map_err(|e| StateCrdtError::Crypto(format!("wrap storage key: {e}")))?;

    Ok(WrappedStorageKey {
        kdf_salt,
        kdf_m_cost_kib: kdf_params.m_cost_kib,
        kdf_t_cost: kdf_params.t_cost,
        kdf_p_cost: kdf_params.p_cost,
        nonce,
        ciphertext,
    })
}

fn unwrap_storage_key(
    wrapped: &WrappedStorageKey,
    passcode: &str,
) -> Result<StorageKey, StateCrdtError> {
    let mut derived = derive_recovery_key(
        passcode,
        &wrapped.kdf_salt,
        wrapped.kdf_m_cost_kib,
        wrapped.kdf_t_cost,
        wrapped.kdf_p_cost,
    )?;
    let cipher = ChaCha20Poly1305::new(&Key::from(derived));
    zeroize_bytes(&mut derived);

    let mut plaintext = cipher
        .decrypt(
            &Nonce::from(wrapped.nonce),
            Payload {
                msg: &wrapped.ciphertext,
                aad: VAULT_WRAP_AAD,
            },
        )
        .map_err(|_| StateCrdtError::Crypto("invalid passcode".into()))?;

    let key_bytes: [u8; 32] = plaintext.as_slice().try_into().map_err(|_| {
        zeroize_bytes(&mut plaintext);
        StateCrdtError::Crypto("unwrapped storage key has invalid length".into())
    })?;
    zeroize_bytes(&mut plaintext);
    Ok(StorageKey::from_bytes(key_bytes))
}

/// Atomically writes `bytes` to `path` with owner-only (`0600`) permissions on Unix.
pub(crate) fn atomic_write_private(path: &Path, bytes: &[u8]) -> Result<(), StateCrdtError> {
    let tmp_name = format!(
        "{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = replace_file_atomic(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

fn replace_file_atomic(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(tmp, dest)
    }
    #[cfg(windows)]
    {
        let mut last_err = None;
        for attempt in 0..5 {
            match fs::rename(tmp, dest) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = fs::remove_file(dest);
                    match fs::rename(tmp, dest) {
                        Ok(()) => return Ok(()),
                        Err(retry_err) => last_err = Some(retry_err),
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied && attempt < 4 => {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt as u64 + 1)));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::other("failed to replace file atomically on Windows")
        }))
    }
}

/// Sets owner-only (`0600`) permissions on an existing file on Unix (best-effort).
pub(crate) fn restrict_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}
