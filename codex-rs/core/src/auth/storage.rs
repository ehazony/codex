use chrono::DateTime;
use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use std::fmt;
use std::fmt::Debug;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::fd::RawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use tracing::warn;

use crate::token_data::TokenData;
use codex_keyring_store::DefaultKeyringStore;
use codex_keyring_store::KeyringStore;

/// Determine where Codex should store CLI auth credentials.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum AuthCredentialsStoreMode {
    #[default]
    /// Persist credentials in CODEX_HOME/auth.json.
    File,
    /// Persist credentials in the keyring. Fail if unavailable.
    Keyring,
    /// Use keyring when available; otherwise, fall back to a file in CODEX_HOME.
    Auto,
}

/// Expected structure for $CODEX_HOME/auth.json.
#[derive(Deserialize, Serialize, Clone, PartialEq)]
pub struct AuthDotJson {
    #[serde(rename = "OPENAI_API_KEY")]
    pub openai_api_key: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenData>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_refresh: Option<DateTime<Utc>>,
}

impl fmt::Debug for AuthDotJson {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthDotJson")
            .field(
                "openai_api_key",
                &self.openai_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("tokens", &self.tokens.as_ref().map(|_| "[REDACTED]"))
            .field("last_refresh", &self.last_refresh)
            .finish()
    }
}

/// Decimal file descriptor containing a single [`AuthDotJson`] JSON document.
///
/// The lane runner uses this process-start boundary so provider tool commands do not need access
/// to a credential file. Codex removes the variable and closes the descriptor while loading it.
pub const CODEX_AUTH_FD_ENV_VAR: &str = "CODEX_AUTH_FD";

static INHERITED_AUTH_STORAGE: OnceLock<Option<Arc<dyn AuthStorageBackend>>> = OnceLock::new();

pub(super) fn get_auth_file(codex_home: &Path) -> PathBuf {
    codex_home.join("auth.json")
}

pub(super) fn delete_file_if_exists(codex_home: &Path) -> std::io::Result<bool> {
    let auth_file = get_auth_file(codex_home);
    match std::fs::remove_file(&auth_file) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

pub(super) trait AuthStorageBackend: Debug + Send + Sync {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>>;
    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()>;
    fn delete(&self) -> std::io::Result<bool>;
}

#[derive(Clone)]
struct MemoryAuthStorage {
    auth: Arc<Mutex<Option<AuthDotJson>>>,
}

impl fmt::Debug for MemoryAuthStorage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match self.auth.try_lock() {
            Ok(auth) if auth.is_some() => "present",
            Ok(_) => "empty",
            Err(std::sync::TryLockError::Poisoned(_)) => "poisoned",
            Err(std::sync::TryLockError::WouldBlock) => "locked",
        };
        formatter
            .debug_struct("MemoryAuthStorage")
            .field("auth", &state)
            .finish()
    }
}

impl MemoryAuthStorage {
    fn new(auth: AuthDotJson) -> Self {
        Self {
            auth: Arc::new(Mutex::new(Some(auth))),
        }
    }

    fn lock(&self) -> std::io::Result<std::sync::MutexGuard<'_, Option<AuthDotJson>>> {
        self.auth
            .lock()
            .map_err(|_| std::io::Error::other("inherited auth storage lock is poisoned"))
    }
}

impl AuthStorageBackend for MemoryAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        Ok(self.lock()?.clone())
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        *self.lock()? = Some(auth.clone());
        Ok(())
    }

    fn delete(&self) -> std::io::Result<bool> {
        Ok(self.lock()?.take().is_some())
    }
}

#[derive(Clone, Debug)]
struct FailedAuthStorage {
    kind: std::io::ErrorKind,
    message: Arc<str>,
}

impl FailedAuthStorage {
    fn new(error: std::io::Error) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string().into(),
        }
    }

    fn error(&self) -> std::io::Error {
        std::io::Error::new(self.kind, self.message.to_string())
    }
}

