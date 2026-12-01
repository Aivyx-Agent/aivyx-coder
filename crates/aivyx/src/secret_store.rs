//! The coder's secret store: bindings in `<config_dir>/secrets.toml`, values
//! in the OS keyring (service `aivyx-coder`). Where no keyring is reachable
//! (or `AIVYX_CODER_SECRETS=file`), values go to an owner-only
//! `<state_dir>/secrets.vault` instead. Both files are written 0600 via a
//! temp file + rename, so a reader never sees a half-written file and the
//! mode is set at creation, as `aivyx-config` does for `config.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aivyx_secrets::store::{check_new, now_ms};
use aivyx_secrets::{Binding, SecretInfo, SecretStore, SecretValue, StoreError};
use serde::{Deserialize, Serialize};

const SERVICE: &str = "aivyx-coder";
const PROBE_NAME: &str = ".probe";
const META_FILE: &str = "secrets.toml";
const VAULT_FILE: &str = "secrets.vault";

/// Where secret values live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Keyring,
    File,
}

/// Pure selection from the `AIVYX_CODER_SECRETS` value: `file` forces the
/// owner-only file; anything else leaves the keyring to be probed.
fn forced_mode(env_value: Option<&str>) -> Option<Mode> {
    match env_value.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("file") => Some(Mode::File),
        _ => None,
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Meta {
    binding: Binding,
    created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_used: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MetaFile {
    #[serde(default)]
    secret: BTreeMap<String, Meta>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct VaultFile(BTreeMap<String, String>);

struct Inner {
    meta_path: PathBuf,
    vault_path: PathBuf,
    mode: Mode,
    /// Serialises read-modify-write cycles on the two files.
    lock: std::sync::Mutex<()>,
}

pub struct CoderSecretStore {
    inner: Arc<Inner>,
}

impl CoderSecretStore {
    /// Opens the store, probing the OS keyring; falls back to the file vault
    /// when it is unusable. The note (if any) is for the operator at startup.
    pub fn open(config_dir: &Path, state_dir: &Path) -> (Self, Option<String>) {
        let env = std::env::var("AIVYX_CODER_SECRETS").ok();
        let mode = match forced_mode(env.as_deref()) {
            Some(m) => m,
            None if probe_keyring() => Mode::Keyring,
            None => Mode::File,
        };
        let store = Self::with_mode(config_dir, state_dir, mode);
        let note = (mode == Mode::File).then(|| {
            format!(
                "No OS keyring here: secrets are kept in {} (owner-only file).",
                store.inner.vault_path.display()
            )
        });
        (store, note)
    }

    /// File-backed values only: tests, and `AIVYX_CODER_SECRETS=file`.
    pub fn file_only(config_dir: &Path, state_dir: &Path) -> Self {
        Self::with_mode(config_dir, state_dir, Mode::File)
    }

    fn with_mode(config_dir: &Path, state_dir: &Path, mode: Mode) -> Self {
        CoderSecretStore {
            inner: Arc::new(Inner {
                meta_path: config_dir.join(META_FILE),
                vault_path: state_dir.join(VAULT_FILE),
                mode,
                lock: std::sync::Mutex::new(()),
            }),
        }
    }

    async fn blocking<T, F>(&self, f: F) -> Result<T, StoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Inner) -> Result<T, StoreError> + Send + 'static,
    {
        let inner = Arc::clone(&self.inner);
        tokio::task::spawn_blocking(move || {
            let _guard = inner.lock.lock().unwrap_or_else(|e| e.into_inner());
            f(&inner)
        })
        .await
        .map_err(|e| backend(format!("secret store task failed: {e}")))?
    }
}

fn backend(msg: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(msg.to_string())
}

/// Write, read back and delete a probe entry; any failure means no keyring.
fn probe_keyring() -> bool {
    let Ok(entry) = keyring::Entry::new(SERVICE, PROBE_NAME) else {
        return false;
    };
    if entry.set_password("probe-value").is_err() {
        return false;
    }
    let read_ok = matches!(entry.get_password(), Ok(v) if v == "probe-value");
    let deleted = entry.delete_credential().is_ok();
    read_ok && deleted
}

fn read_text(path: &Path) -> Result<Option<String>, StoreError> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(backend(format!("reading {}: {e}", path.display()))),
    }
}

fn read_meta(path: &Path) -> Result<MetaFile, StoreError> {
    match read_text(path)? {
        None => Ok(MetaFile::default()),
        Some(t) => toml::from_str(&t)
            .map_err(|e| backend(format!("{} is not valid: {e}", path.display()))),
    }
}

fn write_meta(path: &Path, meta: &MetaFile) -> Result<(), StoreError> {
    let text = toml::to_string_pretty(meta).map_err(backend)?;
    write_private(path, &text)
}

