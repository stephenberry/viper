//! Credentials saved by `/login` and deleted by `/logout`, kept in `auth.json` apart from the
//! shareable `models.json`.
//!
//! The file maps provider names to credentials and is written with owner-only permissions.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{ModelRegistry, agent_dir, save_login_to};

pub fn auth_path() -> PathBuf {
    agent_dir().join("auth.json")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Credential {
    ApiKey { key: String },
}

#[derive(Debug, Clone, Default)]
pub struct AuthStore {
    entries: BTreeMap<String, Credential>,
}

impl AuthStore {
    pub fn load() -> Result<AuthStore> {
        AuthStore::load_from(&auth_path())
    }

    pub fn load_from(path: &Path) -> Result<AuthStore> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let entries = serde_json::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
                Ok(AuthStore { entries })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(AuthStore::default()),
            Err(err) => Err(err).with_context(|| format!("could not read {}", path.display())),
        }
    }

    pub fn api_key(&self, provider: &str) -> Option<&str> {
        match self.entries.get(provider)? {
            Credential::ApiKey { key } => Some(key),
        }
    }

    pub fn set_api_key(&mut self, provider: &str, key: &str) {
        self.entries.insert(provider.to_string(), Credential::ApiKey { key: key.to_string() });
    }

    /// Remove the credentials of `provider`, or of every provider when `None`. Returns the
    /// providers that had any.
    pub fn remove(&mut self, provider: Option<&str>) -> Vec<String> {
        match provider {
            Some(name) => self.entries.remove_entry(name).into_iter().map(|(name, _)| name).collect(),
            None => std::mem::take(&mut self.entries).into_keys().collect(),
        }
    }

    /// Write atomically through a temporary file created with owner-only permissions, so the
    /// keys are never readable by others, even briefly. An empty store deletes the file.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if self.entries.is_empty() {
            return match std::fs::remove_file(path) {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    Err(err).with_context(|| format!("could not delete {}", path.display()))
                }
                _ => Ok(()),
            };
        }
        let dir = path.parent().context("auth path has no parent directory")?;
        std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
        let temp = dir.join(format!(".auth.json.{}.tmp", std::process::id()));
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&temp)?;
            file.write_all((serde_json::to_string_pretty(&self.entries)? + "\n").as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result.with_context(|| format!("could not write {}", path.display()))
    }
}

/// `/login`: save `key` for `provider` in the auth.json at `auth_path`, and its base URL when given
/// in the models.json at `models_path`. Returns the models to use from now on, in which the key
/// replaces one given with `--api-key`. On failure the previously saved key is kept.
pub fn login(
    auth_path: &Path,
    models_path: &Path,
    current: &ModelRegistry,
    provider: &str,
    key: &str,
    base_url: Option<&str>,
) -> Result<ModelRegistry> {
    let previous = AuthStore::load_from(auth_path)?;
    let mut auth = previous.clone();
    auth.set_api_key(provider, key);
    let mut current = current.clone();
    current.forget_key_override(Some(provider));
    // Find out whether models.json is valid before saving anything.
    current.reload_from(models_path, &auth)?;

    auth.save_to(auth_path)?;
    if let Err(err) = save_login_to(models_path, provider, base_url) {
        return Err(match previous.save_to(auth_path) {
            Ok(()) => err,
            Err(undo) => err.context(format!("the key is still in {} ({undo:#})", auth_path.display())),
        });
    }
    current.reload_from(models_path, &auth)
}

/// What a logout did.
pub struct Logout {
    /// The models to use from now on, without the deleted keys.
    pub registry: ModelRegistry,
    /// The providers whose saved key was deleted.
    pub removed: Vec<String>,
    /// The provider whose `--api-key` key is no longer used.
    pub forgotten_override: Option<String>,
    /// Why models.json could not be read. `registry` then holds the models as they were, and may
    /// lack keys set in the environment or models.json.
    pub models_error: Option<anyhow::Error>,
}

