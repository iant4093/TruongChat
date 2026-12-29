//! Persistent Ed25519/X25519 node identity, injectable OS secret storage,
//! Argon2id + ChaCha20-Poly1305 recovery bundles, and multi-device authorization helpers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use parking_lot::Mutex;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use truongchat_protocol::{
    DeviceId, DeviceRecord, IdentityRecoveryBundle, PROTOCOL_VERSION, PeerId, SignatureHex,
    X25519PublicKey,
};
use x25519_dalek::{PublicKey as X25519Pub, StaticSecret};

use crate::StateCrdtError;

/// Default OS keychain service name used by TruongChat.
pub const DEFAULT_KEYRING_SERVICE: &str = "com.truongchat.identity";

/// Default Argon2id parameters for production recovery bundle export (64 MiB, 3 passes, 1 lane).
pub const DEFAULT_ARGON2_M_COST_KIB: u32 = 64 * 1024;
pub const DEFAULT_ARGON2_T_COST: u32 = 3;
pub const DEFAULT_ARGON2_P_COST: u32 = 1;

/// Safe Argon2id parameter bounds enforced on recovery bundle export/import to prevent DoS/OOM.
pub const MIN_ARGON2_M_COST_KIB: u32 = 1024;
pub const MAX_ARGON2_M_COST_KIB: u32 = 256 * 1024;
pub const MIN_ARGON2_T_COST: u32 = 1;
pub const MAX_ARGON2_T_COST: u32 = 16;
pub const MIN_ARGON2_P_COST: u32 = 1;
pub const MAX_ARGON2_P_COST: u32 = 8;
pub const MIN_ARGON2_SALT_LEN: usize = 16;
pub const MAX_ARGON2_SALT_LEN: usize = 64;

/// Domain separation label for deriving the static X25519 secret from the Ed25519 seed.
const X25519_DERIVE_CONTEXT: &str = "truongchat-x25519-static-v1";

/// Domain separation label for signing multi-device records.
const DEVICE_RECORD_SIGN_PREFIX: &[u8] = b"truongchat-device-record-v1\0";

/// Injectable secret storage backend so tests never touch OS keychain dialogs.
pub trait SecretStore: Send + Sync {
    fn get(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, StateCrdtError>;
    fn set(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), StateCrdtError>;
    fn delete(&self, service: &str, account: &str) -> Result<(), StateCrdtError>;
}

type SecretMap = BTreeMap<(String, String), Vec<u8>>;

/// Thread-safe in-memory [`SecretStore`] for headless tests and ephemeral nodes.
#[derive(Debug, Default, Clone)]
pub struct MemorySecretStore {
    entries: Arc<Mutex<SecretMap>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, StateCrdtError> {
        Ok(self
            .entries
            .lock()
            .get(&(service.to_owned(), account.to_owned()))
            .cloned())
    }

    fn set(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), StateCrdtError> {
        self.entries
            .lock()
            .insert((service.to_owned(), account.to_owned()), secret.to_vec());
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), StateCrdtError> {
        self.entries
            .lock()
            .remove(&(service.to_owned(), account.to_owned()));
        Ok(())
    }
}

/// Filename for the owner-only (`0600`) local secret store fallback inside `<data_dir>`.
pub const LOCAL_SECRETS_FILENAME: &str = "local_secrets.json";

/// Default timeout for OS keychain operations so a blocked authorization prompt cannot hang startup.
pub const DEFAULT_KEYRING_TIMEOUT: Duration = Duration::from_millis(1_500);

/// OS Keychain / Credential Manager / Secret Service backend via `keyring 4.2`.
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringSecretStore;

impl KeyringSecretStore {
    pub fn new() -> Self {
        Self
    }
}

impl SecretStore for KeyringSecretStore {
    fn get(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, StateCrdtError> {
        let entry = keyring::v1::Entry::new(service, account)
            .map_err(|e| StateCrdtError::SecretStore(e.to_string()))?;
        match entry.get_password() {
            Ok(encoded) => {
                let bytes = BASE64_STD
                    .decode(encoded.trim())
                    .map_err(|e| StateCrdtError::SecretStore(format!("corrupt secret: {e}")))?;
                Ok(Some(bytes))
            }
            Err(keyring::v1::Error::NoEntry) => Ok(None),
            Err(e) => Err(StateCrdtError::SecretStore(e.to_string())),
        }
    }

    fn set(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), StateCrdtError> {
        let entry = keyring::v1::Entry::new(service, account)
            .map_err(|e| StateCrdtError::SecretStore(e.to_string()))?;
        let encoded = BASE64_STD.encode(secret);
        entry
            .set_password(&encoded)
            .map_err(|e| StateCrdtError::SecretStore(e.to_string()))
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), StateCrdtError> {
        let entry = keyring::v1::Entry::new(service, account)
            .map_err(|e| StateCrdtError::SecretStore(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::v1::Error::NoEntry) => Ok(()),
            Err(e) => Err(StateCrdtError::SecretStore(e.to_string())),
        }
    }
}

/// Owner-only (`0600` on Unix) file-backed [`SecretStore`] stored inside the app's data dir.
///
/// Used as a seamless, non-blocking fallback when the OS keychain is unavailable, denied, or
/// would block on an ad-hoc signed macOS bundle.
#[derive(Debug, Clone)]
pub struct FileSecretStore {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl FileSecretStore {
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        Self::at_path(data_dir.as_ref().join(LOCAL_SECRETS_FILENAME))
    }

