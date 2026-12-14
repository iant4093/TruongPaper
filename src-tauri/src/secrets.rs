//! Single-entry OS Keychain JSON vault (`com.iantruong.truongpaper` / `vault`, pitfall #15).
//!
//! Every secret lives in ONE keychain item so macOS prompts for Keychain access at most once.
//! The [`Store`] trait keeps `cargo test` off the host keychain.

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

const SERVICE: &str = "com.iantruong.truongpaper";
const ACCOUNT: &str = "vault";
const ALLOWED_KEYS: &[&str] = &["steam_username", "steam_refresh_token"];

pub trait Store: Send + Sync {
    fn read(&self) -> Result<Option<String>, String>;
    fn write(&self, value: &str) -> Result<(), String>;
    fn clear(&self) -> Result<(), String>;
}

pub struct OsKeyring;

impl Store for OsKeyring {
    fn read(&self) -> Result<Option<String>, String> {
        let entry = keyring::Entry::new(SERVICE, ACCOUNT).map_err(|e| e.to_string())?;
        match entry.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn write(&self, value: &str) -> Result<(), String> {
        keyring::Entry::new(SERVICE, ACCOUNT)
            .map_err(|e| e.to_string())?
            .set_password(value)
            .map_err(|e| e.to_string())
    }

    fn clear(&self) -> Result<(), String> {
        match keyring::Entry::new(SERVICE, ACCOUNT)
            .map_err(|e| e.to_string())?
            .delete_credential()
        {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Why loading the vault failed, kept distinct so `put` can tell a corrupt entry
/// (decode failed after a successful read — safe to replace from an empty map) from a
/// failed read (denied/locked — must propagate, never clobber unreadable secrets).
/// Without the distinction `put` had to re-read the keychain to tell them apart,
/// prompting a second time on untrusted builds.
#[derive(Debug, Clone)]
enum LoadError {
    Read(String),
    Decode(String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Read(e) | LoadError::Decode(e) => f.write_str(e),
        }
    }
}

pub struct Vault<S: Store = OsKeyring> {
    store: S,
    /// The decoded vault, read from the keychain at most once per launch. macOS asks for the
    /// keychain password on every read by a build it hasn't been told to trust, so repeated
    /// reads (each menu bar refresh checks the Steam account) would show the prompt again
    /// and again. A failed read (for example "Deny") is cached too, so it is not retried.
    cache: Mutex<Option<Result<BTreeMap<String, String>, LoadError>>>,
}

impl<S: Store> Vault<S> {
    pub const fn new(store: S) -> Self {
        Self {
            store,
            cache: Mutex::new(None),
        }
    }

    fn validate_key(key: &str) -> Result<(), String> {
        if ALLOWED_KEYS.contains(&key) {
            Ok(())
        } else {
            Err(format!("Unsupported secret key: {key}"))
        }
    }

    fn decode(raw: Option<String>) -> Result<BTreeMap<String, String>, String> {
        match raw {
            None => Ok(BTreeMap::new()),
            Some(raw) if raw.trim().is_empty() => Ok(BTreeMap::new()),
            Some(raw) => {
                let map: BTreeMap<String, String> =
                    serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                // Stored data is allowlist-filtered too: unknown/legacy keys are dropped
                // here instead of being retained and re-serialized forever (they could
                // never be removed individually through `put`).
                Ok(map
                    .into_iter()
                    .filter(|(key, _)| ALLOWED_KEYS.contains(&key.as_str()))
                    .collect())
            }
        }
    }

    fn load_map(
        &self,
        cache: &mut Option<Result<BTreeMap<String, String>, LoadError>>,
    ) -> Result<BTreeMap<String, String>, LoadError> {
        cache
            .get_or_insert_with(|| match self.store.read() {
                Ok(raw) => Self::decode(raw).map_err(LoadError::Decode),
                Err(e) => Err(LoadError::Read(e)),
            })
            .clone()
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, String> {
        Self::validate_key(key)?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        Ok(self
            .load_map(&mut cache)
            .map_err(|e| e.to_string())?
            .remove(key))
    }

    pub fn put(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        Self::validate_key(key)?;
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        // A cached failed read must not block a fresh sign-in, so retry the read once here.
        if matches!(*cache, Some(Err(_))) {
            *cache = None;
        }
        // Reuse the load result (and its read/decode distinction) directly: a corrupt
        // (non-JSON) entry fails decode on every retry and would permanently block
        // sign-in, so start from an empty map — the write below replaces it. A genuine
        // read error still propagates so we never clobber unreadable secrets blindly.
        // No second keychain read, so an untrusted build is prompted at most once here.
        let mut map = match self.load_map(&mut cache) {
            Ok(map) => map,
            Err(LoadError::Decode(_)) => BTreeMap::new(),
            Err(LoadError::Read(err)) => return Err(err),
        };
        match value.map(str::trim).filter(|s| !s.is_empty()) {
            Some(v) => {
                map.insert(key.to_string(), v.to_string());
            }
            None => {
                map.remove(key);
            }
        }
        if map.is_empty() {
            self.store.clear()?;
        } else {
            let json = serde_json::to_string(&map).map_err(|e| e.to_string())?;
            self.store.write(&json)?;
        }
        *cache = Some(Ok(map));
        Ok(())
    }

    /// Deletes the whole vault item without reading it.
    pub fn clear_all(&self) -> Result<(), String> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        self.store.clear()?;
        *cache = Some(Ok(BTreeMap::new()));
        Ok(())
    }
}

pub static VAULT: LazyLock<Vault<OsKeyring>> = LazyLock::new(|| Vault::new(OsKeyring));

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemoryStore {
        value: Mutex<Option<String>>,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl Store for MemoryStore {
        fn read(&self) -> Result<Option<String>, String> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.value.lock().unwrap().clone())
        }
        fn write(&self, value: &str) -> Result<(), String> {
            *self.value.lock().unwrap() = Some(value.into());
            Ok(())
        }
        fn clear(&self) -> Result<(), String> {
            *self.value.lock().unwrap() = None;
            Ok(())
        }
    }

    #[test]
    fn stores_all_secrets_in_one_keychain_item() {
        let vault = Vault::new(MemoryStore::default());
        assert_eq!(vault.get("steam_username").unwrap(), None);
        vault.put("steam_username", Some("iantruong")).unwrap();
        vault.put("steam_refresh_token", Some("eyJ...")).unwrap();
        assert_eq!(
            vault.get("steam_username").unwrap().as_deref(),
            Some("iantruong")
        );
        let raw = vault.store.value.lock().unwrap().clone().unwrap();
        let map: BTreeMap<String, String> = serde_json::from_str(&raw).unwrap();
        assert_eq!(map.len(), 2);
        vault.put("steam_username", None).unwrap();
        vault.put("steam_refresh_token", None).unwrap();
        assert_eq!(*vault.store.value.lock().unwrap(), None);
    }

    #[test]
    fn rejects_unknown_keys_and_blank_values() {
        let vault = Vault::new(MemoryStore::default());
        assert!(vault.get("password").is_err());
        assert!(vault.put("password", Some("x")).is_err());
        vault.put("steam_username", Some("   ")).unwrap();
        assert_eq!(*vault.store.value.lock().unwrap(), None);
        // Blank-put on a seeded vault clears the existing value (not preserves).
        *vault.store.value.lock().unwrap() = Some(r#"{"steam_username":"ian"}"#.into());
        vault.put("steam_username", Some("   ")).unwrap();
        assert_eq!(*vault.store.value.lock().unwrap(), None);
        assert_eq!(vault.get("steam_username").unwrap(), None);
    }

    #[test]
    fn reads_the_keychain_once_per_launch() {
        let vault = Vault::new(MemoryStore::default());
        *vault.store.value.lock().unwrap() = Some(r#"{"steam_username":"ian"}"#.into());
        for _ in 0..5 {
            assert_eq!(vault.get("steam_username").unwrap().as_deref(), Some("ian"));
        }
        vault.put("steam_refresh_token", Some("t")).unwrap();
        assert_eq!(
            vault.get("steam_refresh_token").unwrap().as_deref(),
            Some("t")
        );
        assert_eq!(
            vault.store.reads.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
    }

    struct FailingStore {
        value: Mutex<Option<String>>,
        fail_write: std::sync::atomic::AtomicBool,
        fail_clear: std::sync::atomic::AtomicBool,
    }

    impl FailingStore {
        fn new(value: Option<String>) -> Self {
            Self {
                value: Mutex::new(value),
                fail_write: std::sync::atomic::AtomicBool::new(false),
                fail_clear: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    impl Store for FailingStore {
        fn read(&self) -> Result<Option<String>, String> {
            Ok(self.value.lock().unwrap().clone())
        }
        fn write(&self, value: &str) -> Result<(), String> {
            if self.fail_write.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("write failed".into());
            }
            *self.value.lock().unwrap() = Some(value.into());
            Ok(())
        }
        fn clear(&self) -> Result<(), String> {
            if self.fail_clear.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("clear failed".into());
            }
            *self.value.lock().unwrap() = None;
            Ok(())
        }
    }

    #[test]
    fn failed_write_and_clear_leave_the_cache_unchanged() {
        let vault = Vault::new(FailingStore::new(Some(
            r#"{"steam_username":"ian","unknown_legacy":"x"}"#.into(),
        )));
        // Unknown stored keys are filtered at decode.
        assert_eq!(vault.get("steam_username").unwrap().as_deref(), Some("ian"));
        vault
            .store
            .fail_write
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(vault.put("steam_refresh_token", Some("t")).is_err());
        // Cache unchanged: the failed write added nothing.
        assert_eq!(vault.get("steam_refresh_token").unwrap(), None);
        assert_eq!(vault.get("steam_username").unwrap().as_deref(), Some("ian"));
        vault
            .store
            .fail_clear
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(vault.clear_all().is_err());
        assert_eq!(vault.get("steam_username").unwrap().as_deref(), Some("ian"));
        vault
            .store
            .fail_clear
            .store(false, std::sync::atomic::Ordering::Relaxed);
        vault.clear_all().unwrap();
        assert_eq!(vault.get("steam_username").unwrap(), None);
    }

    #[test]
    fn put_replaces_a_corrupt_vault_entry_instead_of_failing_forever() {
        let vault = Vault::new(MemoryStore::default());
        *vault.store.value.lock().unwrap() = Some("not json at all {{{".into());
        // Reads still surface the corruption...
        assert!(vault.get("steam_username").is_err());
        // ...but a fresh sign-in (`put`) replaces the corrupt entry.
        // `put` clears the cached decode error and re-reads exactly once; it must not
        // fall back to a second read (a second keychain prompt on untrusted builds).
        assert_eq!(
            vault.store.reads.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        vault.put("steam_username", Some("ian")).unwrap();
        assert_eq!(
            vault.store.reads.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        assert_eq!(vault.get("steam_username").unwrap().as_deref(), Some("ian"));
        let raw = vault.store.value.lock().unwrap().clone().unwrap();
        let map: BTreeMap<String, String> = serde_json::from_str(&raw).unwrap();
        assert_eq!(map.get("steam_username").map(String::as_str), Some("ian"));
    }

    struct UnreadableStore {
        reads: std::sync::atomic::AtomicUsize,
    }

    impl Store for UnreadableStore {
        fn read(&self) -> Result<Option<String>, String> {
            self.reads
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err("keychain denied".into())
        }
        fn write(&self, _value: &str) -> Result<(), String> {
            panic!("a failed read must never clobber the vault blindly")
        }
        fn clear(&self) -> Result<(), String> {
            panic!("a failed read must never clobber the vault blindly")
        }
    }

    #[test]
    fn put_after_a_failed_read_reads_once_and_propagates() {
        let vault = Vault::new(UnreadableStore {
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        assert_eq!(vault.get("steam_username").unwrap_err(), "keychain denied");
        // Cached error is cleared for the fresh sign-in retry, which reads once
        // more and then propagates without a fallback re-read or a write.
        assert_eq!(
            vault.put("steam_username", Some("ian")).unwrap_err(),
            "keychain denied"
        );
        assert_eq!(
            vault.store.reads.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
    }

    #[test]
    fn keychain_identity_matches_spec() {
        assert_eq!(SERVICE, "com.iantruong.truongpaper");
        assert_eq!(ACCOUNT, "vault");
    }
}