impl AuthStorageBackend for FailedAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        Err(self.error())
    }

    fn save(&self, _auth: &AuthDotJson) -> std::io::Result<()> {
        Err(self.error())
    }

    fn delete(&self) -> std::io::Result<bool> {
        Err(self.error())
    }
}

fn initialize_inherited_auth_storage() -> Option<Arc<dyn AuthStorageBackend>> {
    initialize_inherited_auth_storage_from(CODEX_AUTH_FD_ENV_VAR)
}

pub(super) fn initialize_inherited_auth_storage_early() -> std::io::Result<()> {
    initialize_inherited_auth_storage_early_from(&INHERITED_AUTH_STORAGE, CODEX_AUTH_FD_ENV_VAR)
}

fn initialize_inherited_auth_storage_early_from(
    storage: &OnceLock<Option<Arc<dyn AuthStorageBackend>>>,
    env_var: &str,
) -> std::io::Result<()> {
    match storage.get_or_init(|| initialize_inherited_auth_storage_from(env_var)) {
        Some(storage) => storage.load().map(drop),
        None => Ok(()),
    }
}

fn initialize_inherited_auth_storage_from(env_var: &str) -> Option<Arc<dyn AuthStorageBackend>> {
    match take_auth_from_inherited_fd_env(env_var) {
        Ok(Some(auth)) => Some(Arc::new(MemoryAuthStorage::new(auth))),
        Ok(None) => None,
        Err(error) => Some(Arc::new(FailedAuthStorage::new(error))),
    }
}

fn take_auth_from_inherited_fd_env(env_var: &str) -> std::io::Result<Option<AuthDotJson>> {
    let Some(fd_value) = std::env::var_os(env_var) else {
        return Ok(None);
    };

    // SAFETY: the lane runner passes this variable before Codex starts, and this is the first auth
    // storage initialization. No other thread is allowed to mutate this process variable.
    unsafe {
        std::env::remove_var(env_var);
    }

    #[cfg(unix)]
    {
        let fd_value = fd_value.into_string().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{env_var} must contain a decimal file descriptor"),
            )
        })?;
        let fd: RawFd = fd_value.parse().map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{env_var} must contain a decimal file descriptor"),
            )
        })?;
        if fd < 3 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{env_var} must refer to a file descriptor greater than 2"),
            ));
        }

        // Check the descriptor before taking ownership so `from_raw_fd` receives a valid FD.
        // SAFETY: `fcntl(F_GETFD)` only queries the caller-owned descriptor and does not mutate it.
        let descriptor_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if descriptor_flags == -1 {
            return Err(std::io::Error::last_os_error());
        }

        // SAFETY: the successful `fcntl` above established that this controller-supplied FD is
        // valid. This function consumes its ownership exactly once; dropping `file` closes it on
        // both the success and deserialization-error paths.
        let file = unsafe { File::from_raw_fd(fd) };
        // SAFETY: `file` owns a valid descriptor. Mark it close-on-exec immediately so a concurrent
        // child process cannot inherit it while the bounded credential payload is being parsed.
        if unsafe {
            libc::fcntl(
                file.as_raw_fd(),
                libc::F_SETFD,
                descriptor_flags | libc::FD_CLOEXEC,
            )
        } == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        let auth = serde_json::from_reader(file).map_err(std::io::Error::other)?;
        Ok(Some(auth))
    }

    #[cfg(not(unix))]
    {
        let _ = fd_value;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            format!("{env_var} is only supported on Unix"),
        ))
    }
}

#[derive(Clone, Debug)]
pub(super) struct FileAuthStorage {
    codex_home: PathBuf,
}

impl FileAuthStorage {
    pub(super) fn new(codex_home: PathBuf) -> Self {
        Self { codex_home }
    }

    /// Attempt to read and refresh the `auth.json` file in the given `CODEX_HOME` directory.
    /// Returns the full AuthDotJson structure after refreshing if necessary.
    pub(super) fn try_read_auth_json(&self, auth_file: &Path) -> std::io::Result<AuthDotJson> {
        let mut file = File::open(auth_file)?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)?;
        let auth_dot_json: AuthDotJson = serde_json::from_str(&contents)?;