    pub fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    fn read_map(&self) -> Result<BTreeMap<String, String>, StateCrdtError> {
        match std::fs::read_to_string(&self.path) {
            Ok(raw) => {
                crate::app_lock::restrict_file_permissions(&self.path);
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Ok(BTreeMap::new());
                }
                serde_json::from_str(trimmed).map_err(|e| {
                    StateCrdtError::SecretStore(format!("corrupt local secret store: {e}"))
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(err) => Err(StateCrdtError::Io(err)),
        }
    }

    fn write_map(&self, map: &BTreeMap<String, String>) -> Result<(), StateCrdtError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut bytes = serde_json::to_vec_pretty(map)
            .map_err(|e| StateCrdtError::Codec(format!("encode local secret store: {e}")))?;
        let res = crate::app_lock::atomic_write_private(&self.path, &bytes);
        crate::crypto::zeroize_bytes(&mut bytes);
        res
    }

    fn entry_key(service: &str, account: &str) -> String {
        format!("{service}\0{account}")
    }
}

impl SecretStore for FileSecretStore {
    fn get(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, StateCrdtError> {
        let _guard = self.lock.lock();
        let map = self.read_map()?;
        let Some(encoded) = map.get(&Self::entry_key(service, account)) else {
            return Ok(None);
        };
        let bytes = BASE64_STD
            .decode(encoded.trim())
            .map_err(|e| StateCrdtError::SecretStore(format!("corrupt local secret: {e}")))?;
        Ok(Some(bytes))
    }

    fn set(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), StateCrdtError> {
        let _guard = self.lock.lock();
        let mut map = self.read_map()?;
        map.insert(Self::entry_key(service, account), BASE64_STD.encode(secret));
        self.write_map(&map)
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), StateCrdtError> {
        let _guard = self.lock.lock();
        let mut map = self.read_map()?;
        if map.remove(&Self::entry_key(service, account)).is_some() {
            self.write_map(&map)?;
        }
        Ok(())
    }
}

/// Resilient [`SecretStore`] that prefers the OS keychain when available and responsive, and
/// seamlessly falls back to an owner-only (`0600`) [`FileSecretStore`] inside `data_dir` if:
///
/// - The macOS bundle is ad-hoc signed (where legacy Keychain ACL prompts deadlock headless
///   `--daemon` launches across updates because the CDHash changes on every build),
/// - A local fallback secret store file already exists in `data_dir`,
/// - The OS keychain returns an error (missing daemon, access denied, headless service), or
/// - The OS keychain call exceeds [`Self::timeout`].
///
/// Full at-rest encryption (`TCAT` ChaCha20-Poly1305) and Argon2id passcode lock remain 100%
/// active regardless of which backing store holds the transparent key.
#[derive(Clone)]
pub struct KeyringWithFallbackStore {
    primary: Arc<dyn SecretStore>,
    fallback: FileSecretStore,
    timeout: Duration,
    use_fallback: Arc<AtomicBool>,
    /// `false` on builds that must never ask the OS keychain.
    primary_allowed: bool,
}

impl std::fmt::Debug for KeyringWithFallbackStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyringWithFallbackStore")
            .field("fallback_path", &self.fallback.path())
            .field("timeout", &self.timeout)
            .field("use_fallback", &self.use_fallback.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl KeyringWithFallbackStore {
    /// Creates a production store rooted at `data_dir`.
    ///
    /// Automatically uses the local `0600` file store immediately on ad-hoc signed macOS builds
    /// (preventing Keychain ACL hangs and password prompts) or when `local_secrets.json` already
    /// exists in `data_dir`.
    pub fn new(data_dir: impl AsRef<Path>) -> Self {
        let fallback = FileSecretStore::new(data_dir);
        let skip_keyring = fallback.exists() || is_adhoc_signed_macos();
        if skip_keyring {
            tracing::info!(
                fallback_path = %fallback.path().display(),
                adhoc_macos = is_adhoc_signed_macos(),
                "using owner-only local secret store instead of OS keychain"
            );
        }
        Self {
            primary: Arc::new(KeyringSecretStore::new()),
            fallback,
            timeout: DEFAULT_KEYRING_TIMEOUT,
            use_fallback: Arc::new(AtomicBool::new(skip_keyring)),
            primary_allowed: !is_adhoc_signed_macos(),
        }
    }

    /// Creates a fallback-wrapped store with an injectable `primary` backend and `timeout`.
    pub fn with_primary_and_timeout(
        primary: Arc<dyn SecretStore>,
        data_dir: impl AsRef<Path>,
        timeout: Duration,
    ) -> Self {
        let fallback = FileSecretStore::new(data_dir);
        let pre_latched = fallback.exists();
        Self {
            primary,
            fallback,
            timeout,
            use_fallback: Arc::new(AtomicBool::new(pre_latched)),
            primary_allowed: true,
        }
    }

    /// Returns `true` once the store has latched onto the local `0600` fallback file.
    pub fn is_using_fallback(&self) -> bool {
        self.use_fallback.load(Ordering::Acquire)
    }

    fn run_primary_with_timeout<T, F>(&self, op: F) -> Result<T, StateCrdtError>
    where
        T: Send + 'static,
        F: FnOnce(&dyn SecretStore) -> Result<T, StateCrdtError> + Send + 'static,
    {
        let primary = Arc::clone(&self.primary);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("tc-keyring".into())
            .spawn(move || {
                let _ = tx.send(op(primary.as_ref()));
            })
            .map_err(|e| StateCrdtError::SecretStore(format!("spawn keyring worker: {e}")))?;

        match rx.recv_timeout(self.timeout) {
            Ok(res) => res,
            Err(_) => Err(StateCrdtError::SecretStore(format!(
                "OS keychain timed out after {}ms",
                self.timeout.as_millis()
            ))),
        }
    }
}

impl SecretStore for KeyringWithFallbackStore {
    fn get(&self, service: &str, account: &str) -> Result<Option<Vec<u8>>, StateCrdtError> {
        if let Some(bytes) = self.fallback.get(service, account)? {
            self.use_fallback.store(true, Ordering::Release);
            return Ok(Some(bytes));
        }
        // One slow keychain answer can leave a single secret in the file while the others are still
        // in the keychain, so an entry missing from the file is looked up there too.
        if !self.primary_allowed {
            return Ok(None);
        }

        let svc = service.to_owned();
        let acct = account.to_owned();
        match self.run_primary_with_timeout(move |store| store.get(&svc, &acct)) {
            Ok(val) => Ok(val),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    service,
                    "OS keychain unavailable; falling back to local secret store"
                );
                self.use_fallback.store(true, Ordering::Release);
                self.fallback.get(service, account)
            }
        }
    }

