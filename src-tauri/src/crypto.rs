use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use keyring_core::{CredentialStore, Entry, Error as KeyringError};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};
use thiserror::Error;
use yhtua_crypto::{
    KEY_LEN, LEGACY_PBKDF2_ITERATIONS, MAX_CIPHERTEXT_BASE64_BYTES, MAX_PASSWORD_BYTES, decode_key,
    decrypt_local, decrypt_local_legacy, decrypt_with_password_bytes, derive_legacy_key,
    encrypt_local, encrypt_with_password_bytes, random_bytes,
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

const KEYCHAIN_SERVICE: &str = "com.yhtua.dev";
const KEYCHAIN_KEY_NAME: &str = "encryption-key";
const KEYCHAIN_SYNC_PASSWORD: &str = "sync-password";
const KEYCHAIN_SYNC_PATH: &str = "sync-path";

const LEGACY_KEYCHAIN_SERVICE: &str = "yhtua";

const LEGACY_FALLBACK_DIR: &str = ".yhtua";
const LEGACY_FALLBACK_CREDS_FILE: &str = "credentials.enc";

#[derive(Error, Debug)]
pub enum CryptoError {
    #[error("Secure credential storage is unavailable")]
    Keychain,
    #[error("Encryption key is missing")]
    MissingEncryptionKey,
    #[error("Encryption failed")]
    Encryption,
    #[error("Decryption failed")]
    Decryption,
    #[error("Invalid data format")]
    InvalidFormat,
    #[error("Input exceeds the allowed size")]
    InputTooLarge,
    #[error("Password must contain between 8 and 1024 bytes")]
    InvalidPassword,
    #[error("Storage operation failed")]
    Storage,
    #[error("Internal error")]
    Internal,
}

impl From<yhtua_crypto::CryptoError> for CryptoError {
    fn from(error: yhtua_crypto::CryptoError) -> Self {
        match error {
            yhtua_crypto::CryptoError::Encryption => Self::Encryption,
            yhtua_crypto::CryptoError::Decryption => Self::Decryption,
            yhtua_crypto::CryptoError::InvalidFormat => Self::InvalidFormat,
            yhtua_crypto::CryptoError::InputTooLarge => Self::InputTooLarge,
            yhtua_crypto::CryptoError::InvalidPassword => Self::InvalidPassword,
        }
    }
}

impl serde::Serialize for CryptoError {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
struct LegacyFallbackCredentials {
    encryption_key: Option<String>,
    sync_password: Option<String>,
    sync_path: Option<String>,
}

fn legacy_fallback_path() -> Result<PathBuf, CryptoError> {
    let data_dir = dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .ok_or(CryptoError::Storage)?;
    Ok(data_dir
        .join(LEGACY_FALLBACK_DIR)
        .join(LEGACY_FALLBACK_CREDS_FILE))
}

fn legacy_fallback_encryption_key() -> Zeroizing<[u8; KEY_LEN]> {
    let username = whoami::username().unwrap_or_else(|_| "unknown".to_owned());
    let hostname = whoami::hostname().unwrap_or_else(|_| "unknown".to_owned());
    let device_id = Zeroizing::new(format!("yhtua-fallback-{username}-{hostname}"));
    derive_legacy_key(
        device_id.as_bytes(),
        b"yhtua-fallback-salt-v1",
        LEGACY_PBKDF2_ITERATIONS,
    )
}

/// Set once the legacy credential file has been found unusable, so the 600k-round
/// PBKDF2 derivation behind that verdict is not repeated on every credential
/// lookup that falls through to migration.
static LEGACY_FALLBACK_UNUSABLE: AtomicBool = AtomicBool::new(false);

/// Reads the pre-2.7.1 credential file, if one is still readable.
///
/// This file is an optional upgrade path, so every failure to read it means
/// "nothing to migrate" rather than an error. It is keyed by username+hostname
/// (`legacy_fallback_encryption_key`), so renaming the machine makes it
/// permanently undecryptable — and propagating that failure used to poison every
/// credential lookup that fell through to migration, leaving the app unable to
/// read *or create* its encryption key. The file is left on disk: it may become
/// readable again if the original hostname comes back.
fn read_legacy_fallback_credentials() -> Option<LegacyFallbackCredentials> {
    if LEGACY_FALLBACK_UNUSABLE.load(Ordering::Relaxed) {
        return None;
    }

    let path = legacy_fallback_path().ok()?;
    if !path.exists() {
        return None;
    }

    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        log::warn!("Ignoring a legacy credential path that is not a regular file");
        LEGACY_FALLBACK_UNUSABLE.store(true, Ordering::Relaxed);
        return None;
    }

    let encrypted = fs::read_to_string(&path).ok()?;
    let credentials = decode_legacy_fallback_credentials(&encrypted);
    if credentials.is_none() {
        LEGACY_FALLBACK_UNUSABLE.store(true, Ordering::Relaxed);
    }
    credentials
}

/// Split from the file read so it can be tested without touching the real
/// credential file, which lives in the user's data directory.
fn decode_legacy_fallback_credentials(encrypted: &str) -> Option<LegacyFallbackCredentials> {
    if encrypted.len() > MAX_CIPHERTEXT_BASE64_BYTES {
        log::warn!("Ignoring an oversized legacy credential file");
        return None;
    }
    let key = legacy_fallback_encryption_key();
    let decrypted = match decrypt_local_legacy(encrypted, key.as_ref()) {
        Ok(decrypted) => Zeroizing::new(decrypted),
        Err(_) => {
            log::warn!(
                "Legacy credential file cannot be decrypted on this device (the machine name may have changed); skipping migration"
            );
            return None;
        }
    };
    match serde_json::from_str(&decrypted) {
        Ok(credentials) => Some(credentials),
        Err(_) => {
            log::warn!("Legacy credential file is malformed; skipping migration");
            None
        }
    }
}

trait CredentialBackend {
    fn get(&self, service: &str, name: &str) -> Result<Option<Zeroizing<String>>, CryptoError>;
    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), CryptoError>;
    fn delete(&self, service: &str, name: &str) -> Result<(), CryptoError>;
}