/// `/logout`: delete the key saved for `provider`, or every saved key when `None`, from the
/// auth.json at `auth_path`, and forget such a key given with `--api-key`. A models.json that
/// cannot be read does not prevent it. On failure nothing is deleted.
pub fn logout(auth_path: &Path, models_path: &Path, current: &ModelRegistry, provider: Option<&str>) -> Result<Logout> {
    let mut auth = AuthStore::load_from(auth_path)?;
    let removed = auth.remove(provider);
    if !removed.is_empty() {
        auth.save_to(auth_path)?;
    }
    let mut current = current.clone();
    let forgotten_override = current.forget_key_override(provider);
    let (registry, models_error) = match current.reload_from(models_path, &auth) {
        Ok(registry) => (registry, None),
        Err(err) => {
            current.drop_literal_keys(provider);
            (current, Some(err))
        }
    };
    Ok(Logout { registry, removed, forgotten_override, models_error })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigValue;

    /// An agent directory where keys are saved for the providers `a` and `b`, and the registry
    /// loaded from it.
    struct Fixture {
        _dir: tempfile::TempDir,
        auth: PathBuf,
        models: PathBuf,
        registry: ModelRegistry,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let (auth, models) = (dir.path().join("auth.json"), dir.path().join("models.json"));
            let providers = r#"{"providers": {
                "a": {"baseUrl": "http://a", "models": [{"id": "m"}]},
                "b": {"baseUrl": "http://b", "apiKey": "$VIPER_TEST_UNSET_KEY"}
            }}"#;
            std::fs::write(&models, providers).unwrap();
            let mut store = AuthStore::default();
            store.set_api_key("a", "sk-a");
            store.set_api_key("b", "sk-b");
            store.save_to(&auth).unwrap();
            let empty = ModelRegistry::from_models(Vec::new());
            let registry = empty.reload_from(&models, &store).unwrap();
            Fixture { _dir: dir, auth, models, registry }
        }

        fn login(&self, provider: &str, key: &str, base_url: Option<&str>) -> Result<ModelRegistry> {
            login(&self.auth, &self.models, &self.registry, provider, key, base_url)
        }

        fn logout(&self, provider: Option<&str>) -> Result<Logout> {
            logout(&self.auth, &self.models, &self.registry, provider)
        }

        fn saved(&self, provider: &str) -> Option<String> {
            AuthStore::load_from(&self.auth).unwrap().api_key(provider).map(str::to_string)
        }

        /// Make every write of auth.json fail, on any platform and for any user: a directory is in
        /// the way of its temporary file.
        fn block_saving_keys(&self) {
            std::fs::create_dir(self.auth.with_file_name(format!(".auth.json.{}.tmp", std::process::id()))).unwrap();
        }
    }

    fn key(registry: &ModelRegistry, provider: &str) -> Option<ConfigValue> {
        registry.provider_model(provider).unwrap().api_key.clone()
    }

    fn literal(key: &str) -> Option<ConfigValue> {
        Some(ConfigValue::Literal(key.into()))
    }

    #[test]
    fn logout_deletes_every_saved_key_and_stops_using_them() {
        let mut fixture = Fixture::new();
        fixture.registry.override_api_key("a", "sk-cli");
        let logout = fixture.logout(None).unwrap();
        assert!(!fixture.auth.exists());
        assert_eq!(logout.removed, ["a", "b"]);
        assert_eq!(logout.forgotten_override.as_deref(), Some("a"));
        assert!(logout.models_error.is_none());
        assert_eq!(key(&logout.registry, "a"), None);
        assert_eq!(key(&logout.registry, "b"), Some(ConfigValue::Env("VIPER_TEST_UNSET_KEY".into())));
        // A later reload, as after a model sync, does not bring the keys back.
        let reloaded = logout.registry.reload_from(&fixture.models, &AuthStore::load_from(&fixture.auth).unwrap());
        assert_eq!(key(&reloaded.unwrap(), "a"), None);
    }

    #[test]
    fn logout_of_one_provider_leaves_the_others_alone() {
        let mut fixture = Fixture::new();
        fixture.registry.override_api_key("a", "sk-cli");
        for (provider, removed) in [("unknown", vec![]), ("b", vec!["b"])] {
            let logout = fixture.logout(Some(provider)).unwrap();
            assert_eq!(logout.removed, removed);
            assert_eq!(logout.forgotten_override, None);
            assert_eq!(key(&logout.registry, "a"), literal("sk-cli"));
        }
        assert_eq!((fixture.saved("a").as_deref(), fixture.saved("b")), (Some("sk-a"), None));

        let logout = fixture.logout(Some("a")).unwrap();
        assert_eq!(logout.forgotten_override.as_deref(), Some("a"));
        assert_eq!(key(&logout.registry, "a"), None);
    }

    #[test]
    fn logout_works_with_a_broken_models_json() {
        let fixture = Fixture::new();
        std::fs::write(&fixture.models, "{ not json").unwrap();
        let logout = fixture.logout(Some("b")).unwrap();
        assert!(logout.models_error.is_some());
        assert_eq!((key(&logout.registry, "a"), key(&logout.registry, "b")), (literal("sk-a"), None));
        assert_eq!((fixture.saved("a").as_deref(), fixture.saved("b")), (Some("sk-a"), None));

        let logout = fixture.logout(None).unwrap();
        assert!(!fixture.auth.exists());
        assert_eq!((key(&logout.registry, "a"), key(&logout.registry, "b")), (None, None));
    }

    #[test]
    fn a_failed_logout_deletes_nothing() {
        let fixture = Fixture::new();
        fixture.block_saving_keys();
        assert!(fixture.logout(Some("a")).is_err());
        assert_eq!(fixture.saved("a").as_deref(), Some("sk-a"));
    }

    #[test]
    fn login_replaces_the_key_and_only_its_own_override() {
        let mut fixture = Fixture::new();
        fixture.registry.override_api_key("a", "sk-cli");
        let registry = fixture.login("b", "sk-new", Some("http://new")).unwrap();
        assert_eq!((key(&registry, "a"), key(&registry, "b")), (literal("sk-cli"), literal("sk-new")));
        assert_eq!(registry.provider_model("b").unwrap().base_url, "http://new");
        assert_eq!(fixture.saved("b").as_deref(), Some("sk-new"));

        let registry = fixture.login("a", "sk-newer", None).unwrap();
        assert_eq!(key(&registry, "a"), literal("sk-newer"));
    }

    #[test]
    fn a_failed_login_keeps_the_previous_key() {
        let fixture = Fixture::new();
        // Not JSON; JSON with an unknown field; and read as having no providers, but not updatable.
        for models in ["{ not json", r#"{"providers": {"a": {"unknown": 1}}}"#, "[]"] {
            std::fs::write(&fixture.models, models).unwrap();
            assert!(fixture.login("a", "sk-new", None).is_err());
            assert!(fixture.login("fresh", "sk-new", None).is_err());
            assert_eq!((fixture.saved("a").as_deref(), fixture.saved("fresh")), (Some("sk-a"), None), "{models}");
        }
    }

    #[test]
    fn round_trips_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        assert_eq!(AuthStore::load_from(&path).unwrap().api_key("gateway"), None);

        let mut store = AuthStore::default();
        store.set_api_key("gateway", "sk-test");
        store.save_to(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""type": "api_key""#));
        assert_eq!(AuthStore::load_from(&path).unwrap().api_key("gateway"), Some("sk-test"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn removes_one_provider_or_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let mut store = AuthStore::default();
        for provider in ["a", "b", "c"] {
            store.set_api_key(provider, &format!("sk-{provider}"));
        }
        store.save_to(&path).unwrap();

        assert_eq!(store.remove(Some("missing")), Vec::<String>::new());
        assert_eq!(store.remove(Some("b")), ["b"]);
        store.save_to(&path).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("sk-b"));
        let mut store = AuthStore::load_from(&path).unwrap();
        assert_eq!((store.api_key("a"), store.api_key("b")), (Some("sk-a"), None));

        assert_eq!(store.remove(None), ["a", "c"]);
        store.save_to(&path).unwrap();
        assert!(!path.exists());
        // Nothing is left to delete the second time.
        store.save_to(&path).unwrap();
    }
}