    fn set(&self, service: &str, account: &str, secret: &[u8]) -> Result<(), StateCrdtError> {
        if self.use_fallback.load(Ordering::Acquire) {
            return self.fallback.set(service, account, secret);
        }

        let svc = service.to_owned();
        let acct = account.to_owned();
        let payload = secret.to_vec();
        match self.run_primary_with_timeout(move |store| store.set(&svc, &acct, &payload)) {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    service,
                    "OS keychain write failed; persisting secret to local secret store"
                );
                self.use_fallback.store(true, Ordering::Release);
                self.fallback.set(service, account, secret)
            }
        }
    }

    fn delete(&self, service: &str, account: &str) -> Result<(), StateCrdtError> {
        // Always delete from the local fallback file so enabling passcode lock scrubs any copy.
        let fallback_res = self.fallback.delete(service, account);
        if self.use_fallback.load(Ordering::Acquire) {
            return fallback_res;
        }

        let svc = service.to_owned();
        let acct = account.to_owned();
        if let Err(err) = self.run_primary_with_timeout(move |store| store.delete(&svc, &acct)) {
            tracing::warn!(
                error = %err,
                service,
                "OS keychain delete failed; local fallback entry cleared"
            );
            self.use_fallback.store(true, Ordering::Release);
        }
        fallback_res
    }
}

/// Whether this build keeps its keys in `local_secrets.json` and never asks the OS keychain.
pub fn uses_local_secret_file() -> bool {
    is_adhoc_signed_macos()
}

/// Detects whether the current macOS executable is ad-hoc signed (`Signature=adhoc`).
///
/// Ad-hoc signed macOS bundles change CDHash on every build/update, causing legacy
/// `SecKeychainFindGenericPassword` ACLs to hang headless `--daemon` launches indefinitely.
#[cfg(target_os = "macos")]
fn is_adhoc_signed_macos() -> bool {
    use std::sync::OnceLock;
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Ok(output) = std::process::Command::new("/usr/bin/codesign")
            .args(["-dv"])
            .arg(&exe)
            .output()
        else {
            return false;
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        stderr.contains("Signature=adhoc") || stdout.contains("Signature=adhoc")
    })
}