type Connect = fn() -> keyring_core::Result<Arc<CredentialStore>>;

struct OsCredentialBackend<C = Connect> {
    connect: C,
    store: Mutex<Option<Arc<CredentialStore>>>,
}

static OS_CREDENTIALS: OsCredentialBackend = OsCredentialBackend::new(connect_os_store);

#[cfg(all(unix, not(target_os = "macos")))]
fn connect_os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    let store: Arc<CredentialStore> = zbus_secret_service_keyring_store::Store::new()?;
    Ok(store)
}

/// These stores hold no connection, so the facade's one-time setup is enough.
#[cfg(not(all(unix, not(target_os = "macos"))))]
fn connect_os_store() -> keyring_core::Result<Arc<CredentialStore>> {
    if keyring::Entry::store_status().is_err() {
        return Err(KeyringError::NoDefaultStore);
    }
    keyring_core::get_default_store().ok_or(KeyringError::NoDefaultStore)
}

impl<C: Fn() -> keyring_core::Result<Arc<CredentialStore>>> OsCredentialBackend<C> {
    const fn new(connect: C) -> Self {
        Self {
            connect,
            store: Mutex::new(None),
        }
    }

    /// Returns the cached store unless it is the `failed` one, so callers that
    /// fail together open one new session between them.
    fn store(
        &self,
        failed: Option<&Arc<CredentialStore>>,
    ) -> keyring_core::Result<Arc<CredentialStore>> {
        let mut cached = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(store) = cached.as_ref()
            && !failed.is_some_and(|failed| Arc::ptr_eq(failed, store))
        {
            return Ok(Arc::clone(store));
        }
        let store = (self.connect)()?;
        *cached = Some(Arc::clone(&store));
        Ok(store)
    }

    /// A Secret Service session dies with its daemon, so on Linux a platform
    /// failure earns exactly one retry on a fresh connection.
    fn with_entry<T>(
        &self,
        service: &str,
        name: &str,
        operation: impl Fn(&Entry) -> keyring_core::Result<T>,
    ) -> keyring_core::Result<T> {
        let run = |store: &CredentialStore| operation(&store.build(service, name, None)?);
        let store = self.store(None)?;
        match run(store.as_ref()) {
            // Elsewhere a platform failure may be a cancelled prompt: never ask twice.
            Err(KeyringError::PlatformFailure(error))
                if cfg!(all(unix, not(target_os = "macos"))) =>
            {
                log::warn!("Reconnecting to the OS credential store: {error}");
                run(self.store(Some(&store))?.as_ref())
            }
            outcome => outcome,
        }
    }
}

impl<C: Fn() -> keyring_core::Result<Arc<CredentialStore>>> CredentialBackend
    for OsCredentialBackend<C>
{
    fn get(&self, service: &str, name: &str) -> Result<Option<Zeroizing<String>>, CryptoError> {
        match self.with_entry(service, name, Entry::get_password) {
            Ok(value) => Ok(Some(Zeroizing::new(value))),
            Err(KeyringError::NoEntry) => Ok(None),
            Err(error) => {
                log::warn!("Unable to read an OS credential: {error}");
                Err(CryptoError::Keychain)
            }
        }
    }

    fn set(&self, service: &str, name: &str, value: &str) -> Result<(), CryptoError> {
        self.with_entry(service, name, |entry| entry.set_password(value))
            .map_err(|error| {
                log::warn!("Unable to write an OS credential: {error}");
                CryptoError::Keychain
            })
    }

    fn delete(&self, service: &str, name: &str) -> Result<(), CryptoError> {
        match self.with_entry(service, name, Entry::delete_credential) {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(error) => {
                log::warn!("Unable to delete an OS credential: {error}");
                Err(CryptoError::Keychain)
            }
        }
    }
}