        Ok(auth_dot_json)
    }
}

impl AuthStorageBackend for FileAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        let auth_file = get_auth_file(&self.codex_home);
        let auth_dot_json = match self.try_read_auth_json(&auth_file) {
            Ok(auth) => auth,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        Ok(Some(auth_dot_json))
    }

    fn save(&self, auth_dot_json: &AuthDotJson) -> std::io::Result<()> {
        let auth_file = get_auth_file(&self.codex_home);

        if let Some(parent) = auth_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json_data = serde_json::to_string_pretty(auth_dot_json)?;
        let mut options = OpenOptions::new();
        options.truncate(true).write(true).create(true);
        #[cfg(unix)]
        {
            options.mode(0o600);
        }
        let mut file = options.open(auth_file)?;
        file.write_all(json_data.as_bytes())?;
        file.flush()?;
        Ok(())
    }

    fn delete(&self) -> std::io::Result<bool> {
        delete_file_if_exists(&self.codex_home)
    }
}

const KEYRING_SERVICE: &str = "Codex Auth";

// turns codex_home path into a stable, short key string
fn compute_store_key(codex_home: &Path) -> std::io::Result<String> {
    let canonical = codex_home
        .canonicalize()
        .unwrap_or_else(|_| codex_home.to_path_buf());
    let path_str = canonical.to_string_lossy();
    let mut hasher = Sha256::new();
    hasher.update(path_str.as_bytes());
    let digest = hasher.finalize();
    let hex = format!("{digest:x}");
    let truncated = hex.get(..16).unwrap_or(&hex);
    Ok(format!("cli|{truncated}"))
}

#[derive(Clone, Debug)]
struct KeyringAuthStorage {
    codex_home: PathBuf,
    keyring_store: Arc<dyn KeyringStore>,
}

impl KeyringAuthStorage {
    fn new(codex_home: PathBuf, keyring_store: Arc<dyn KeyringStore>) -> Self {
        Self {
            codex_home,
            keyring_store,
        }
    }

    fn load_from_keyring(&self, key: &str) -> std::io::Result<Option<AuthDotJson>> {
        match self.keyring_store.load(KEYRING_SERVICE, key) {
            Ok(Some(serialized)) => serde_json::from_str(&serialized).map(Some).map_err(|err| {
                std::io::Error::other(format!(
                    "failed to deserialize CLI auth from keyring: {err}"
                ))
            }),
            Ok(None) => Ok(None),
            Err(error) => Err(std::io::Error::other(format!(
                "failed to load CLI auth from keyring: {}",
                error.message()
            ))),
        }
    }

    fn save_to_keyring(&self, key: &str, value: &str) -> std::io::Result<()> {
        match self.keyring_store.save(KEYRING_SERVICE, key, value) {
            Ok(()) => Ok(()),
            Err(error) => {
                let message = format!(
                    "failed to write OAuth tokens to keyring: {}",
                    error.message()
                );
                warn!("{message}");
                Err(std::io::Error::other(message))
            }
        }
    }
}

impl AuthStorageBackend for KeyringAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        let key = compute_store_key(&self.codex_home)?;
        self.load_from_keyring(&key)
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        let key = compute_store_key(&self.codex_home)?;
        // Simpler error mapping per style: prefer method reference over closure
        let serialized = serde_json::to_string(auth).map_err(std::io::Error::other)?;
        self.save_to_keyring(&key, &serialized)?;
        if let Err(err) = delete_file_if_exists(&self.codex_home) {
            warn!("failed to remove CLI auth fallback file: {err}");
        }
        Ok(())
    }

    fn delete(&self) -> std::io::Result<bool> {
        let key = compute_store_key(&self.codex_home)?;
        let keyring_removed = self
            .keyring_store
            .delete(KEYRING_SERVICE, &key)
            .map_err(|err| {
                std::io::Error::other(format!("failed to delete auth from keyring: {err}"))
            })?;
        let file_removed = delete_file_if_exists(&self.codex_home)?;
        Ok(keyring_removed || file_removed)
    }
}