#[cfg(not(target_os = "macos"))]
fn is_adhoc_signed_macos() -> bool {
    false
}

#[derive(Serialize, Deserialize)]
struct StoredIdentityRecord {
    version: u32,
    ed25519_seed: [u8; 32],
    device_id: DeviceId,
}

/// Deterministically derives a 32-byte X25519 static secret scalar from an Ed25519 seed
/// via BLAKE3 domain-separated key derivation.
pub fn derive_x25519_secret_bytes(ed25519_seed: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key(X25519_DERIVE_CONTEXT, ed25519_seed)
}

/// Active local cryptographic identity (Ed25519 signing key + derived X25519 keypair + device ID).
#[derive(Clone)]
pub struct LocalIdentity {
    signing_key: SigningKey,
    x25519_secret: StaticSecret,
    device_id: DeviceId,
}

impl std::fmt::Debug for LocalIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalIdentity")
            .field("peer_id", &self.peer_id())
            .field("x25519_pubkey", &self.x25519_pubkey())
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

impl LocalIdentity {
    /// Generates a brand-new random identity for the given `device_id`.
    pub fn generate(device_id: DeviceId) -> Self {
        let mut seed = [0u8; 32];
        rand::rng().fill_bytes(&mut seed);
        Self::from_seed(seed, device_id)
    }

    /// Reconstructs an identity deterministically from a 32-byte Ed25519 seed.
    pub fn from_seed(ed25519_seed: [u8; 32], device_id: DeviceId) -> Self {
        let signing_key = SigningKey::from_bytes(&ed25519_seed);
        let x25519_secret = StaticSecret::from(derive_x25519_secret_bytes(&ed25519_seed));
        Self {
            signing_key,
            x25519_secret,
            device_id,
        }
    }

    /// Loads an existing identity from `store`, or generates and persists a new one.
    pub fn load_or_create(store: &dyn SecretStore, account: &str) -> Result<Self, StateCrdtError> {
        Self::load_or_create_in_service(store, DEFAULT_KEYRING_SERVICE, account)
    }

    /// Loads or creates an identity under an explicit `service` namespace.
    pub fn load_or_create_in_service(
        store: &dyn SecretStore,
        service: &str,
        account: &str,
    ) -> Result<Self, StateCrdtError> {
        if let Some(raw) = store.get(service, account)? {
            let stored: StoredIdentityRecord = postcard::from_bytes(&raw)
                .map_err(|e| StateCrdtError::SecretStore(format!("decode identity: {e}")))?;
            if stored.version != PROTOCOL_VERSION {
                return Err(StateCrdtError::SecretStore(format!(
                    "unsupported stored identity version {}",
                    stored.version
                )));
            }
            return Ok(Self::from_seed(stored.ed25519_seed, stored.device_id));
        }

        let id = Self::generate(DeviceId::generate());
        id.persist_in_service(store, service, account)?;
        Ok(id)
    }