fn migrate_legacy_credentials<B: CredentialBackend>(backend: &B) -> Result<bool, CryptoError> {
    let Some(credentials) = read_legacy_fallback_credentials() else {
        return Ok(false);
    };

    for (name, value) in [
        (KEYCHAIN_KEY_NAME, credentials.encryption_key.as_deref()),
        (KEYCHAIN_SYNC_PASSWORD, credentials.sync_password.as_deref()),
        (KEYCHAIN_SYNC_PATH, credentials.sync_path.as_deref()),
    ] {
        if let Some(value) = value {
            validate_legacy_credential_value(name, value)?;
        }
    }

    let mut migrated_any = false;
    for (name, value) in [
        (KEYCHAIN_KEY_NAME, credentials.encryption_key.as_deref()),
        (KEYCHAIN_SYNC_PASSWORD, credentials.sync_password.as_deref()),
        (KEYCHAIN_SYNC_PATH, credentials.sync_path.as_deref()),
    ] {
        if let Some(value) = value {
            if backend.get(KEYCHAIN_SERVICE, name)?.is_none() {
                backend.set(KEYCHAIN_SERVICE, name, value)?;
            }
            migrated_any = true;
        }
    }

    if migrated_any {
        let path = legacy_fallback_path()?;
        fs::remove_file(path).map_err(|_| CryptoError::Storage)?;
        log::info!("Migrated legacy credentials into the OS credential store");
    }
    Ok(migrated_any)
}

fn get_credential_with<B: CredentialBackend>(
    backend: &B,
    name: &str,
) -> Result<Option<Zeroizing<String>>, CryptoError> {
    if let Some(value) = backend.get(KEYCHAIN_SERVICE, name)? {
        return Ok(Some(value));
    }

    // Releases before 2.7 used a different service identifier on some platforms.
    if let Some(value) = backend.get(LEGACY_KEYCHAIN_SERVICE, name)? {
        validate_legacy_credential_value(name, &value)?;
        backend.set(KEYCHAIN_SERVICE, name, &value)?;
        backend.delete(LEGACY_KEYCHAIN_SERVICE, name)?;
        return Ok(Some(value));
    }

    // Migration is opportunistic. A failure here means we could not import old
    // credentials — never that the caller may not read or create current ones.
    match migrate_legacy_credentials(backend) {
        Ok(true) => {
            if let Some(value) = backend.get(KEYCHAIN_SERVICE, name)? {
                return Ok(Some(value));
            }
        }
        Ok(false) => {}
        Err(error) => log::warn!("Legacy credential migration failed: {error}"),
    }
    Ok(None)
}

fn get_credential(name: &str) -> Result<Option<Zeroizing<String>>, CryptoError> {
    get_credential_with(&OS_CREDENTIALS, name)
}

fn store_credential(name: &str, value: &str) -> Result<(), CryptoError> {
    OS_CREDENTIALS.set(KEYCHAIN_SERVICE, name, value)
}

fn store_credential_if_missing_with<B: CredentialBackend>(
    backend: &B,
    name: &str,
    value: &str,
) -> Result<(), CryptoError> {
    if get_credential_with(backend, name)?.is_none() {
        backend.set(KEYCHAIN_SERVICE, name, value)?;
    }
    Ok(())
}

fn has_credential(name: &str) -> Result<bool, CryptoError> {
    Ok(get_credential(name)?.is_some())
}

fn delete_credential(name: &str) -> Result<(), CryptoError> {
    for service in [KEYCHAIN_SERVICE, LEGACY_KEYCHAIN_SERVICE] {
        OS_CREDENTIALS.delete(service, name)?;
    }
    Ok(())
}

fn rotate_encryption_key_with<B: CredentialBackend>(
    backend: &B,
    encoded: &str,
) -> Result<(), CryptoError> {
    let _ = decode_key(encoded)?;
    // A verified overwrite avoids the recovery gap created by delete-then-create.
    backend.set(KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME, encoded)?;
    // The stable entry now takes precedence. Failure to remove a stale legacy copy
    // must not make the UI retain token ciphertext encrypted by the previous key.
    if backend
        .delete(LEGACY_KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME)
        .is_err()
    {
        log::warn!("Unable to remove the legacy encryption-key entry after rotation");
    }
    Ok(())
}

