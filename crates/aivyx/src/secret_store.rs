//! The coder's secret store: bindings in `<config_dir>/secrets.toml`, values
//! in the OS keyring (service `aivyx-coder`). Where no keyring is reachable
//! (or `AIVYX_CODER_SECRETS=file`), values go to an owner-only
//! `<state_dir>/secrets.vault` instead. Both files are written 0600 via a
//! temp file + rename, so a reader never sees a half-written file and the
//! mode is set at creation, as `aivyx-config` does for `config.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::locked_file::{FileLock, write_private};
use aivyx_secrets::store::{check_new, now_ms};
use aivyx_secrets::{Binding, SecretInfo, SecretStore, SecretValue, StoreError};
use keyring_core::{CredentialStore, Entry};
use serde::{Deserialize, Serialize};

const SERVICE: &str = "aivyx-coder";
const PROBE_NAME: &str = ".probe";
const META_FILE: &str = "secrets.toml";
const VAULT_FILE: &str = "secrets.vault";
const LOCK_FILE: &str = ".secrets.lock";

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

/// The one-time note for the operator when values go to the file: names the
/// cause, so a deliberate choice isn't reported as a missing keyring.
fn file_mode_note(forced: bool, vault_path: &Path) -> String {
    let path = vault_path.display();
    if forced {
        format!(
            "`AIVYX_CODER_SECRETS=file`: secret values are kept in {path} (owner-only file, not encrypted)."
        )
    } else {
        format!(
            "No usable OS keyring: secret values are kept in {path} (owner-only file, not encrypted)."
        )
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

/// The OS keyring, behind a trait so tests can stub it.
trait KeyringBackend: Send + Sync {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError>;
    fn put(&self, name: &str, value: &str) -> Result<(), StoreError>;
    fn delete(&self, name: &str) -> Result<(), StoreError>;
}

struct OsKeyring;

impl KeyringBackend for OsKeyring {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        match keyring_entry(name)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(backend(format!("OS keyring: {e}"))),
        }
    }

    fn put(&self, name: &str, value: &str) -> Result<(), StoreError> {
        keyring_entry(name)?
            .set_password(value)
            .map_err(|e| backend(format!("OS keyring: {e}")))
    }

    fn delete(&self, name: &str) -> Result<(), StoreError> {
        match keyring_entry(name)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(e) => Err(backend(format!("OS keyring: {e}"))),
        }
    }
}

struct Inner {
    meta_path: PathBuf,
    vault_path: PathBuf,
    lock_path: PathBuf,
    /// Decided on first use of a value (never at construction: probing the
    /// keyring can pop an unlock prompt).
    mode: std::sync::OnceLock<Mode>,
    probe: Box<dyn Fn() -> bool + Send + Sync>,
    /// Handed back once by `take_note`: set when the mode lands on the file
    /// vault.
    note: std::sync::Mutex<Option<String>>,
    keyring: Box<dyn KeyringBackend>,
    /// Serialises read-modify-write cycles within this process; the lock
    /// file does the same across processes.
    lock: std::sync::Mutex<()>,
}

/// The config and state directories the store lives in: the same ones
/// `config.toml` and the sessions use. `None` when no home can be found.
/// Both are in the effective `deny_paths` (`aivyx_config::app_dirs`).
pub fn store_dirs() -> Option<(PathBuf, PathBuf)> {
    aivyx_config::app_dirs()
}

pub struct CoderSecretStore {
    inner: Arc<Inner>,
}

impl CoderSecretStore {
    /// Opens the store without touching the keyring: where values live is
    /// decided on the first operation that needs one (a probe can prompt to
    /// unlock the keyring, so a run that never uses a secret never pays it).
    pub fn open(config_dir: &Path, state_dir: &Path) -> Self {
        Self::build(config_dir, state_dir, None, Box::new(probe_keyring), Box::new(OsKeyring))
    }