    /// Saves this identity's Ed25519 seed and device ID into `store`.
    pub fn persist(&self, store: &dyn SecretStore, account: &str) -> Result<(), StateCrdtError> {
        self.persist_in_service(store, DEFAULT_KEYRING_SERVICE, account)
    }

    /// Saves this identity into `store` under an explicit `service` namespace.
    pub fn persist_in_service(
        &self,
        store: &dyn SecretStore,
        service: &str,
        account: &str,
    ) -> Result<(), StateCrdtError> {
        let mut record = StoredIdentityRecord {
            version: PROTOCOL_VERSION,
            ed25519_seed: self.ed25519_seed(),
            device_id: self.device_id.clone(),
        };
        let encoded =
            postcard::to_allocvec(&record).map_err(|e| StateCrdtError::Codec(e.to_string()));
        crate::crypto::zeroize_bytes(&mut record.ed25519_seed);
        let mut bytes = encoded?;
        let res = store.set(service, account, &bytes);
        crate::crypto::zeroize_bytes(&mut bytes);
        res
    }

    /// Raw 32-byte Ed25519 signing seed.
    pub fn ed25519_seed(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    /// Public Ed25519 identity encoded as [`PeerId`].
    pub fn peer_id(&self) -> PeerId {
        PeerId::from_bytes(self.signing_key.verifying_key().to_bytes())
    }

    /// Public derived X25519 key encoded as [`X25519PublicKey`].
    pub fn x25519_pubkey(&self) -> X25519PublicKey {
        X25519PublicKey::from_bytes(X25519Pub::from(&self.x25519_secret).to_bytes())
    }

    /// Reference to the static X25519 secret key for pairwise ECDH unwrapping.
    pub fn x25519_secret(&self) -> &StaticSecret {
        &self.x25519_secret
    }

    /// Reference to the underlying Ed25519 signing key (e.g., for `iroh` node identity).
    pub fn signing_key(&self) -> &SigningKey {
        &self.signing_key
    }

    /// Local paired device identifier.
    pub fn device_id(&self) -> &DeviceId {
        &self.device_id
    }

    /// Signs arbitrary bytes with this node's Ed25519 private key.
    pub fn sign(&self, message: &[u8]) -> SignatureHex {
        let sig: Signature = self.signing_key.sign(message);
        SignatureHex::from_bytes(sig.to_bytes())
    }

    /// Exports an Argon2id + ChaCha20-Poly1305 passphrase-encrypted recovery bundle
    /// using OWASP-recommended default parameters.
    pub fn export_recovery_bundle(
        &self,
        passphrase: &str,
        created_at_ms: u64,
    ) -> Result<IdentityRecoveryBundle, StateCrdtError> {
        self.export_recovery_bundle_with_params(
            passphrase,
            created_at_ms,
            DEFAULT_ARGON2_M_COST_KIB,
            DEFAULT_ARGON2_T_COST,
            DEFAULT_ARGON2_P_COST,
        )
    }

    /// Exports a recovery bundle with explicit Argon2id cost parameters.
    pub fn export_recovery_bundle_with_params(
        &self,
        passphrase: &str,
        created_at_ms: u64,
        m_cost_kib: u32,
        t_cost: u32,
        p_cost: u32,
    ) -> Result<IdentityRecoveryBundle, StateCrdtError> {
        if passphrase.is_empty() {
            return Err(StateCrdtError::InvalidArgument(
                "recovery passphrase must not be empty".into(),
            ));
        }

        let mut kdf_salt = vec![0u8; 16];
        let mut nonce = [0u8; 12];
        rand::rng().fill_bytes(&mut kdf_salt);
        rand::rng().fill_bytes(&mut nonce);

        let mut key_bytes = derive_recovery_key(passphrase, &kdf_salt, m_cost_kib, t_cost, p_cost)?;
        let peer_id = self.peer_id();
        let aad = recovery_aad(PROTOCOL_VERSION, &peer_id);
        let cipher = ChaCha20Poly1305::new(&Key::from(key_bytes));
        crate::crypto::zeroize_bytes(&mut key_bytes);
        let mut seed = self.ed25519_seed();
        let ciphertext = cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &seed,
                    aad: &aad,
                },
            )
            .map_err(|e| StateCrdtError::Crypto(format!("encrypt recovery bundle: {e}")))?;
        crate::crypto::zeroize_bytes(&mut seed);