fn validate_legacy_credential_value(name: &str, value: &str) -> Result<(), CryptoError> {
    match name {
        KEYCHAIN_KEY_NAME => {
            let _ = decode_key(value)?;
            Ok(())
        }
        KEYCHAIN_SYNC_PASSWORD => {
            if value.is_empty() || value.len() > MAX_PASSWORD_BYTES {
                Err(CryptoError::InvalidPassword)
            } else {
                Ok(())
            }
        }
        KEYCHAIN_SYNC_PATH => validate_sync_path(value),
        _ => Err(CryptoError::InvalidFormat),
    }
}

fn has_encryption_key_blocking() -> Result<bool, CryptoError> {
    has_credential(KEYCHAIN_KEY_NAME)
}

fn get_encryption_key() -> Result<Zeroizing<String>, CryptoError> {
    get_credential(KEYCHAIN_KEY_NAME)?.ok_or(CryptoError::MissingEncryptionKey)
}

fn ensure_encryption_key_blocking() -> Result<bool, CryptoError> {
    if has_credential(KEYCHAIN_KEY_NAME)? {
        return Ok(false);
    }

    // has_credential already tried to migrate. Reaching here with a legacy file
    // that still yields a key means that migration failed to write — minting a
    // fresh key now would orphan the real one and make every existing token
    // permanently unreadable. Fail loudly so the next attempt can migrate.
    if legacy_fallback_holds_encryption_key() {
        log::error!(
            "Refusing to create an encryption key while an unmigrated legacy key is present"
        );
        return Err(CryptoError::Keychain);
    }

    let key = Zeroizing::new(random_bytes::<KEY_LEN>()?);
    let encoded = Zeroizing::new(BASE64.encode(key.as_ref()));
    store_credential(KEYCHAIN_KEY_NAME, &encoded)?;
    Ok(true)
}

fn legacy_fallback_holds_encryption_key() -> bool {
    read_legacy_fallback_credentials()
        .is_some_and(|credentials| credentials.encryption_key.is_some())
}

fn reset_encryption_key_blocking() -> Result<(), CryptoError> {
    let key = Zeroizing::new(random_bytes::<KEY_LEN>()?);
    let encoded = Zeroizing::new(BASE64.encode(key.as_ref()));
    rotate_encryption_key_with(&OS_CREDENTIALS, &encoded)
}

fn encrypt_with_keychain_key_blocking(plaintext: String) -> Result<String, CryptoError> {
    let encoded = get_encryption_key()?;
    let key = decode_key(&encoded)?;
    let plaintext = Zeroizing::new(plaintext);
    Ok(encrypt_local(&plaintext, key.as_ref())?)
}

fn decrypt_with_keychain_key_blocking(ciphertext_base64: String) -> Result<String, CryptoError> {
    let encoded = get_encryption_key()?;
    let key = decode_key(&encoded)?;
    Ok(decrypt_local(&ciphertext_base64, key.as_ref())?)
}

fn encrypt_with_password_blocking(
    plaintext: String,
    password: String,
) -> Result<String, CryptoError> {
    let plaintext = Zeroizing::new(plaintext);
    let password = Zeroizing::new(password);
    Ok(encrypt_with_password_bytes(
        plaintext.as_bytes(),
        password.as_bytes(),
    )?)
}

fn decrypt_with_password_blocking(
    ciphertext_base64: String,
    password: String,
) -> Result<String, CryptoError> {
    let password = Zeroizing::new(password);
    Ok(decrypt_with_password_bytes(
        &ciphertext_base64,
        password.as_bytes(),
    )?)
}

fn get_sync_password() -> Result<Zeroizing<String>, CryptoError> {
    get_credential(KEYCHAIN_SYNC_PASSWORD)?.ok_or(CryptoError::Keychain)
}

fn encrypt_with_sync_password_blocking(plaintext: String) -> Result<String, CryptoError> {
    let plaintext = Zeroizing::new(plaintext);
    let password = get_sync_password()?;
    Ok(encrypt_with_password_bytes(
        plaintext.as_bytes(),
        password.as_bytes(),
    )?)
}

fn decrypt_with_sync_password_blocking(ciphertext_base64: String) -> Result<String, CryptoError> {
    let password = get_sync_password()?;
    Ok(decrypt_with_password_bytes(
        &ciphertext_base64,
        password.as_bytes(),
    )?)
}

fn store_sync_password_blocking(password: String) -> Result<(), CryptoError> {
    let password = Zeroizing::new(password);
    if !(8..=MAX_PASSWORD_BYTES).contains(&password.len()) {
        return Err(CryptoError::InvalidPassword);
    }
    store_credential(KEYCHAIN_SYNC_PASSWORD, &password)
}

