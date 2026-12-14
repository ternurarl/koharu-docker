use keyring_core::Entry;
use secrecy::{SecretBox, zeroize::Zeroize};
use serde::{Deserialize, Serialize, Serializer};
use std::sync::{Mutex, OnceLock};

pub use secrecy::{ExposeSecret, SerializableSecret};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct SecretString(SecretBox<SecretValue>);

impl Default for SecretString {
    fn default() -> Self {
        Self::from(String::new())
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(SecretBox::new(Box::new(SecretValue(value))))
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::from(value.to_owned())
    }
}

impl ExposeSecret<str> for SecretString {
    fn expose_secret(&self) -> &str {
        &self.0.expose_secret().0
    }
}

#[derive(Clone, Deserialize)]
#[serde(transparent)]
struct SecretValue(String);

impl Zeroize for SecretValue {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl secrecy::CloneableSecret for SecretValue {}

impl Serialize for SecretValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str("[REDACTED]")
    }
}

impl SerializableSecret for SecretValue {}

const SERVICE: &str = "koharu";

/// Set once the process has installed its credential store.
///
/// Stays empty when installation fails, so the next call tries again instead of
/// pinning every later credential read to one transient failure.
static CREDENTIAL_STORE: OnceLock<()> = OnceLock::new();
static CREDENTIAL_STORE_LOCK: Mutex<()> = Mutex::new(());

/// Rejects a credential that holds nothing but whitespace.
///
/// A blank value is not a configured secret: storing it would make a provider
/// report configured credentials it cannot use.
pub fn ensure_configured(value: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!value.trim().is_empty(), "secret must not be empty");
    Ok(())
}

/// Load a Koharu secret by key, returning `None` when no credential exists.
pub fn get(key: &str) -> anyhow::Result<Option<SecretString>> {
    let entry = entry(key)?;
    match entry.get_password() {
        Ok(value) => Ok(Some(SecretString::from(value))),
        Err(keyring_core::Error::NoEntry) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Store a Koharu secret by key. Blank secrets are rejected.
pub fn set(key: &str, secret: &SecretString) -> anyhow::Result<()> {
    ensure_configured(secret.expose_secret())?;
    entry(key)?.set_password(secret.expose_secret())?;
    Ok(())
}

/// Delete a Koharu secret by key. Missing credentials are treated as success.
pub fn delete(key: &str) -> anyhow::Result<()> {
    match entry(key)?.delete_credential() {
        Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn entry(key: &str) -> anyhow::Result<Entry> {
    install_credential_store(install_default_store)?;
    #[cfg(target_os = "linux")]
    let entry = Entry::new(SERVICE, key)?;
    #[cfg(not(target_os = "linux"))]
    let entry = keyring::Entry::new(SERVICE, key)?.inner;
    Ok(entry)
}

/// Installs the process-wide credential store once, retrying after a failure.
///
/// The successful installation is remembered; a failed one is not, so a
/// keyring that was briefly unavailable (a Linux session without keyutils, for
/// instance) can still be picked up by a later call.
fn install_credential_store(install: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
    if CREDENTIAL_STORE.get().is_some() {
        return Ok(());
    }
    let _install = CREDENTIAL_STORE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("credential store installation lock is poisoned"))?;
    if CREDENTIAL_STORE.get().is_some() {
        return Ok(());
    }
    install()?;
    let _ = CREDENTIAL_STORE.set(());
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_default_store() -> anyhow::Result<()> {
    let store = linux_keyutils_keyring_store::Store::new()
        .map_err(|error| anyhow::anyhow!("failed to initialize Linux Keyutils: {error}"))?;
    keyring_core::set_default_store(store);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_default_store() -> anyhow::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn blank_secrets_are_not_stored() {
        for value in ["", "   ", "\t\n"] {
            let error = set("blank", &SecretString::from(value)).unwrap_err();
            assert!(error.to_string().contains("must not be empty"));
        }
    }

    #[test]
    fn a_transient_install_failure_is_retried() {
        let attempts = AtomicUsize::new(0);
        let fail = || {
            attempts.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("keyutils is unavailable")
        };

        assert!(install_credential_store(fail).is_err());
        assert!(install_credential_store(fail).is_err());
        assert_eq!(attempts.load(Ordering::Relaxed), 2);

        install_credential_store(|| Ok(())).unwrap();
        install_credential_store(|| -> anyhow::Result<()> {
            panic!("the credential store is installed")
        })
        .unwrap();
    }
}
