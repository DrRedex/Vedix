//! Secret storage, redaction, and runtime credential resolution (env & OS keychain).
//!
//! Plaintext API keys are never accepted in TOML/JSON configuration files and `SecretString`
//! redacts `Debug`, omits `Display`/`Serialize`, and zeroizes its buffer on drop.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use crate::error::{LlmError, LlmResult};

/// Memory-zeroized secret string that never exposes its value via `Debug`, `Display`, or `Serialize`.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    /// Wraps a raw secret string.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicitly accesses the underlying secret slice for outbound HTTP header construction.
    #[must_use]
    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    /// Returns `true` if the secret is empty or whitespace-only.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString([REDACTED])")
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

/// Declarative credential reference stored in configuration files.
///
/// Uses `deny_unknown_fields` so plaintext `api_key` keys in TOML/JSON fail fast at parse time.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CredentialSource {
    /// No authentication required (e.g., local Ollama / llama.cpp endpoint).
    #[default]
    None,
    /// Load secret at runtime from an environment variable.
    Env { var: String },
    /// Load secret at runtime from the OS keychain / secret service.
    Keychain { service: String, account: String },
}

/// Pluggable OS keychain backend trait.
pub trait KeychainBackend: Send + Sync {
    fn get_secret(&self, service: &str, account: &str) -> Result<Option<SecretString>, String>;
}

/// Default keychain backend backed by `keyring` when compiled with the `keychain` feature.
#[derive(Debug, Default)]
pub struct SystemKeychainBackend;

impl KeychainBackend for SystemKeychainBackend {
    #[cfg(feature = "keychain")]
    fn get_secret(&self, service: &str, account: &str) -> Result<Option<SecretString>, String> {
        let entry = keyring::Entry::new(service, account).map_err(|e| e.to_string())?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(SecretString::new(secret))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(err) => Err(err.to_string()),
        }
    }

    #[cfg(not(feature = "keychain"))]
    fn get_secret(&self, service: &str, account: &str) -> Result<Option<SecretString>, String> {
        Err(format!(
            "OS keychain lookup for `{service}/{account}` requires compiling `harness-llm` with the `keychain` feature or supplying a custom `KeychainBackend`"
        ))
    }
}

/// In-memory keychain backend useful for tests and sandboxed harnesses.
#[derive(Debug, Default)]
pub struct InMemoryKeychainBackend {
    entries: RwLock<HashMap<(String, String), SecretString>>,
}

impl InMemoryKeychainBackend {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(
        &self,
        service: impl Into<String>,
        account: impl Into<String>,
        secret: impl Into<String>,
    ) {
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(
                (service.into(), account.into()),
                SecretString::new(secret.into()),
            );
        }
    }
}

impl KeychainBackend for InMemoryKeychainBackend {
    fn get_secret(&self, service: &str, account: &str) -> Result<Option<SecretString>, String> {
        let guard = self
            .entries
            .read()
            .map_err(|_| "in-memory keychain lock poisoned".to_owned())?;
        Ok(guard
            .get(&(service.to_owned(), account.to_owned()))
            .cloned())
    }
}

/// Resolves a [`CredentialSource`] into a [`SecretString`] at request time.
pub trait SecretResolver: Send + Sync {
    fn resolve(&self, source: &CredentialSource) -> LlmResult<Option<SecretString>>;
}

/// Standard secret resolver reading process environment variables and an optional [`KeychainBackend`].
pub struct DefaultSecretResolver {
    keychain: Arc<dyn KeychainBackend>,
}

impl Default for DefaultSecretResolver {
    fn default() -> Self {
        Self {
            keychain: Arc::new(SystemKeychainBackend),
        }
    }
}

impl DefaultSecretResolver {
    #[must_use]
    pub fn with_keychain(keychain: Arc<dyn KeychainBackend>) -> Self {
        Self { keychain }
    }
}

impl SecretResolver for DefaultSecretResolver {
    fn resolve(&self, source: &CredentialSource) -> LlmResult<Option<SecretString>> {
        match source {
            CredentialSource::None => Ok(None),
            CredentialSource::Env { var } => {
                if var.trim().is_empty() {
                    return Err(LlmError::Secret(
                        "environment variable name in credential config cannot be empty".to_owned(),
                    ));
                }
                match std::env::var(var) {
                    Ok(val) if !val.trim().is_empty() => Ok(Some(SecretString::new(val))),
                    Ok(_) => Err(LlmError::Secret(format!(
                        "environment variable `{var}` is set but empty"
                    ))),
                    Err(_) => Err(LlmError::Secret(format!(
                        "required API credential environment variable `{var}` is not set"
                    ))),
                }
            }
            CredentialSource::Keychain { service, account } => {
                match self.keychain.get_secret(service, account) {
                    Ok(Some(secret)) if !secret.is_empty() => Ok(Some(secret)),
                    Ok(Some(_)) => Err(LlmError::Secret(format!(
                        "keychain entry `{service}/{account}` is empty"
                    ))),
                    Ok(None) => Err(LlmError::Secret(format!(
                        "keychain entry `{service}/{account}` was not found"
                    ))),
                    Err(err) => Err(LlmError::Secret(format!(
                        "failed to read keychain entry `{service}/{account}`: {err}"
                    ))),
                }
            }
        }
    }
}

/// Deterministic in-memory resolver for tests (avoids mutating process-global environment variables).
#[derive(Debug, Default)]
pub struct MapSecretResolver {
    env: HashMap<String, SecretString>,
    keychain: HashMap<(String, String), SecretString>,
}

impl MapSecretResolver {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_env(mut self, var: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(var.into(), SecretString::new(value.into()));
        self
    }

    #[must_use]
    pub fn with_keychain(
        mut self,
        service: impl Into<String>,
        account: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        self.keychain.insert(
            (service.into(), account.into()),
            SecretString::new(value.into()),
        );
        self
    }
}

impl SecretResolver for MapSecretResolver {
    fn resolve(&self, source: &CredentialSource) -> LlmResult<Option<SecretString>> {
        match source {
            CredentialSource::None => Ok(None),
            CredentialSource::Env { var } => self
                .env
                .get(var)
                .filter(|s| !s.is_empty())
                .cloned()
                .map(Some)
                .ok_or_else(|| {
                    LlmError::Secret(format!(
                        "required API credential environment variable `{var}` is not set"
                    ))
                }),
            CredentialSource::Keychain { service, account } => self
                .keychain
                .get(&(service.clone(), account.clone()))
                .filter(|s| !s.is_empty())
                .cloned()
                .map(Some)
                .ok_or_else(|| {
                    LlmError::Secret(format!(
                        "keychain entry `{service}/{account}` was not found"
                    ))
                }),
        }
    }
}