fn migrate_legacy_frontend_credentials_blocking(
    encryption_key: Option<String>,
    sync_password: Option<String>,
    sync_path: Option<String>,
) -> Result<(), CryptoError> {
    let encryption_key = encryption_key.map(Zeroizing::new);
    let sync_password = sync_password.map(Zeroizing::new);

    // Validate the complete legacy payload before writing any part of it.
    if let Some(key) = encryption_key.as_deref() {
        let _ = decode_key(key)?;
    }
    if let Some(password) = sync_password.as_deref()
        && (password.is_empty() || password.len() > MAX_PASSWORD_BYTES)
    {
        return Err(CryptoError::InvalidPassword);
    }
    if let Some(path) = sync_path.as_deref() {
        validate_sync_path(path)?;
    }

    // Current OS-store values always take precedence over stale localStorage data.
    for (name, value) in [
        (
            KEYCHAIN_KEY_NAME,
            encryption_key.as_ref().map(|value| value.as_str()),
        ),
        (
            KEYCHAIN_SYNC_PASSWORD,
            sync_password.as_ref().map(|value| value.as_str()),
        ),
        (KEYCHAIN_SYNC_PATH, sync_path.as_deref()),
    ] {
        if let Some(value) = value {
            store_credential_if_missing_with(&OS_CREDENTIALS, name, value)?;
        }
    }
    Ok(())
}

fn has_sync_password_blocking() -> Result<bool, CryptoError> {
    has_credential(KEYCHAIN_SYNC_PASSWORD)
}

fn delete_sync_password_blocking() -> Result<(), CryptoError> {
    delete_credential(KEYCHAIN_SYNC_PASSWORD)
}

fn validate_sync_path(path: &str) -> Result<(), CryptoError> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') || !Path::new(path).is_absolute()
    {
        return Err(CryptoError::InvalidFormat);
    }
    Ok(())
}

pub(crate) fn get_sync_directory() -> Result<PathBuf, CryptoError> {
    let path = get_credential(KEYCHAIN_SYNC_PATH)?
        .map(|value| PathBuf::from(value.as_str()))
        .ok_or(CryptoError::Keychain)?;
    validate_sync_path(path.to_str().ok_or(CryptoError::InvalidFormat)?)?;
    Ok(path)
}

fn store_sync_path_blocking(path: String) -> Result<(), CryptoError> {
    validate_sync_path(&path)?;
    store_credential(KEYCHAIN_SYNC_PATH, &path)
}

fn get_sync_path_blocking() -> Result<String, CryptoError> {
    get_credential(KEYCHAIN_SYNC_PATH)?
        .map(|value| value.to_string())
        .ok_or(CryptoError::Keychain)
}

fn has_sync_path_blocking() -> Result<bool, CryptoError> {
    has_credential(KEYCHAIN_SYNC_PATH)
}

fn delete_sync_path_blocking() -> Result<(), CryptoError> {
    delete_credential(KEYCHAIN_SYNC_PATH)
}

/// Tauri runs synchronous commands on the main thread. Everything below touches
/// the OS credential store or runs a deliberately expensive KDF (Argon2id at
/// 64 MiB, PBKDF2 at 600k rounds), so running it there froze the UI for the
/// duration of every crypto call. Offload it like files.rs already does.
async fn offload<T, F>(work: F) -> Result<T, CryptoError>
where
    F: FnOnce() -> Result<T, CryptoError> + Send + 'static,
    T: Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|error| {
            // A join failure means the worker panicked or was cancelled — not that
            // the credential store failed, which is what Storage would imply.
            log::error!("A crypto worker task failed to complete: {error}");
            CryptoError::Internal
        })?
}

#[tauri::command]
pub async fn has_encryption_key() -> Result<bool, CryptoError> {
    offload(has_encryption_key_blocking).await
}

#[tauri::command]
pub async fn ensure_encryption_key() -> Result<bool, CryptoError> {
    offload(ensure_encryption_key_blocking).await
}

#[tauri::command]
pub async fn reset_encryption_key() -> Result<(), CryptoError> {
    offload(reset_encryption_key_blocking).await
}

#[tauri::command]
pub async fn encrypt_with_keychain_key(plaintext: String) -> Result<String, CryptoError> {
    offload(move || encrypt_with_keychain_key_blocking(plaintext)).await
}

#[tauri::command]
pub async fn decrypt_with_keychain_key(ciphertext_base64: String) -> Result<String, CryptoError> {
    offload(move || decrypt_with_keychain_key_blocking(ciphertext_base64)).await
}

#[tauri::command]
pub async fn encrypt_with_password(
    plaintext: String,
    password: String,
) -> Result<String, CryptoError> {
    offload(move || encrypt_with_password_blocking(plaintext, password)).await
}

#[tauri::command]
pub async fn decrypt_with_password(
    ciphertext_base64: String,
    password: String,
) -> Result<String, CryptoError> {
    offload(move || decrypt_with_password_blocking(ciphertext_base64, password)).await
}

#[tauri::command]
pub async fn encrypt_with_sync_password(plaintext: String) -> Result<String, CryptoError> {
    offload(move || encrypt_with_sync_password_blocking(plaintext)).await
}