fn read_vault(path: &Path) -> Result<VaultFile, StoreError> {
    match read_text(path)? {
        None => Ok(VaultFile::default()),
        Some(t) => toml::from_str(&t)
            .map_err(|e| backend(format!("{} is not valid: {e}", path.display()))),
    }
}

fn write_vault(path: &Path, vault: &VaultFile) -> Result<(), StoreError> {
    let text = toml::to_string_pretty(vault).map_err(backend)?;
    write_private(path, &text)
}

/// Writes `text` to `path` owner-only: a 0600 temp file in the same
/// directory, synced, then renamed over the target.
fn write_private(path: &Path, text: &str) -> Result<(), StoreError> {
    let err = |e: std::io::Error| backend(format!("writing {}: {e}", path.display()));
    let parent = path
        .parent()
        .ok_or_else(|| backend(format!("{} has no parent directory", path.display())))?;
    fs::create_dir_all(parent).map_err(err)?;
    let tmp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("secrets"),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(err)?
    };
    #[cfg(not(unix))]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(err)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(err(e));
    }
    Ok(())
}

fn keyring_entry(name: &str) -> Result<keyring::Entry, StoreError> {
    keyring::Entry::new(SERVICE, name).map_err(|e| backend(format!("OS keyring: {e}")))
}

impl Inner {
    fn put_value(&self, name: &str, value: &str) -> Result<(), StoreError> {
        match self.mode {
            Mode::Keyring => keyring_entry(name)?
                .set_password(value)
                .map_err(|e| backend(format!("OS keyring: {e}"))),
            Mode::File => {
                let mut vault = read_vault(&self.vault_path)?;
                vault.0.insert(name.to_string(), value.to_string());
                write_vault(&self.vault_path, &vault)
            }
        }
    }

    fn get_value(&self, name: &str) -> Result<Option<String>, StoreError> {
        match self.mode {
            Mode::Keyring => match keyring_entry(name)?.get_password() {
                Ok(v) => Ok(Some(v)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(backend(format!("OS keyring: {e}"))),
            },
            Mode::File => Ok(read_vault(&self.vault_path)?.0.remove(name)),
        }
    }

    fn delete_value(&self, name: &str) -> Result<(), StoreError> {
        match self.mode {
            Mode::Keyring => match keyring_entry(name)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(backend(format!("OS keyring: {e}"))),
            },
            Mode::File => {
                let mut vault = read_vault(&self.vault_path)?;
                if vault.0.remove(name).is_some() {
                    write_vault(&self.vault_path, &vault)?;
                }
                Ok(())
            }
        }
    }
}

fn info(name: &str, m: &Meta) -> SecretInfo {
    SecretInfo {
        name: name.to_string(),
        binding: m.binding.clone(),
        created_at: m.created_at,
        last_used: m.last_used,
    }
}

#[async_trait::async_trait]
impl SecretStore for CoderSecretStore {
    async fn list(&self) -> Result<Vec<SecretInfo>, StoreError> {
        self.blocking(|i| {
            let meta = read_meta(&i.meta_path)?;
            Ok(meta.secret.iter().map(|(n, m)| info(n, m)).collect())
        })
        .await
    }

    async fn get(&self, name: &str) -> Result<Option<(SecretInfo, SecretValue)>, StoreError> {
        let name = name.to_string();
        self.blocking(move |i| {
            let meta = read_meta(&i.meta_path)?;
            let Some(m) = meta.secret.get(&name) else {
                return Ok(None);
            };
            let Some(value) = i.get_value(&name)? else {
                return Err(backend(format!(
                    "secret `{name}` is listed but its value is missing"
                )));
            };
            Ok(Some((info(&name, m), SecretValue::new(value)?)))
        })
        .await
    }

    async fn set(
        &self,
        name: &str,
        value: SecretValue,
        binding: Binding,
    ) -> Result<(), StoreError> {
        check_new(name, &binding)?;
        let name = name.to_string();
        self.blocking(move |i| {
            let mut meta = read_meta(&i.meta_path)?;
            // Value first: a failure here leaves no listed-but-empty secret.
            i.put_value(&name, value.expose())?;
            let created_at = meta.secret.get(&name).map_or_else(now_ms, |m| m.created_at);
            meta.secret.insert(
                name,
                Meta {
                    binding,
                    created_at,
                    last_used: None,
                },
            );
            write_meta(&i.meta_path, &meta)
        })
        .await
    }

    async fn bind(&self, name: &str, binding: Binding) -> Result<(), StoreError> {
        binding.validate()?;
        let name = name.to_string();
        self.blocking(move |i| {
            let mut meta = read_meta(&i.meta_path)?;
            let m = meta
                .secret
                .get_mut(&name)
                .ok_or_else(|| StoreError::NotFound(name.clone()))?;
            m.binding = binding;
            write_meta(&i.meta_path, &meta)
        })
        .await
    }