    /// The note for the operator, once: set when values ended up in the file
    /// vault because no keyring was usable (or `AIVYX_CODER_SECRETS=file`).
    pub fn take_note(&self) -> Option<String> {
        self.inner.note.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// File-backed values only: tests, and `AIVYX_CODER_SECRETS=file`.
    #[allow(dead_code)] // used by tests
    pub fn file_only(config_dir: &Path, state_dir: &Path) -> Self {
        Self::with_mode(config_dir, state_dir, Mode::File, Box::new(OsKeyring))
    }

    fn with_mode(
        config_dir: &Path,
        state_dir: &Path,
        mode: Mode,
        keyring: Box<dyn KeyringBackend>,
    ) -> Self {
        Self::build(config_dir, state_dir, Some(mode), Box::new(|| false), keyring)
    }

    fn build(
        config_dir: &Path,
        state_dir: &Path,
        mode: Option<Mode>,
        probe: Box<dyn Fn() -> bool + Send + Sync>,
        keyring: Box<dyn KeyringBackend>,
    ) -> Self {
        // The lock in config_dir guards both files, so the two dirs are
        // expected to belong to the same installation.
        let cell = std::sync::OnceLock::new();
        if let Some(m) = mode {
            let _ = cell.set(m);
        }
        CoderSecretStore {
            inner: Arc::new(Inner {
                meta_path: config_dir.join(META_FILE),
                vault_path: state_dir.join(VAULT_FILE),
                lock_path: config_dir.join(LOCK_FILE),
                mode: cell,
                probe,
                note: std::sync::Mutex::new(None),
                keyring,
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
            let _file_lock = FileLock::acquire(&inner.lock_path).map_err(backend)?;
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
    let Ok(entry) = keyring_entry(PROBE_NAME) else {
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
    write_private(path, text.as_bytes()).map_err(backend)
}

fn read_vault(path: &Path) -> Result<VaultFile, StoreError> {
    match read_text(path)? {
        None => Ok(VaultFile::default()),
        // No parser detail: it can quote the line holding a value.
        Some(t) => toml::from_str(&t).map_err(|_| backend("secrets.vault is not valid TOML")),
    }
}

fn write_vault(path: &Path, vault: &VaultFile) -> Result<(), StoreError> {
    let text = toml::to_string_pretty(vault).map_err(backend)?;
    write_private(path, text.as_bytes()).map_err(backend)
}

/// The keyring of this system, with its own connection. Opened for each
/// operation: a kept connection would fail for good once the keyring program
/// restarts or the bus drops it.
fn system_store() -> keyring_core::Result<Arc<CredentialStore>> {
    #[cfg(target_os = "macos")]
    return Ok(apple_native_keyring_store::keychain::Store::new()?);
    #[cfg(windows)]
    return Ok(windows_native_keyring_store::Store::new()?);
    #[cfg(all(unix, not(target_os = "macos")))]
    return Ok(zbus_secret_service_keyring_store::Store::new()?);
}

fn keyring_entry(name: &str) -> Result<Entry, StoreError> {
    system_store()
        .and_then(|store| Entry::new_in_store(&store, SERVICE, name))
        .map_err(|e| backend(format!("OS keyring: {e}")))
}

impl Inner {
    /// Where values live; probes the keyring on the first call only.
    fn mode(&self) -> Mode {
        *self.mode.get_or_init(|| {
            let env = std::env::var("AIVYX_CODER_SECRETS").ok();
            let forced = forced_mode(env.as_deref());
            let mode = match forced {
                Some(m) => m,
                // Runs under the store lock and the file lock: a keyring unlock
                // prompt here holds other processes' store operations.
                None if (self.probe)() => Mode::Keyring,
                None => Mode::File,
            };
            if mode == Mode::File {
                *self.note.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(file_mode_note(forced.is_some(), &self.vault_path));
            }
            mode
        })
    }

    fn put_value(&self, name: &str, value: &str) -> Result<(), StoreError> {
        match self.mode() {
            Mode::Keyring => {
                self.keyring.put(name, value)?;
                // Drop a superseded plaintext copy from the vault.
                if self.vault_path.exists() {
                    let mut vault = read_vault(&self.vault_path)?;
                    if vault.0.remove(name).is_some() {
                        write_vault(&self.vault_path, &vault)?;
                    }
                }
                Ok(())
            }
            Mode::File => {
                let mut vault = read_vault(&self.vault_path)?;
                vault.0.insert(name.to_string(), value.to_string());
                write_vault(&self.vault_path, &vault)
            }
        }
    }

    fn get_value(&self, name: &str) -> Result<Option<String>, StoreError> {
        let mode = self.mode();
        // The vault first: saving to the keyring drops the vault's copy, so
        // one that is there was saved later, while no keyring was available.
        if let Some(v) = read_vault(&self.vault_path)?.0.remove(name) {
            return Ok(Some(v));
        }
        match mode {
            Mode::Keyring => self.keyring.get(name),
            Mode::File => Ok(None),
        }
    }

    fn delete_value(&self, name: &str) -> Result<(), StoreError> {
        if self.mode() == Mode::Keyring {
            self.keyring.delete(name)?;
            if !self.vault_path.exists() {
                return Ok(());
            }
        }
        let mut vault = read_vault(&self.vault_path)?;
        if vault.0.remove(name).is_some() {
            write_vault(&self.vault_path, &vault)?;
        }
        Ok(())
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
            // Value first: a failure leaves a listed secret with no value,
            // not an invisible orphan.
            i.delete_value(&name)?;
            let existed = meta.secret.remove(&name).is_some();
            if existed {
                write_meta(&i.meta_path, &meta)?;
            }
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

    #[derive(Default)]
    struct StubKeyring(std::sync::Mutex<BTreeMap<String, String>>);

    impl KeyringBackend for StubKeyring {
        fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
            Ok(self.0.lock().unwrap().get(name).cloned())
        }
        fn put(&self, name: &str, value: &str) -> Result<(), StoreError> {
            self.0.lock().unwrap().insert(name.into(), value.into());
            Ok(())
        }
        fn delete(&self, name: &str) -> Result<(), StoreError> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_stores_on_the_same_dirs_lose_no_updates() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, state) = (dir.path().join("cfg"), dir.path().join("state"));
        let a = Arc::new(CoderSecretStore::file_only(&cfg, &state));
        let b = Arc::new(CoderSecretStore::file_only(&cfg, &state));
        let mut tasks = Vec::new();
        for n in 0..40 {
            for (tag, s) in [("a", &a), ("b", &b)] {
                let s = Arc::clone(s);
                tasks.push(tokio::spawn(async move {
                    let v = SecretValue::new("hunter22".into()).unwrap();
                    s.set(&format!("{tag}-{n}"), v, bind_to("t")).await.unwrap();
                }));
            }
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(a.list().await.unwrap().len(), 80);
        for n in 0..40 {
            assert!(a.get(&format!("b-{n}")).await.unwrap().is_some());
            assert!(b.get(&format!("a-{n}")).await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn a_corrupt_vault_error_does_not_quote_the_value() {
        let (d, s) = store();
        let v = SecretValue::new("hunter22".into()).unwrap();
        s.set("k", v, bind_to("t")).await.unwrap();
        fs::write(d.path().join("state/secrets.vault"), "k = \"UNIQUE-VALUE-123\" oops").unwrap();
        let err = s.get("k").await.err().unwrap().to_string();
        assert!(!err.contains("UNIQUE-VALUE-123"), "{err}");
        assert!(err.contains("not valid TOML"), "{err}");
    }

    #[tokio::test]
    async fn keyring_mode_falls_back_to_the_vault_and_remove_cleans_both() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, state) = (dir.path().join("cfg"), dir.path().join("state"));
        // Saved while no keyring was available.
        let files = CoderSecretStore::file_only(&cfg, &state);
        let v = SecretValue::new("from-the-vault".into()).unwrap();
        files.set("old", v, bind_to("t")).await.unwrap();

        let stub = Box::new(StubKeyring::default());
        let kr = CoderSecretStore::with_mode(&cfg, &state, Mode::Keyring, stub);
        let (_, v) = kr.get("old").await.unwrap().unwrap();
        assert_eq!(v.expose(), "from-the-vault");
        let v = SecretValue::new("in-the-keyring".into()).unwrap();
        kr.set("new", v, bind_to("t")).await.unwrap();
        assert_eq!(kr.get("new").await.unwrap().unwrap().1.expose(), "in-the-keyring");
        assert!(kr.remove("old").await.unwrap());
        assert!(files.get("old").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn keyring_set_drops_the_stale_vault_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, state) = (dir.path().join("cfg"), dir.path().join("state"));
        let files = CoderSecretStore::file_only(&cfg, &state);
        let v = SecretValue::new("stale-plaintext".into()).unwrap();
        files.set("k", v, bind_to("t")).await.unwrap();
        let stub = Box::new(StubKeyring::default());
        let kr = CoderSecretStore::with_mode(&cfg, &state, Mode::Keyring, stub);
        let v = SecretValue::new("fresh-value".into()).unwrap();
        kr.set("k", v, bind_to("t")).await.unwrap();
        let vault = fs::read_to_string(state.join("secrets.vault")).unwrap();
        assert!(!vault.contains("stale-plaintext") && !vault.contains("k ="), "{vault}");
        assert_eq!(kr.get("k").await.unwrap().unwrap().1.expose(), "fresh-value");
    }

    #[tokio::test]
    async fn construction_and_list_never_probe_the_keyring_but_a_value_does() {
        let d = tempfile::tempdir().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let probe = Box::new(move || {
            c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            false
        });
        let s = CoderSecretStore::build(
            &d.path().join("cfg"),
            &d.path().join("state"),
            None,
            probe,
            Box::new(StubKeyring::default()),
        );
        let n = || calls.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(n(), 0);
        s.list().await.unwrap();
        s.touch("nope").await.unwrap();
        assert_eq!(n(), 0);
        assert!(s.take_note().is_none());
        let v = SecretValue::new("a-long-value".into()).unwrap();
        s.set("k", v, bind_to("echo")).await.unwrap();
        s.get("k").await.unwrap();
        assert_eq!(n(), 1, "probed once, on first value use");
        let note = s.take_note().expect("fallback note");
        assert!(note.contains("secrets.vault"), "{note}");
        assert!(s.take_note().is_none(), "the note is handed back once");
    }

    #[test]
    fn the_file_note_names_its_cause() {
        let path = Path::new("/state/secrets.vault");
        let forced = file_mode_note(true, path);
        assert!(forced.contains("AIVYX_CODER_SECRETS=file"), "{forced}");
        assert!(!forced.contains("No usable OS keyring"), "{forced}");
        assert!(forced.contains("/state/secrets.vault") && forced.contains("not encrypted"));
        let probed = file_mode_note(false, path);
        assert!(probed.starts_with("No usable OS keyring"), "{probed}");
        assert!(!probed.contains("AIVYX_CODER_SECRETS"), "{probed}");
        assert!(probed.contains("/state/secrets.vault") && probed.contains("not encrypted"));
    }

    #[test]
    fn the_env_value_file_forces_file_mode() {
        assert_eq!(forced_mode(Some("file")), Some(Mode::File));
        assert_eq!(forced_mode(Some(" FILE ")), Some(Mode::File));
        assert_eq!(forced_mode(Some("keyring")), None);
        assert_eq!(forced_mode(Some("")), None);
        assert_eq!(forced_mode(None), None);
    }

    #[tokio::test]
    async fn a_value_changed_while_the_keyring_was_away_is_the_one_used() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, state) = (dir.path().join("cfg"), dir.path().join("state"));
        let value = |v: &str| SecretValue::new(v.into()).unwrap();
        let kr = CoderSecretStore::with_mode(&cfg, &state, Mode::Keyring, Box::new(StubKeyring::default()));
        kr.set("k", value("old-value"), bind_to("t")).await.unwrap();
        // The keyring is unreachable this time: the new value goes to the file.
        let files = CoderSecretStore::file_only(&cfg, &state);
        files.set("k", value("new-value"), bind_to("t")).await.unwrap();
        assert_eq!(kr.get("k").await.unwrap().unwrap().1.expose(), "new-value");
    }

    /// Set in the copy of a test that runs inside the private session.
    #[cfg(target_os = "linux")]
    const INSIDE: &str = "AIVYX_TEST_PRIVATE_KEYRING";

    /// `true` inside a private D-Bus session with a throwaway keyring, where
    /// the test does its work. Outside, runs the test named `name` in one and
    /// passes its result on, so the operator's own keyring is never touched.
    /// Says so where the programs for that aren't installed.
    #[cfg(target_os = "linux")]
    fn in_private_session(name: &str) -> bool {
        const SESSION: &str = r#"printf 'test\n' | gnome-keyring-daemon --unlock --components=secrets >/dev/null 2>&1
exec "$0" "$@""#;
        if std::env::var_os(INSIDE).is_some() {
            return true;
        }
        let path = std::env::var_os("PATH").unwrap();
        for program in ["dbus-run-session", "gnome-keyring-daemon", "secret-tool"] {
            if !std::env::split_paths(&path).any(|d| d.join(program).is_file()) {
                eprintln!("{name}: NOT CHECKED, {program} is not installed");
                return false;
            }
        }
        // Short, because the keyring makes a socket under it.
        let home = tempfile::Builder::new().prefix("kr").tempdir().unwrap();
        let out = std::process::Command::new("dbus-run-session")
            .args(["--", "sh", "-c", SESSION])
            .arg(std::env::current_exe().unwrap())
            .args([&format!("secret_store::tests::{name}"), "--exact", "--nocapture"])
            .env_clear()
            .env("PATH", &path)
            .env("HOME", home.path())
            .env("XDG_RUNTIME_DIR", home.path())
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env(INSIDE, "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        false
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_real_keyring_keeps_replaces_and_deletes_a_value() {
        if !in_private_session("a_real_keyring_keeps_replaces_and_deletes_a_value") {
            return;
        }
        assert!(probe_keyring());
        assert_eq!(OsKeyring.get(PROBE_NAME).unwrap(), None);
        assert_eq!(OsKeyring.get("api-key").unwrap(), None);
        OsKeyring.put("api-key", "first").unwrap();
        OsKeyring.put("api-key", "second").unwrap();
        assert_eq!(OsKeyring.get("api-key").unwrap().as_deref(), Some("second"));
        OsKeyring.delete("api-key").unwrap();
        OsKeyring.delete("api-key").unwrap();
        assert_eq!(OsKeyring.get("api-key").unwrap(), None);
    }

    /// Up to 2.7.0 the entry also had a `target` and an `application`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_value_saved_by_an_earlier_version_is_found_and_replaced() {
        if !in_private_session("a_value_saved_by_an_earlier_version_is_found_and_replaced") {
            return;
        }
        let mut old = std::process::Command::new("secret-tool")
            .args(["store", "--label=api-key@aivyx-coder:default (keyring v3.6.3)"])
            .args(["service", "aivyx-coder", "username", "api-key"])
            .args(["target", "default", "application", "rust-keyring"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut old.stdin.take().unwrap(), b"from-2.7.0").unwrap();
        assert!(old.wait().unwrap().success());

        assert_eq!(OsKeyring.get("api-key").unwrap().as_deref(), Some("from-2.7.0"));
        // Replaced, not saved a second time next to the old one.
        OsKeyring.put("api-key", "newer").unwrap();
        assert_eq!(OsKeyring.get("api-key").unwrap().as_deref(), Some("newer"));
        OsKeyring.delete("api-key").unwrap();
        assert_eq!(OsKeyring.get("api-key").unwrap(), None);
    }
}
