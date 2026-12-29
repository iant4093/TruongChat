//! Brings over the keys that TruongChat 1.0.28 and older kept in the Mac's keychain.
//!
//! Newer Mac builds keep their keys in `local_secrets.json`, because the keychain asks again after
//! every update of an app without an Apple certificate. Chats saved by the older versions can only
//! be opened with the keychain's key, so it is read once and copied into that file. Reading it
//! shows macOS's own permission prompt, so this runs in the app and never in the background service.

use std::path::Path;

use crate::app_lock::{AppVault, STORAGE_KEY_SERVICE, StorageKey};
use crate::db::{DB_FILENAME, SavedData, inspect_saved_data};
use crate::identity::{DEFAULT_KEYRING_SERVICE, FileSecretStore, SecretStore};
use crate::{DEFAULT_STORAGE_KEY_ACCOUNT, StateCrdtError};

/// Whether `data_dir` holds chats whose keys are not (or not correctly) in `local_secrets.json`.
pub fn keychain_recovery_needed(data_dir: &Path) -> Result<bool, StateCrdtError> {
    if !data_dir.join(DB_FILENAME).is_file() {
        return Ok(false);
    }
    let account = DEFAULT_STORAGE_KEY_ACCOUNT;
    let file = FileSecretStore::new(data_dir);
    if file.get(DEFAULT_KEYRING_SERVICE, account)?.is_none() {
        return Ok(true);
    }
    // With a passcode the storage key is wrapped in vault.json and never in a secret store.
    if AppVault::open(data_dir, account)?.is_passcode_enabled() {
        return Ok(false);
    }
    Ok(!opens(
        data_dir,
        file.get(STORAGE_KEY_SERVICE, account)?.as_deref(),
    )?)
}

/// Copies the keys that open the chats in `data_dir` from `keychain` into `local_secrets.json`.
///
/// Nothing is written unless the keychain's key really opens the saved chats.
pub fn recover_from_keychain(
    data_dir: &Path,
    keychain: &dyn SecretStore,
) -> Result<(), StateCrdtError> {
    let account = DEFAULT_STORAGE_KEY_ACCOUNT;
    let file = FileSecretStore::new(data_dir);
    let has_identity = file.get(DEFAULT_KEYRING_SERVICE, account)?.is_some();
    let key_is_right = AppVault::open(data_dir, account)?.is_passcode_enabled()
        || opens(data_dir, file.get(STORAGE_KEY_SERVICE, account)?.as_deref())?;

    let storage_key = if key_is_right {
        None
    } else {
        let key = keychain.get(STORAGE_KEY_SERVICE, account)?;
        if !opens(data_dir, key.as_deref())? {
            return Err(StateCrdtError::NotFound(
                "the key that opens the saved chats".into(),
            ));
        }
        key
    };
    // A start that failed for want of the key left a new, unused identity in the file. The one
    // that belongs to the saved groups is in the keychain beside their key.
    if (!has_identity || storage_key.is_some())
        && let Some(identity) = keychain.get(DEFAULT_KEYRING_SERVICE, account)?
    {
        file.set(DEFAULT_KEYRING_SERVICE, account, &identity)?;
    }
    // Written last: once the key fits, recovery no longer runs.
    if let Some(key) = storage_key {
        file.set(STORAGE_KEY_SERVICE, account, &key)?;
    }
    Ok(())
}

/// Whether the saved chats open with `key`. Data that was never encrypted opens without one.
fn opens(data_dir: &Path, key: Option<&[u8]>) -> Result<bool, StateCrdtError> {
    let key = key
        .and_then(|raw| <[u8; 32]>::try_from(raw).ok())
        .map(StorageKey::from_bytes);
    Ok(
        match inspect_saved_data(&data_dir.join(DB_FILENAME), key.as_ref())? {
            SavedData::NotEncrypted | SavedData::Opens => true,
            SavedData::NeedsOtherKey => false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalIdentity, MemorySecretStore, StateDb};
    use truongchat_protocol::{EpochId, GroupId, GroupSummary};

    const ACCOUNT: &str = DEFAULT_STORAGE_KEY_ACCOUNT;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tc-recover-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Chats as 1.0.28 left them: a group in the database, both keys in the keychain.
    fn old_install(dir: &Path) -> (MemorySecretStore, LocalIdentity) {
        let keychain = MemorySecretStore::new();
        let key = AppVault::open(dir, ACCOUNT)
            .unwrap()
            .load_or_init_transparent(&keychain)
            .unwrap();
        let identity = LocalIdentity::load_or_create(&keychain, ACCOUNT).unwrap();
        let db = StateDb::open_encrypted(&dir.join(DB_FILENAME), key).unwrap();
        db.upsert_group(&GroupSummary {
            id: GroupId::new("grp"),
            name: "Weekend Hikes".into(),
            description: None,
            icon_blob: None,
            current_epoch: EpochId(1),
            member_count: 1,
            unread_count: 0,
            mention_count: 0,
            created_at_ms: 1,
        })
        .unwrap();
        (keychain, identity)
    }

    fn assert_recovered(dir: &Path, identity: &LocalIdentity) {
        assert!(!keychain_recovery_needed(dir).unwrap());
        let file = FileSecretStore::new(dir);
        let key = AppVault::open(dir, ACCOUNT)
            .unwrap()
            .load_or_init_transparent(&file)
            .unwrap();
        StateDb::open_encrypted(&dir.join(DB_FILENAME), key).expect("saved chats open");
        let now = LocalIdentity::load_or_create(&file, ACCOUNT).unwrap();
        assert_eq!(now.peer_id(), identity.peer_id());
    }

    #[test]
    fn first_start_after_the_update_keeps_chats_and_identity() {
        let dir = temp_dir("first");
        assert!(!keychain_recovery_needed(&dir).unwrap(), "new install");
        let (keychain, identity) = old_install(&dir);
        assert!(keychain_recovery_needed(&dir).unwrap());
        recover_from_keychain(&dir, &keychain).unwrap();
        assert_recovered(&dir, &identity);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repairs_an_install_that_already_failed_to_start() {
        let dir = temp_dir("failed");
        let (keychain, identity) = old_install(&dir);
        // What 1.0.30 to 1.0.33 did: a new key and identity that don't fit the saved chats.
        let file = FileSecretStore::new(&dir);
        file.set(
            STORAGE_KEY_SERVICE,
            ACCOUNT,
            StorageKey::generate().as_bytes(),
        )
        .unwrap();
        LocalIdentity::load_or_create(&file, ACCOUNT).unwrap();
        assert!(keychain_recovery_needed(&dir).unwrap());
        recover_from_keychain(&dir, &keychain).unwrap();
        assert_recovered(&dir, &identity);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_wrong_keychain_key_changes_nothing() {
        let dir = temp_dir("missing");
        let _ = old_install(&dir);
        let wrong = MemorySecretStore::new();
        for keychain in [MemorySecretStore::new(), wrong.clone()] {
            wrong
                .set(
                    STORAGE_KEY_SERVICE,
                    ACCOUNT,
                    StorageKey::generate().as_bytes(),
                )
                .unwrap();
            assert!(recover_from_keychain(&dir, &keychain).is_err());
            assert!(!FileSecretStore::new(&dir).exists());
        }
        // Nor may the service make up a new key for chats it can't open.
        assert!(
            AppVault::open(&dir, ACCOUNT)
                .unwrap()
                .load_or_init_transparent(&FileSecretStore::new(&dir))
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