    async fn remove(&self, name: &str) -> Result<bool, StoreError> {
        let name = name.to_string();
        self.blocking(move |i| {
            let mut meta = read_meta(&i.meta_path)?;
            let existed = meta.secret.remove(&name).is_some();
            if existed {
                write_meta(&i.meta_path, &meta)?;
            }
            i.delete_value(&name)?;
            Ok(existed)
        })
        .await
    }

    async fn touch(&self, name: &str) -> Result<(), StoreError> {
        let name = name.to_string();
        self.blocking(move |i| {
            let mut meta = read_meta(&i.meta_path)?;
            if let Some(m) = meta.secret.get_mut(&name) {
                m.last_used = Some(now_ms());
                write_meta(&i.meta_path, &meta)?;
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind_to(tool: &str) -> Binding {
        Binding {
            tools: vec![tool.to_string()],
            ..Default::default()
        }
    }

    fn store() -> (tempfile::TempDir, CoderSecretStore) {
        let dir = tempfile::tempdir().unwrap();
        let s = CoderSecretStore::file_only(&dir.path().join("cfg"), &dir.path().join("state"));
        (dir, s)
    }

    #[tokio::test]
    async fn set_get_list_bind_touch_remove_round_trip() {
        let (_d, s) = store();
        let v = SecretValue::new("hunter22".into()).unwrap();
        s.set("api-key", v, bind_to("fetch")).await.unwrap();
        let (info, v) = s.get("api-key").await.unwrap().unwrap();
        assert_eq!(info.name, "api-key");
        assert_eq!(info.binding, bind_to("fetch"));
        assert_eq!(v.expose(), "hunter22");
        assert!(s.get("nope").await.unwrap().is_none());

        s.bind("api-key", bind_to("shell")).await.unwrap();
        s.touch("api-key").await.unwrap();
        let list = s.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].binding, bind_to("shell"));
        assert!(list[0].last_used.is_some());
        let created = list[0].created_at;

        // Replacing keeps created_at.
        let v2 = SecretValue::new("another-value".into()).unwrap();
        s.set("api-key", v2, bind_to("shell")).await.unwrap();
        let (info, v) = s.get("api-key").await.unwrap().unwrap();
        assert_eq!(info.created_at, created);
        assert_eq!(v.expose(), "another-value");

        assert!(s.remove("api-key").await.unwrap());
        assert!(!s.remove("api-key").await.unwrap());
        assert!(s.list().await.unwrap().is_empty());
        assert!(matches!(
            s.bind("api-key", bind_to("x")).await,
            Err(StoreError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn invalid_names_and_bindings_are_refused() {
        let (_d, s) = store();
        let v = || SecretValue::new("hunter22".into()).unwrap();
        assert!(matches!(
            s.set("Bad Name", v(), bind_to("t")).await,
            Err(StoreError::InvalidName(_))
        ));
        assert!(matches!(
            s.set("ok", v(), Binding::default()).await,
            Err(StoreError::Binding(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn both_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (d, s) = store();
        let v = SecretValue::new("hunter22".into()).unwrap();
        s.set("api-key", v, bind_to("fetch")).await.unwrap();
        for p in [d.path().join("cfg/secrets.toml"), d.path().join("state/secrets.vault")] {
            let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", p.display());
        }
        s.touch("api-key").await.unwrap();
        let mode = fs::metadata(d.path().join("cfg/secrets.toml")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn list_never_contains_a_value() {
        let (d, s) = store();
        let v = SecretValue::new("s3cr3t-value".into()).unwrap();
        s.set("api-key", v, bind_to("fetch")).await.unwrap();
        let listed = format!("{:?}", s.list().await.unwrap());
        assert!(!listed.contains("s3cr3t-value"));
        let meta = fs::read_to_string(d.path().join("cfg/secrets.toml")).unwrap();
        assert!(!meta.contains("s3cr3t-value"));
    }

    #[tokio::test]
    async fn a_corrupt_secrets_toml_is_a_backend_error() {
        let (d, s) = store();
        fs::create_dir_all(d.path().join("cfg")).unwrap();
        fs::write(d.path().join("cfg/secrets.toml"), "this is [not toml").unwrap();
        assert!(matches!(s.list().await, Err(StoreError::Backend(_))));
        let v = SecretValue::new("hunter22".into()).unwrap();
        assert!(matches!(
            s.set("k", v, bind_to("t")).await,
            Err(StoreError::Backend(_))
        ));
    }

    #[test]
    fn the_env_value_file_forces_file_mode() {
        assert_eq!(forced_mode(Some("file")), Some(Mode::File));
        assert_eq!(forced_mode(Some(" FILE ")), Some(Mode::File));
        assert_eq!(forced_mode(Some("keyring")), None);
        assert_eq!(forced_mode(Some("")), None);
        assert_eq!(forced_mode(None), None);
    }
}
