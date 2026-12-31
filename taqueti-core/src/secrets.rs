//! Secrets — session tokens, keys — in the OS keyring, never plaintext.
//!
//! The keyring backend is the platform credential store (Linux: Secret
//! Service over D-Bus). [`MemorySecretStore`] exists for tests and must
//! never hold real credentials.

use std::collections::HashMap;
use std::sync::Mutex;

use thiserror::Error;

use crate::APP_IDENTIFIER;

/// A place secrets can be stored and retrieved.
pub trait SecretStore: Send + Sync {
    /// The stored value for `key`, or `None` when nothing is stored.
    fn get(&self, key: &str) -> Result<Option<String>, SecretsError>;

    /// Store `value` under `key`, replacing any previous value.
    fn set(&self, key: &str, value: &str) -> Result<(), SecretsError>;

    /// Remove `key`; deleting something that is not stored is fine.
    fn delete(&self, key: &str) -> Result<(), SecretsError>;
}

/// Keyring-backed store: one credential-store entry per key, scoped to a
/// service name.
pub struct KeyringStore {
    service: String,
}

impl KeyringStore {
    /// Store scoped to the given keyring service name.
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    /// Store for one profile's secrets.
    pub fn for_profile(profile: &str) -> Self {
        Self::new(format!("{APP_IDENTIFIER}.{profile}"))
    }

    fn entry(&self, key: &str) -> Result<keyring::Entry, keyring::Error> {
        keyring::Entry::new(&self.service, key)
    }
}

impl SecretStore for KeyringStore {
    fn get(&self, key: &str) -> Result<Option<String>, SecretsError> {
        match self.entry(key).and_then(|entry| entry.get_password()) {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(source) => Err(classify(key, source)),
        }
    }

    fn set(&self, key: &str, value: &str) -> Result<(), SecretsError> {
        self.entry(key)
            .and_then(|entry| entry.set_password(value))
            .map_err(|source| classify(key, source))
    }

    fn delete(&self, key: &str) -> Result<(), SecretsError> {
        match self.entry(key).and_then(|entry| entry.delete_credential()) {
            Ok(()) => Ok(()),
            Err(keyring::Error::NoEntry) => Ok(()),
            Err(source) => Err(classify(key, source)),
        }
    }
}

/// In-memory store — a test double for [`SecretStore`] consumers. It never
/// persists, so it must not hold real credentials.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    entries: Mutex<HashMap<String, String>>,
}

impl SecretStore for MemorySecretStore {
    fn get(&self, key: &str) -> Result<Option<String>, SecretsError> {
        Ok(self.entries.lock().unwrap().get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<(), SecretsError> {
        self.entries
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<(), SecretsError> {
        self.entries.lock().unwrap().remove(key);
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum SecretsError {
    /// The platform credential store is unreachable (no session bus, locked
    /// wallet). Retrying later may succeed.
    #[error("OS keyring is unavailable: {0}")]
    Unavailable(String),
    #[error("OS keyring operation failed for key {key:?}: {source}")]
    Keyring { key: String, source: keyring::Error },
}

fn classify(key: &str, source: keyring::Error) -> SecretsError {
    match source {
        // Store initialization or access failed: the keyring itself is the
        // problem, not anything about this key.
        keyring::Error::NoDefaultStore | keyring::Error::NoStorageAccess(_) => {
            SecretsError::Unavailable(source.to_string())
        }
        _ => SecretsError::Keyring {
            key: key.to_string(),
            source,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exercise_store(store: &dyn SecretStore) {
        assert_eq!(store.get("access_token").unwrap(), None);

        store.set("access_token", "s3cret").unwrap();
        assert_eq!(
            store.get("access_token").unwrap().as_deref(),
            Some("s3cret")
        );

        store.set("access_token", "s3cret-2").unwrap();
        assert_eq!(
            store.get("access_token").unwrap().as_deref(),
            Some("s3cret-2")
        );

        store.delete("access_token").unwrap();
        assert_eq!(store.get("access_token").unwrap(), None);

        // Deleting a key that was never stored must not fail.
        store.delete("never-existed").unwrap();
    }

    #[test]
    fn memory_store_round_trip() {
        exercise_store(&MemorySecretStore::default());
    }

    /// Requires a running platform credential store (Linux: a Secret Service
    /// on the session bus). Run locally: `cargo test -- --ignored`.
    #[ignore]
    #[test]
    fn keyring_store_round_trip() {
        // Unique service per run so parallel runs never collide.
        let service = format!("{APP_IDENTIFIER}.test.{}", std::process::id());
        exercise_store(&KeyringStore::new(service));
    }
}