        Ok(IdentityRecoveryBundle {
            version: PROTOCOL_VERSION,
            peer_id,
            kdf_salt,
            kdf_m_cost_kib: m_cost_kib,
            kdf_t_cost: t_cost,
            kdf_p_cost: p_cost,
            nonce,
            ciphertext,
            created_at_ms,
        })
    }

    /// Decrypts and verifies a passphrase-protected [`IdentityRecoveryBundle`].
    pub fn import_recovery_bundle(
        bundle: &IdentityRecoveryBundle,
        passphrase: &str,
        device_id: DeviceId,
    ) -> Result<Self, StateCrdtError> {
        if bundle.version != PROTOCOL_VERSION {
            return Err(StateCrdtError::Crypto(format!(
                "unsupported recovery bundle version {}",
                bundle.version
            )));
        }
        let mut key_bytes = derive_recovery_key(
            passphrase,
            &bundle.kdf_salt,
            bundle.kdf_m_cost_kib,
            bundle.kdf_t_cost,
            bundle.kdf_p_cost,
        )?;
        let aad = recovery_aad(bundle.version, &bundle.peer_id);
        let cipher = ChaCha20Poly1305::new(&Key::from(key_bytes));
        crate::crypto::zeroize_bytes(&mut key_bytes);
        let mut plaintext = cipher
            .decrypt(
                &Nonce::from(bundle.nonce),
                Payload {
                    msg: &bundle.ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                StateCrdtError::Crypto(
                    "failed to decrypt recovery bundle (wrong passphrase or corrupted data)".into(),
                )
            })?;

        if plaintext.len() != 32 {
            crate::crypto::zeroize_bytes(&mut plaintext);
            return Err(StateCrdtError::Crypto(
                "decrypted recovery seed has invalid length".into(),
            ));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&plaintext);
        crate::crypto::zeroize_bytes(&mut plaintext);
        let identity = Self::from_seed(seed, device_id);
        crate::crypto::zeroize_bytes(&mut seed);
        if identity.peer_id() != bundle.peer_id {
            return Err(StateCrdtError::Crypto(
                "recovered Ed25519 key does not match bundle peer_id".into(),
            ));
        }
        Ok(identity)
    }

    /// Creates a root-identity-signed [`DeviceRecord`] binding a device keypair to this user.
    #[allow(clippy::too_many_arguments)]
    pub fn sign_device_record(
        &self,
        device_id: DeviceId,
        device_name: String,
        platform: String,
        ed25519_pubkey: PeerId,
        x25519_pubkey: X25519PublicKey,
        added_at_ms: u64,
        last_seen_ms: u64,
        revoked: bool,
    ) -> Result<DeviceRecord, StateCrdtError> {
        let mut record = DeviceRecord {
            device_id,
            device_name,
            platform,
            ed25519_pubkey,
            x25519_pubkey,
            added_at_ms,
            last_seen_ms,
            revoked,
            owner_signature: SignatureHex::from_bytes([0u8; 64]),
        };
        let payload = device_record_signing_bytes(&record)?;
        record.owner_signature = self.sign(&payload);
        Ok(record)
    }
}

/// Verifies an Ed25519 signature produced by `peer_id`.
pub fn verify_peer_signature(
    peer_id: &PeerId,
    message: &[u8],
    signature: &SignatureHex,
) -> Result<(), StateCrdtError> {
    let pk_bytes = peer_id.to_bytes()?;
    let verifying_key = VerifyingKey::from_bytes(&pk_bytes)
        .map_err(|e| StateCrdtError::Crypto(format!("invalid Ed25519 public key: {e}")))?;
    let sig_bytes = signature.to_bytes()?;
    let sig = Signature::from_bytes(&sig_bytes);
    verifying_key
        .verify(message, &sig)
        .map_err(|_| StateCrdtError::Crypto(format!("invalid signature from peer {peer_id}")))
}