#[derive(Clone, Debug)]
struct AutoAuthStorage {
    keyring_storage: Arc<KeyringAuthStorage>,
    file_storage: Arc<FileAuthStorage>,
}

impl AutoAuthStorage {
    fn new(codex_home: PathBuf, keyring_store: Arc<dyn KeyringStore>) -> Self {
        Self {
            keyring_storage: Arc::new(KeyringAuthStorage::new(codex_home.clone(), keyring_store)),
            file_storage: Arc::new(FileAuthStorage::new(codex_home)),
        }
    }
}

impl AuthStorageBackend for AutoAuthStorage {
    fn load(&self) -> std::io::Result<Option<AuthDotJson>> {
        match self.keyring_storage.load() {
            Ok(Some(auth)) => Ok(Some(auth)),
            Ok(None) => self.file_storage.load(),
            Err(err) => {
                warn!("failed to load CLI auth from keyring, falling back to file storage: {err}");
                self.file_storage.load()
            }
        }
    }

    fn save(&self, auth: &AuthDotJson) -> std::io::Result<()> {
        match self.keyring_storage.save(auth) {
            Ok(()) => Ok(()),
            Err(err) => {
                warn!("failed to save auth to keyring, falling back to file storage: {err}");
                self.file_storage.save(auth)
            }
        }
    }

    fn delete(&self) -> std::io::Result<bool> {
        // Keyring storage will delete from disk as well
        self.keyring_storage.delete()
    }
}

pub(super) fn create_auth_storage(
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
) -> Arc<dyn AuthStorageBackend> {
    if let Some(storage) = INHERITED_AUTH_STORAGE
        .get_or_init(initialize_inherited_auth_storage)
        .clone()
    {
        return storage;
    }

    let keyring_store: Arc<dyn KeyringStore> = Arc::new(DefaultKeyringStore);
    create_auth_storage_with_keyring_store(codex_home, mode, keyring_store)
}