#[tauri::command]
pub async fn decrypt_with_sync_password(ciphertext_base64: String) -> Result<String, CryptoError> {
    offload(move || decrypt_with_sync_password_blocking(ciphertext_base64)).await
}

#[tauri::command]
pub async fn store_sync_password(password: String) -> Result<(), CryptoError> {
    offload(move || store_sync_password_blocking(password)).await
}

#[tauri::command]
pub async fn migrate_legacy_frontend_credentials(
    encryption_key: Option<String>,
    sync_password: Option<String>,
    sync_path: Option<String>,
) -> Result<(), CryptoError> {
    offload(move || {
        migrate_legacy_frontend_credentials_blocking(encryption_key, sync_password, sync_path)
    })
    .await
}

#[tauri::command]
pub async fn has_sync_password() -> Result<bool, CryptoError> {
    offload(has_sync_password_blocking).await
}

#[tauri::command]
pub async fn delete_sync_password() -> Result<(), CryptoError> {
    offload(delete_sync_password_blocking).await
}

#[tauri::command]
pub async fn store_sync_path(path: String) -> Result<(), CryptoError> {
    offload(move || store_sync_path_blocking(path)).await
}

#[tauri::command]
pub async fn get_sync_path() -> Result<String, CryptoError> {
    offload(get_sync_path_blocking).await
}

#[tauri::command]
pub async fn has_sync_path() -> Result<bool, CryptoError> {
    offload(has_sync_path_blocking).await
}