/// Verifies that a [`DeviceRecord`] was signed by `owner_peer_id`.
pub fn verify_device_record(
    owner_peer_id: &PeerId,
    record: &DeviceRecord,
) -> Result<(), StateCrdtError> {
    let payload = device_record_signing_bytes(record)?;
    verify_peer_signature(owner_peer_id, &payload, &record.owner_signature)
}

pub(crate) fn derive_recovery_key(
    passphrase: &str,
    salt: &[u8],
    m_cost_kib: u32,
    t_cost: u32,
    p_cost: u32,
) -> Result<[u8; 32], StateCrdtError> {
    if !(MIN_ARGON2_SALT_LEN..=MAX_ARGON2_SALT_LEN).contains(&salt.len()) {
        return Err(StateCrdtError::Crypto(format!(
            "invalid Argon2id salt length {} (expected {MIN_ARGON2_SALT_LEN}..={MAX_ARGON2_SALT_LEN})",
            salt.len()
        )));
    }
    if !(MIN_ARGON2_M_COST_KIB..=MAX_ARGON2_M_COST_KIB).contains(&m_cost_kib) {
        return Err(StateCrdtError::Crypto(format!(
            "Argon2id memory cost {m_cost_kib} KiB out of safe bounds ({MIN_ARGON2_M_COST_KIB}..={MAX_ARGON2_M_COST_KIB})"
        )));
    }
    if !(MIN_ARGON2_T_COST..=MAX_ARGON2_T_COST).contains(&t_cost) {
        return Err(StateCrdtError::Crypto(format!(
            "Argon2id iteration cost {t_cost} out of safe bounds ({MIN_ARGON2_T_COST}..={MAX_ARGON2_T_COST})"
        )));
    }
    if !(MIN_ARGON2_P_COST..=MAX_ARGON2_P_COST).contains(&p_cost) {
        return Err(StateCrdtError::Crypto(format!(
            "Argon2id parallelism {p_cost} out of safe bounds ({MIN_ARGON2_P_COST}..={MAX_ARGON2_P_COST})"
        )));
    }
    let params = Params::new(m_cost_kib, t_cost, p_cost, Some(32))
        .map_err(|e| StateCrdtError::Crypto(format!("invalid Argon2id params: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon2
        .hash_password_into(passphrase.as_bytes(), salt, &mut out)
        .map_err(|e| StateCrdtError::Crypto(format!("Argon2id derivation failed: {e}")))?;
    Ok(out)
}

fn recovery_aad(version: u32, peer_id: &PeerId) -> Vec<u8> {
    let mut aad = Vec::with_capacity(64);
    aad.extend_from_slice(b"truongchat-recovery-v1\0");
    aad.extend_from_slice(&version.to_le_bytes());
    aad.extend_from_slice(peer_id.as_str().as_bytes());
    aad
}

fn device_record_signing_bytes(record: &DeviceRecord) -> Result<Vec<u8>, StateCrdtError> {
    #[derive(Serialize)]
    struct Signable<'a> {
        device_id: &'a DeviceId,
        device_name: &'a str,
        platform: &'a str,
        ed25519_pubkey: &'a PeerId,
        x25519_pubkey: &'a X25519PublicKey,
        added_at_ms: u64,
        revoked: bool,
    }
    let signable = Signable {
        device_id: &record.device_id,
        device_name: &record.device_name,
        platform: &record.platform,
        ed25519_pubkey: &record.ed25519_pubkey,
        x25519_pubkey: &record.x25519_pubkey,
        added_at_ms: record.added_at_ms,
        revoked: record.revoked,
    };
    let mut out = DEVICE_RECORD_SIGN_PREFIX.to_vec();
    let encoded =
        postcard::to_allocvec(&signable).map_err(|e| StateCrdtError::Codec(e.to_string()))?;
    out.extend_from_slice(&encoded);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FailingStore;
    impl SecretStore for FailingStore {
        fn get(&self, _service: &str, _account: &str) -> Result<Option<Vec<u8>>, StateCrdtError> {
            Err(StateCrdtError::SecretStore("keychain denied".into()))
        }
        fn set(
            &self,
            _service: &str,
            _account: &str,
            _secret: &[u8],
        ) -> Result<(), StateCrdtError> {
            Err(StateCrdtError::SecretStore("keychain denied".into()))
        }
        fn delete(&self, _service: &str, _account: &str) -> Result<(), StateCrdtError> {
            Err(StateCrdtError::SecretStore("keychain denied".into()))
        }
    }

    struct HangingStore {
        calls: Arc<AtomicUsize>,
    }
    impl SecretStore for HangingStore {
        fn get(&self, _service: &str, _account: &str) -> Result<Option<Vec<u8>>, StateCrdtError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(5));
            Ok(None)
        }
        fn set(
            &self,
            _service: &str,
            _account: &str,
            _secret: &[u8],
        ) -> Result<(), StateCrdtError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(5));
            Ok(())
        }
        fn delete(&self, _service: &str, _account: &str) -> Result<(), StateCrdtError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(5));
            Ok(())
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tc-secret-store-{label}-{}-{}",
            std::process::id(),
            crate::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn file_secret_store_round_trips_with_private_permissions() {
        let dir = temp_dir("file");
        let store = FileSecretStore::new(&dir);
        assert_eq!(store.get("svc", "acct").unwrap(), None);

        let secret = b"super-secret-32-byte-key-1234567";
        store.set("svc", "acct", secret).unwrap();
        assert_eq!(
            store.get("svc", "acct").unwrap().as_deref(),
            Some(secret.as_slice())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(store.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "local_secrets.json must be owner-only 0600");
        }

        // Reloading from disk preserves stored secrets.
        let reloaded = FileSecretStore::new(&dir);
        assert_eq!(
            reloaded.get("svc", "acct").unwrap().as_deref(),
            Some(secret.as_slice())
        );

        reloaded.delete("svc", "acct").unwrap();
        assert_eq!(reloaded.get("svc", "acct").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_store_recovers_from_primary_error_and_persists_across_restarts() {
        let dir = temp_dir("err-fallback");
        let store = KeyringWithFallbackStore::with_primary_and_timeout(
            Arc::new(FailingStore),
            &dir,
            Duration::from_millis(200),
        );
        assert!(!store.is_using_fallback());
        assert_eq!(store.get("svc", "default").unwrap(), None);
        assert!(store.is_using_fallback());

        let id = LocalIdentity::load_or_create(&store, "default").unwrap();
        // Restarting with a new store instance reads local_secrets.json immediately without
        // touching the failing primary keychain.
        let restarted = KeyringWithFallbackStore::with_primary_and_timeout(
            Arc::new(FailingStore),
            &dir,
            Duration::from_millis(200),
        );
        assert!(restarted.is_using_fallback());
        let id2 = LocalIdentity::load_or_create(&restarted, "default").unwrap();
        assert_eq!(id.peer_id(), id2.peer_id());

        restarted
            .delete(DEFAULT_KEYRING_SERVICE, "default")
            .unwrap();
        assert_eq!(
            restarted.get(DEFAULT_KEYRING_SERVICE, "default").unwrap(),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_missing_from_the_file_is_still_found_in_the_keychain() {
        let dir = temp_dir("split");
        let keychain = Arc::new(MemorySecretStore::new());
        keychain.set("storage", "default", &[7u8; 32]).unwrap();
        // An earlier slow answer put only the identity in the file.
        FileSecretStore::new(&dir)
            .set("identity", "default", b"id")
            .unwrap();
        let store = KeyringWithFallbackStore::with_primary_and_timeout(
            keychain,
            &dir,
            Duration::from_millis(200),
        );
        assert_eq!(
            store.get("storage", "default").unwrap(),
            Some(vec![7u8; 32])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_store_times_out_blocked_primary_without_hanging() {
        let dir = temp_dir("timeout-fallback");
        let calls = Arc::new(AtomicUsize::new(0));
        let store = KeyringWithFallbackStore::with_primary_and_timeout(
            Arc::new(HangingStore {
                calls: Arc::clone(&calls),
            }),
            &dir,
            Duration::from_millis(80),
        );

        let started = std::time::Instant::now();
        assert_eq!(
            store.get("truongchat-storage-key", "default").unwrap(),
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "hanging keychain must fall back quickly, took {:?}",
            started.elapsed()
        );
        assert!(store.is_using_fallback());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Subsequent calls go straight to fallback without invoking the hung primary again.
        store
            .set("truongchat-storage-key", "default", &[7u8; 32])
            .unwrap();
        assert_eq!(
            store.get("truongchat-storage-key", "default").unwrap(),
            Some(vec![7u8; 32])
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