fn create_auth_storage_with_keyring_store(
    codex_home: PathBuf,
    mode: AuthCredentialsStoreMode,
    keyring_store: Arc<dyn KeyringStore>,
) -> Arc<dyn AuthStorageBackend> {
    match mode {
        AuthCredentialsStoreMode::File => Arc::new(FileAuthStorage::new(codex_home)),
        AuthCredentialsStoreMode::Keyring => {
            Arc::new(KeyringAuthStorage::new(codex_home, keyring_store))
        }
        AuthCredentialsStoreMode::Auto => Arc::new(AutoAuthStorage::new(codex_home, keyring_store)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token_data::IdTokenInfo;
    use anyhow::Context;
    use base64::Engine;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    #[cfg(unix)]
    use serial_test::serial;
    use tempfile::tempdir;

    use codex_keyring_store::tests::MockKeyringStore;
    use keyring::Error as KeyringError;

    #[cfg(unix)]
    struct TestEnvVarGuard {
        key: &'static str,
    }

    #[cfg(unix)]
    impl TestEnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            // SAFETY: these tests use a unique variable and serialize all tests that mutate it.
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key }
        }
    }

    #[cfg(unix)]
    impl Drop for TestEnvVarGuard {
        fn drop(&mut self) {
            // SAFETY: these tests use a unique variable and serialize all tests that mutate it.
            unsafe {
                std::env::remove_var(self.key);
            }
        }
    }

    #[cfg(unix)]
    fn auth_pipe() -> std::io::Result<(RawFd, File)> {
        let mut fds = [-1; 2];
        // SAFETY: `fds` points to two writable RawFd slots as required by `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
            return Err(std::io::Error::last_os_error());
        }

        // SAFETY: a successful `pipe` call returned ownership of both descriptors. The returned
        // read descriptor is transferred to the function under test, and `writer` owns the write
        // descriptor.
        let writer = unsafe { File::from_raw_fd(fds[1]) };
        Ok((fds[0], writer))
    }

    #[cfg(unix)]
    fn assert_fd_is_closed(fd: RawFd) {
        // SAFETY: querying a closed descriptor is supported and returns EBADF.
        let status = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        let error = std::io::Error::last_os_error();
        assert_eq!(status, -1);
        assert_eq!(error.raw_os_error(), Some(libc::EBADF));
    }

    #[cfg(unix)]
    #[test]
    #[serial(inherited_auth_fd)]
    fn inherited_fd_is_consumed_before_tool_startup_without_auth_file() -> anyhow::Result<()> {
        const TEST_AUTH_FD_ENV_VAR: &str = "CODEX_TEST_AUTH_FD";
        let codex_home = tempdir()?;
        let expected = AuthDotJson {
            openai_api_key: None,
            tokens: Some(TokenData {
                id_token: id_token_with_prefix("inherited"),
                access_token: "test-access".to_string(),
                refresh_token: "test-refresh".to_string(),
                account_id: Some("test-account".to_string()),
            }),
            last_refresh: Some(Utc::now()),
        };
        let serialized = serde_json::to_vec(&expected)?;
        let (read_fd, mut writer) = auth_pipe()?;
        writer.write_all(&serialized)?;
        drop(writer);
        let _env_guard = TestEnvVarGuard::set(TEST_AUTH_FD_ENV_VAR, &read_fd.to_string());

        let inherited_storage = OnceLock::new();
        initialize_inherited_auth_storage_early_from(&inherited_storage, TEST_AUTH_FD_ENV_VAR)?;
        let storage = inherited_storage
            .get()
            .and_then(Option::as_ref)
            .expect("inherited auth storage should be selected");
        let loaded = storage.load()?.expect("inherited auth should be present");

        assert_eq!(std::env::var_os(TEST_AUTH_FD_ENV_VAR), None);
        assert_fd_is_closed(read_fd);
        assert_eq!(loaded, expected);

        let mut refreshed = expected;
        refreshed.last_refresh = Some(Utc::now());
        storage.save(&refreshed)?;
        assert_eq!(storage.load()?, Some(refreshed));
        assert!(
            !get_auth_file(codex_home.path()).exists(),
            "in-memory auth updates must not create auth.json"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[serial(inherited_auth_fd)]
    fn inherited_fd_is_closed_when_auth_json_is_invalid() -> anyhow::Result<()> {
        const TEST_AUTH_FD_ENV_VAR: &str = "CODEX_TEST_INVALID_AUTH_FD";
        let contents = b"not-json";
        let (read_fd, mut writer) = auth_pipe()?;
        writer.write_all(contents)?;
        drop(writer);
        let _env_guard = TestEnvVarGuard::set(TEST_AUTH_FD_ENV_VAR, &read_fd.to_string());

        let inherited_storage = OnceLock::new();
        initialize_inherited_auth_storage_early_from(&inherited_storage, TEST_AUTH_FD_ENV_VAR)
            .expect_err("invalid inherited auth should fail closed");
        let storage = inherited_storage
            .get()
            .and_then(Option::as_ref)
            .expect("inherited auth storage should be selected");
        storage
            .load()
            .expect_err("invalid inherited auth should fail closed");

        assert_eq!(std::env::var_os(TEST_AUTH_FD_ENV_VAR), None);
        assert_fd_is_closed(read_fd);
        Ok(())
    }

    #[tokio::test]
    async fn file_storage_load_returns_auth_dot_json() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let storage = FileAuthStorage::new(codex_home.path().to_path_buf());
        let auth_dot_json = AuthDotJson {
            openai_api_key: Some("test-key".to_string()),
            tokens: None,
            last_refresh: Some(Utc::now()),
        };

        storage
            .save(&auth_dot_json)
            .context("failed to save auth file")?;

        let loaded = storage.load().context("failed to load auth file")?;
        assert_eq!(Some(auth_dot_json), loaded);
        Ok(())
    }

    #[tokio::test]
    async fn file_storage_save_persists_auth_dot_json() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let storage = FileAuthStorage::new(codex_home.path().to_path_buf());
        let auth_dot_json = AuthDotJson {
            openai_api_key: Some("test-key".to_string()),
            tokens: None,
            last_refresh: Some(Utc::now()),
        };

        let file = get_auth_file(codex_home.path());
        storage
            .save(&auth_dot_json)
            .context("failed to save auth file")?;

        let same_auth_dot_json = storage
            .try_read_auth_json(&file)
            .context("failed to read auth file after save")?;
        assert_eq!(auth_dot_json, same_auth_dot_json);
        Ok(())
    }

    #[test]
    fn file_storage_delete_removes_auth_file() -> anyhow::Result<()> {
        let dir = tempdir()?;
        let auth_dot_json = AuthDotJson {
            openai_api_key: Some("sk-test-key".to_string()),
            tokens: None,
            last_refresh: None,
        };
        let storage = create_auth_storage(dir.path().to_path_buf(), AuthCredentialsStoreMode::File);
        storage.save(&auth_dot_json)?;
        assert!(dir.path().join("auth.json").exists());
        let storage = FileAuthStorage::new(dir.path().to_path_buf());
        let removed = storage.delete()?;
        assert!(removed);
        assert!(!dir.path().join("auth.json").exists());
        Ok(())
    }

    fn seed_keyring_and_fallback_auth_file_for_delete<F>(
        mock_keyring: &MockKeyringStore,
        codex_home: &Path,
        compute_key: F,
    ) -> anyhow::Result<(String, PathBuf)>
    where
        F: FnOnce() -> std::io::Result<String>,
    {
        let key = compute_key()?;
        mock_keyring.save(KEYRING_SERVICE, &key, "{}")?;
        let auth_file = get_auth_file(codex_home);
        std::fs::write(&auth_file, "stale")?;
        Ok((key, auth_file))
    }

    fn seed_keyring_with_auth<F>(
        mock_keyring: &MockKeyringStore,
        compute_key: F,
        auth: &AuthDotJson,
    ) -> anyhow::Result<()>
    where
        F: FnOnce() -> std::io::Result<String>,
    {
        let key = compute_key()?;
        let serialized = serde_json::to_string(auth)?;
        mock_keyring.save(KEYRING_SERVICE, &key, &serialized)?;
        Ok(())
    }

    fn assert_keyring_saved_auth_and_removed_fallback(
        mock_keyring: &MockKeyringStore,
        key: &str,
        codex_home: &Path,
        expected: &AuthDotJson,
    ) {
        let saved_value = mock_keyring
            .saved_value(key)
            .expect("keyring entry should exist");
        let expected_serialized = serde_json::to_string(expected).expect("serialize expected auth");
        assert_eq!(saved_value, expected_serialized);
        let auth_file = get_auth_file(codex_home);
        assert!(
            !auth_file.exists(),
            "fallback auth.json should be removed after keyring save"
        );
    }

    fn id_token_with_prefix(prefix: &str) -> IdTokenInfo {
        #[derive(Serialize)]
        struct Header {
            alg: &'static str,
            typ: &'static str,
        }

        let header = Header {
            alg: "none",
            typ: "JWT",
        };
        let payload = json!({
            "email": format!("{prefix}@example.com"),
            "https://api.openai.com/auth": {
                "chatgpt_account_id": format!("{prefix}-account"),
            },
        });
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let header_b64 = encode(&serde_json::to_vec(&header).expect("serialize header"));
        let payload_b64 = encode(&serde_json::to_vec(&payload).expect("serialize payload"));
        let signature_b64 = encode(b"sig");
        let fake_jwt = format!("{header_b64}.{payload_b64}.{signature_b64}");

        crate::token_data::parse_id_token(&fake_jwt).expect("fake JWT should parse")
    }

    fn auth_with_prefix(prefix: &str) -> AuthDotJson {
        AuthDotJson {
            openai_api_key: Some(format!("{prefix}-api-key")),
            tokens: Some(TokenData {
                id_token: id_token_with_prefix(prefix),
                access_token: format!("{prefix}-access"),
                refresh_token: format!("{prefix}-refresh"),
                account_id: Some(format!("{prefix}-account-id")),
            }),
            last_refresh: None,
        }
    }

    #[test]
    fn auth_dot_json_debug_redacts_credentials() {
        let auth = AuthDotJson {
            openai_api_key: Some("debug-secret-api-key".to_string()),
            tokens: Some(TokenData {
                id_token: IdTokenInfo {
                    email: Some("debug-secret-email@example.com".to_string()),
                    chatgpt_plan_type: None,
                    chatgpt_account_id: Some("debug-secret-workspace".to_string()),
                    raw_jwt: "debug-secret-id-token".to_string(),
                },
                access_token: "debug-secret-access-token".to_string(),
                refresh_token: "debug-secret-refresh-token".to_string(),
                account_id: Some("debug-secret-account".to_string()),
            }),
            last_refresh: None,
        };

        let rendered = format!("{auth:?}");

        assert!(rendered.contains("AuthDotJson"));
        assert!(rendered.contains("openai_api_key: Some(\"[REDACTED]\")"));
        assert!(rendered.contains("tokens: Some(\"[REDACTED]\")"));
        for secret in [
            "debug-secret-api-key",
            "debug-secret-email@example.com",
            "debug-secret-workspace",
            "debug-secret-id-token",
            "debug-secret-access-token",
            "debug-secret-refresh-token",
            "debug-secret-account",
        ] {
            assert!(!rendered.contains(secret));
        }
    }

    #[test]
    fn memory_auth_storage_debug_redacts_credentials() {
        let storage = MemoryAuthStorage::new(auth_with_prefix("debug-secret-memory"));

        let rendered = format!("{storage:?}");

        assert_eq!(rendered, "MemoryAuthStorage { auth: \"present\" }");
        for secret in [
            "debug-secret-memory-api-key",
            "debug-secret-memory-access",
            "debug-secret-memory-refresh",
            "debug-secret-memory-account-id",
        ] {
            assert!(!rendered.contains(secret));
        }
    }

    #[test]
    fn keyring_auth_storage_load_returns_deserialized_auth() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = KeyringAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let expected = AuthDotJson {
            openai_api_key: Some("sk-test".to_string()),
            tokens: None,
            last_refresh: None,
        };
        seed_keyring_with_auth(
            &mock_keyring,
            || compute_store_key(codex_home.path()),
            &expected,
        )?;

        let loaded = storage.load()?;
        assert_eq!(Some(expected), loaded);
        Ok(())
    }

    #[test]
    fn keyring_auth_storage_compute_store_key_for_home_directory() -> anyhow::Result<()> {
        let codex_home = PathBuf::from("~/.codex");

        let key = compute_store_key(codex_home.as_path())?;

        assert_eq!(key, "cli|940db7b1d0e4eb40");
        Ok(())
    }

    #[test]
    fn keyring_auth_storage_save_persists_and_removes_fallback_file() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = KeyringAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let auth_file = get_auth_file(codex_home.path());
        std::fs::write(&auth_file, "stale")?;
        let auth = AuthDotJson {
            openai_api_key: None,
            tokens: Some(TokenData {
                id_token: Default::default(),
                access_token: "access".to_string(),
                refresh_token: "refresh".to_string(),
                account_id: Some("account".to_string()),
            }),
            last_refresh: Some(Utc::now()),
        };

        storage.save(&auth)?;

        let key = compute_store_key(codex_home.path())?;
        assert_keyring_saved_auth_and_removed_fallback(
            &mock_keyring,
            &key,
            codex_home.path(),
            &auth,
        );
        Ok(())
    }

    #[test]
    fn keyring_auth_storage_delete_removes_keyring_and_file() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = KeyringAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let (key, auth_file) = seed_keyring_and_fallback_auth_file_for_delete(
            &mock_keyring,
            codex_home.path(),
            || compute_store_key(codex_home.path()),
        )?;

        let removed = storage.delete()?;

        assert!(removed, "delete should report removal");
        assert!(
            !mock_keyring.contains(&key),
            "keyring entry should be removed"
        );
        assert!(
            !auth_file.exists(),
            "fallback auth.json should be removed after keyring delete"
        );
        Ok(())
    }

    #[test]
    fn auto_auth_storage_load_prefers_keyring_value() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = AutoAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let keyring_auth = auth_with_prefix("keyring");
        seed_keyring_with_auth(
            &mock_keyring,
            || compute_store_key(codex_home.path()),
            &keyring_auth,
        )?;

        let file_auth = auth_with_prefix("file");
        storage.file_storage.save(&file_auth)?;

        let loaded = storage.load()?;
        assert_eq!(loaded, Some(keyring_auth));
        Ok(())
    }

    #[test]
    fn auto_auth_storage_load_uses_file_when_keyring_empty() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = AutoAuthStorage::new(codex_home.path().to_path_buf(), Arc::new(mock_keyring));

        let expected = auth_with_prefix("file-only");
        storage.file_storage.save(&expected)?;

        let loaded = storage.load()?;
        assert_eq!(loaded, Some(expected));
        Ok(())
    }

    #[test]
    fn auto_auth_storage_load_falls_back_when_keyring_errors() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = AutoAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let key = compute_store_key(codex_home.path())?;
        mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "load".into()));

        let expected = auth_with_prefix("fallback");
        storage.file_storage.save(&expected)?;

        let loaded = storage.load()?;
        assert_eq!(loaded, Some(expected));
        Ok(())
    }

    #[test]
    fn auto_auth_storage_save_prefers_keyring() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = AutoAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let key = compute_store_key(codex_home.path())?;

        let stale = auth_with_prefix("stale");
        storage.file_storage.save(&stale)?;

        let expected = auth_with_prefix("to-save");
        storage.save(&expected)?;

        assert_keyring_saved_auth_and_removed_fallback(
            &mock_keyring,
            &key,
            codex_home.path(),
            &expected,
        );
        Ok(())
    }

    #[test]
    fn auto_auth_storage_save_falls_back_when_keyring_errors() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = AutoAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let key = compute_store_key(codex_home.path())?;
        mock_keyring.set_error(&key, KeyringError::Invalid("error".into(), "save".into()));

        let auth = auth_with_prefix("fallback");
        storage.save(&auth)?;

        let auth_file = get_auth_file(codex_home.path());
        assert!(
            auth_file.exists(),
            "fallback auth.json should be created when keyring save fails"
        );
        let saved = storage
            .file_storage
            .load()?
            .context("fallback auth should exist")?;
        assert_eq!(saved, auth);
        assert!(
            mock_keyring.saved_value(&key).is_none(),
            "keyring should not contain value when save fails"
        );
        Ok(())
    }

    #[test]
    fn auto_auth_storage_delete_removes_keyring_and_file() -> anyhow::Result<()> {
        let codex_home = tempdir()?;
        let mock_keyring = MockKeyringStore::default();
        let storage = AutoAuthStorage::new(
            codex_home.path().to_path_buf(),
            Arc::new(mock_keyring.clone()),
        );
        let (key, auth_file) = seed_keyring_and_fallback_auth_file_for_delete(
            &mock_keyring,
            codex_home.path(),
            || compute_store_key(codex_home.path()),
        )?;

        let removed = storage.delete()?;

        assert!(removed, "delete should report removal");
        assert!(
            !mock_keyring.contains(&key),
            "keyring entry should be removed"
        );
        assert!(
            !auth_file.exists(),
            "fallback auth.json should be removed after delete"
        );
        Ok(())
    }
}