#[tauri::command]
pub async fn delete_sync_path() -> Result<(), CryptoError> {
    offload(delete_sync_path_blocking).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct MemoryCredentialBackend {
        values: RefCell<HashMap<(String, String), String>>,
        unavailable: bool,
    }

    impl CredentialBackend for MemoryCredentialBackend {
        fn get(&self, service: &str, name: &str) -> Result<Option<Zeroizing<String>>, CryptoError> {
            if self.unavailable {
                return Err(CryptoError::Keychain);
            }
            Ok(self
                .values
                .borrow()
                .get(&(service.to_owned(), name.to_owned()))
                .cloned()
                .map(Zeroizing::new))
        }

        fn set(&self, service: &str, name: &str, value: &str) -> Result<(), CryptoError> {
            if self.unavailable {
                return Err(CryptoError::Keychain);
            }
            self.values
                .borrow_mut()
                .insert((service.to_owned(), name.to_owned()), value.to_owned());
            Ok(())
        }

        fn delete(&self, service: &str, name: &str) -> Result<(), CryptoError> {
            if self.unavailable {
                return Err(CryptoError::Keychain);
            }
            self.values
                .borrow_mut()
                .remove(&(service.to_owned(), name.to_owned()));
            Ok(())
        }
    }

    use keyring_core::api::{Credential, CredentialApi, CredentialStoreApi};
    use std::any::Any;
    use std::sync::{Barrier, Mutex};

    /// A Secret Service daemon: a session opened before its last restart is dead.
    #[derive(Default)]
    struct Daemon {
        state: Mutex<DaemonState>,
    }

    #[derive(Default)]
    struct DaemonState {
        secrets: HashMap<(String, String), Vec<u8>>,
        restarts: usize,
        connects: usize,
        down: bool,
        failing_reads: bool,
        dismisses_unlock: bool,
        unlock_prompts: usize,
        /// Holds dead-session reads until this many of them are in flight.
        dead_reads: Option<Arc<Barrier>>,
    }

    impl Daemon {
        fn holding_an_encryption_key(value: &str) -> Arc<Self> {
            let daemon = Arc::new(Self::default());
            daemon.state.lock().expect("state").secrets.insert(
                (KEYCHAIN_SERVICE.to_owned(), KEYCHAIN_KEY_NAME.to_owned()),
                value.as_bytes().to_vec(),
            );
            daemon
        }

        fn restart(&self) {
            self.state.lock().expect("state").restarts += 1;
        }

        fn set_down(&self, down: bool) {
            self.state.lock().expect("state").down = down;
        }

        fn fail_every_read(&self) {
            self.state.lock().expect("state").failing_reads = true;
        }

        fn dismiss_unlock_prompts(&self) {
            self.state.lock().expect("state").dismisses_unlock = true;
        }

        fn unlock_prompts(&self) -> usize {
            self.state.lock().expect("state").unlock_prompts
        }

        fn hold_dead_reads_until(&self, in_flight: usize) {
            self.state.lock().expect("state").dead_reads = Some(Arc::new(Barrier::new(in_flight)));
        }

        fn connects(&self) -> usize {
            self.state.lock().expect("state").connects
        }

        fn connector(
            self: &Arc<Self>,
        ) -> impl Fn() -> keyring_core::Result<Arc<CredentialStore>> + use<> {
            let daemon = Arc::clone(self);
            move || {
                let mut state = daemon.state.lock().expect("state");
                state.connects += 1;
                if state.down {
                    return Err(KeyringError::PlatformFailure("ServiceUnknown".into()));
                }
                let store: Arc<CredentialStore> = Arc::new(Session {
                    daemon: Arc::clone(&daemon),
                    opened_after: state.restarts,
                });
                Ok(store)
            }
        }
    }

    struct Session {
        daemon: Arc<Daemon>,
        opened_after: usize,
    }

    impl CredentialStoreApi for Session {
        fn vendor(&self) -> String {
            "fake".to_owned()
        }

        fn id(&self) -> String {
            "fake".to_owned()
        }

        fn build(
            &self,
            service: &str,
            user: &str,
            _: Option<&HashMap<&str, &str>>,
        ) -> keyring_core::Result<Entry> {
            Ok(Entry::new_with_credential(Arc::new(Item {
                daemon: Arc::clone(&self.daemon),
                opened_after: self.opened_after,
                key: (service.to_owned(), user.to_owned()),
            })))
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct Item {
        daemon: Arc<Daemon>,
        opened_after: usize,
        key: (String, String),
    }

    impl Item {
        fn live_state(&self) -> keyring_core::Result<std::sync::MutexGuard<'_, DaemonState>> {
            let state = self.daemon.state.lock().expect("state");
            if state.restarts != self.opened_after {
                let barrier = state.dead_reads.clone();
                drop(state);
                if let Some(barrier) = barrier {
                    barrier.wait();
                }
                return Err(KeyringError::PlatformFailure("NoSession".into()));
            }
            Ok(state)
        }
    }

    impl CredentialApi for Item {
        fn set_secret(&self, secret: &[u8]) -> keyring_core::Result<()> {
            self.live_state()?
                .secrets
                .insert(self.key.clone(), secret.to_vec());
            Ok(())
        }

        fn get_secret(&self) -> keyring_core::Result<Vec<u8>> {
            let mut state = self.live_state()?;
            if state.dismisses_unlock {
                state.unlock_prompts += 1;
                return Err(KeyringError::NoStorageAccess("prompt dismissed".into()));
            }
            if state.failing_reads {
                return Err(KeyringError::PlatformFailure("NoReply".into()));
            }
            state
                .secrets
                .get(&self.key)
                .cloned()
                .ok_or(KeyringError::NoEntry)
        }

        fn delete_credential(&self) -> keyring_core::Result<()> {
            self.live_state()?
                .secrets
                .remove(&self.key)
                .map(drop)
                .ok_or(KeyringError::NoEntry)
        }

        fn get_credential(&self) -> keyring_core::Result<Option<Arc<Credential>>> {
            Ok(None)
        }

        fn get_specifiers(&self) -> Option<(String, String)> {
            Some(self.key.clone())
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn read_key<C: Fn() -> keyring_core::Result<Arc<CredentialStore>>>(
        backend: &OsCredentialBackend<C>,
    ) -> Result<Option<String>, CryptoError> {
        Ok(get_credential_with(backend, KEYCHAIN_KEY_NAME)?.map(|value| value.to_string()))
    }

    #[test]
    fn a_keyring_daemon_restart_does_not_require_restarting_the_app() {
        let daemon = Daemon::holding_an_encryption_key("the-key");
        let backend = OsCredentialBackend::new(daemon.connector());
        assert_eq!(
            read_key(&backend).expect("first read"),
            Some("the-key".into())
        );

        daemon.restart();

        assert_eq!(
            read_key(&backend).expect("read after restart"),
            Some("the-key".into())
        );
        assert_eq!(daemon.connects(), 2);
    }

    #[test]
    fn a_daemon_that_is_down_at_first_use_is_reached_once_it_is_back() {
        let daemon = Daemon::holding_an_encryption_key("the-key");
        let backend = OsCredentialBackend::new(daemon.connector());
        daemon.set_down(true);
        assert!(matches!(read_key(&backend), Err(CryptoError::Keychain)));

        daemon.set_down(false);

        assert_eq!(
            read_key(&backend).expect("read once back"),
            Some("the-key".into())
        );
    }

    #[test]
    fn a_daemon_that_keeps_failing_is_reported_after_one_retry_not_as_a_missing_key() {
        let daemon = Daemon::holding_an_encryption_key("the-key");
        let backend = OsCredentialBackend::new(daemon.connector());
        daemon.fail_every_read();

        assert!(matches!(read_key(&backend), Err(CryptoError::Keychain)));
        assert_eq!(daemon.connects(), 2);
    }

    #[test]
    fn a_dismissed_unlock_prompt_is_not_asked_again() {
        let daemon = Daemon::holding_an_encryption_key("the-key");
        let backend = OsCredentialBackend::new(daemon.connector());
        daemon.dismiss_unlock_prompts();

        assert!(matches!(read_key(&backend), Err(CryptoError::Keychain)));
        assert_eq!(daemon.unlock_prompts(), 1);
        assert_eq!(daemon.connects(), 1);
    }

    #[test]
    fn reads_that_fail_together_after_a_restart_share_one_new_session() {
        let daemon = Daemon::holding_an_encryption_key("the-key");
        let backend = OsCredentialBackend::new(daemon.connector());
        read_key(&backend).expect("first read");
        daemon.restart();
        daemon.hold_dead_reads_until(2);

        std::thread::scope(|scope| {
            for read in [(), ()].map(|()| scope.spawn(|| read_key(&backend))) {
                assert_eq!(
                    read.join().expect("thread").expect("read"),
                    Some("the-key".into())
                );
            }
        });

        assert_eq!(daemon.connects(), 2);
    }

    #[test]
    fn credential_backend_failures_fail_closed() {
        let backend = MemoryCredentialBackend {
            unavailable: true,
            ..Default::default()
        };
        assert!(matches!(
            get_credential_with(&backend, KEYCHAIN_KEY_NAME),
            Err(CryptoError::Keychain)
        ));
    }

    #[test]
    fn an_undecryptable_legacy_credential_file_is_ignored() {
        // Keyed by username+hostname, so renaming the machine makes this file
        // permanently undecryptable. It must decode as "nothing to migrate" —
        // propagating the failure previously blocked every credential lookup,
        // which left the app unable to create an encryption key at all.
        // Deliberately does not touch the real file: it holds live credentials.
        assert!(decode_legacy_fallback_credentials("not-a-valid-ciphertext").is_none());
        assert!(decode_legacy_fallback_credentials("").is_none());
        assert!(decode_legacy_fallback_credentials(&"x".repeat(1024)).is_none());
    }

    #[test]
    fn an_unusable_legacy_file_still_allows_credential_lookups() {
        // Whatever the legacy file is doing, a lookup must report "no credential"
        // rather than an error, so ensure_encryption_key can go on to create one.
        let backend = MemoryCredentialBackend::default();
        assert!(matches!(
            get_credential_with(&backend, KEYCHAIN_KEY_NAME),
            Ok(None)
        ));
    }

    #[test]
    fn legacy_keychain_entry_is_moved_to_the_stable_service() {
        let backend = MemoryCredentialBackend::default();
        let legacy_value = BASE64.encode([0x33_u8; KEY_LEN]);
        backend
            .set(LEGACY_KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME, &legacy_value)
            .expect("mock write succeeds");
        assert_eq!(
            get_credential_with(&backend, KEYCHAIN_KEY_NAME)
                .expect("migration succeeds")
                .expect("credential exists")
                .as_str(),
            legacy_value
        );
        assert!(
            backend
                .get(LEGACY_KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME)
                .expect("mock read succeeds")
                .is_none()
        );
        assert!(
            backend
                .get(KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME)
                .expect("mock read succeeds")
                .is_some()
        );
    }

    #[test]
    fn legacy_frontend_migration_never_overwrites_a_current_key() {
        let backend = MemoryCredentialBackend::default();
        backend
            .set(KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME, "current-value")
            .expect("current key write succeeds");
        store_credential_if_missing_with(&backend, KEYCHAIN_KEY_NAME, "stale-value")
            .expect("migration succeeds");
        assert_eq!(
            backend
                .get(KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME)
                .expect("current key read succeeds")
                .expect("current key exists")
                .as_str(),
            "current-value"
        );
    }

    #[test]
    fn encryption_key_rotation_overwrites_before_legacy_cleanup() {
        let backend = MemoryCredentialBackend::default();
        let old_key = BASE64.encode([0x11_u8; KEY_LEN]);
        let new_key = BASE64.encode([0x22_u8; KEY_LEN]);
        backend
            .set(KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME, &old_key)
            .expect("current key write succeeds");
        backend
            .set(LEGACY_KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME, &old_key)
            .expect("legacy key write succeeds");

        rotate_encryption_key_with(&backend, &new_key).expect("rotation succeeds");

        assert_eq!(
            backend
                .get(KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME)
                .expect("current key read succeeds")
                .expect("current key exists")
                .as_str(),
            new_key
        );
        assert!(
            backend
                .get(LEGACY_KEYCHAIN_SERVICE, KEYCHAIN_KEY_NAME)
                .expect("legacy key read succeeds")
                .is_none()
        );
    }

    #[test]
    fn sync_path_validation_fails_closed() {
        assert!(validate_sync_path("../relative").is_err());
        assert!(validate_sync_path("").is_err());
        assert!(validate_sync_path("/absolute/path").is_ok());
    }
}
