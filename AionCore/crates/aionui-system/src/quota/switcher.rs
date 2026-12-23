use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aionui_common::now_ms;
use serde_json::{Map, Value};

use super::providers::{AGY_TARGET, Credential, ProviderEnv, QuotaService, parse_credential, provider_lock_path};
use super::types::*;
use super::vault::{QuotaVaultError, atomic_replace, read_optional, valid_account_key};

#[derive(Debug, thiserror::Error)]
pub enum QuotaError {
    #[error("Quota account not found.")]
    NotFound,
    #[error("Unknown quota provider.")]
    UnknownProvider,
    #[error("The active account cannot be removed.")]
    ActiveAccount,
    #[error("Local account lookup is disabled in an isolated instance.")]
    Isolated,
    #[error("Local account switching is unavailable on this platform.")]
    Unsupported,
    #[error("Set cli_auth_credentials_store = \"file\" in the Codex configuration before switching.")]
    StorageMode,
    #[error("The quota account data failed integrity validation.")]
    Corrupt,
    #[error("Local account lookup failed.")]
    Lookup,
    #[error("The local account lock could not be acquired.")]
    Busy,
    #[error("Account switching failed and restoring the original credentials could not be verified.")]
    Rollback,
    #[error("Active sessions or external CLI processes detected before switching account.")]
    Precondition(SwitchQuotaAccountPreconditionDetails),
}

impl From<QuotaVaultError> for QuotaError {
    fn from(error: QuotaVaultError) -> Self {
        match error {
            QuotaVaultError::Corrupted | QuotaVaultError::BlobTooLarge | QuotaVaultError::PayloadTooLarge => {
                Self::Corrupt
            }
            QuotaVaultError::InvalidAccountKey => Self::NotFound,
            QuotaVaultError::Isolated => Self::Isolated,
            _ => Self::Lookup,
        }
    }
}

impl From<io::Error> for QuotaError {
    fn from(_: io::Error) -> Self {
        Self::Lookup
    }
}

#[async_trait::async_trait]
pub trait QuotaSessionReaper: Send + Sync {
    async fn list_in_flight_conversations(
        &self,
        caller_user_id: &str,
        provider: QuotaProvider,
    ) -> Vec<InFlightConversationInfo>;

    async fn reap_sessions_for_provider(&self, provider: QuotaProvider) -> (usize, usize);
}

pub struct NoopQuotaSessionReaper;

#[async_trait::async_trait]
impl QuotaSessionReaper for NoopQuotaSessionReaper {
    async fn list_in_flight_conversations(&self, _: &str, _: QuotaProvider) -> Vec<InFlightConversationInfo> {
        Vec::new()
    }

    async fn reap_sessions_for_provider(&self, _: QuotaProvider) -> (usize, usize) {
        (0, 0)
    }
}

pub trait ExternalProcessScanner: Send + Sync {
    fn scan_external(&self, provider: QuotaProvider) -> Result<Vec<ExternalProcessInfo>, QuotaError>;
}

impl<F> ExternalProcessScanner for F
where
    F: Fn(QuotaProvider) -> Result<Vec<ExternalProcessInfo>, QuotaError> + Send + Sync,
{
    fn scan_external(&self, provider: QuotaProvider) -> Result<Vec<ExternalProcessInfo>, QuotaError> {
        self(provider)
    }
}

pub struct HostProcessScanner;

impl ExternalProcessScanner for HostProcessScanner {
    fn scan_external(&self, provider: QuotaProvider) -> Result<Vec<ExternalProcessInfo>, QuotaError> {
        #[cfg(windows)]
        {
            Ok(external_matches(std::process::id(), provider, &win32::snapshot()?))
        }
        #[cfg(not(windows))]
        {
            let _ = provider;
            Ok(Vec::new())
        }
    }
}

#[cfg(any(windows, test))]
fn external_matches(root: u32, provider: QuotaProvider, rows: &[(u32, u32, String)]) -> Vec<ExternalProcessInfo> {
    let mut descendants = std::collections::HashSet::from([root]);
    loop {
        let before = descendants.len();
        for (pid, parent, _) in rows {
            if descendants.contains(parent) {
                descendants.insert(*pid);
            }
        }
        if descendants.len() == before {
            break;
        }
    }
    let names: &[&str] = match provider {
        QuotaProvider::Antigravity => &["antigravity.exe", "agy.exe", "agy-local.exe"],
        QuotaProvider::Codex => &["codex.exe"],
        QuotaProvider::Claude => &["claude.exe"],
    };
    let mut matches: Vec<_> = rows
        .iter()
        .filter(|(pid, _, name)| {
            !descendants.contains(pid) && names.iter().any(|expected| name.eq_ignore_ascii_case(expected))
        })
        .map(|(pid, _, name)| ExternalProcessInfo {
            pid: *pid,
            name: name.clone(),
        })
        .collect();
    matches.sort_by_key(|process| process.pid);
    matches
}

impl QuotaService {
    pub async fn switch(
        self: &Arc<Self>,
        caller_user_id: String,
        request: SwitchQuotaAccountRequest,
    ) -> Result<QuotaSnapshot, QuotaError> {
        let service = self.clone();
        tokio::spawn(async move { service.switch_and_refresh(&caller_user_id, request).await })
            .await
            .map_err(|_| QuotaError::Lookup)?
    }

    async fn switch_and_refresh(
        &self,
        caller_user_id: &str,
        request: SwitchQuotaAccountRequest,
    ) -> Result<QuotaSnapshot, QuotaError> {
        let env = self.env.as_ref().ok_or(QuotaError::Isolated)?;
        let vault = self.vault.as_ref().ok_or(QuotaError::Unsupported)?;
        let provider = request.provider;
        let mut cache = self.cache.lock().await;
        let provider_lock = file_lock(&provider_lock_path(env, provider), true).await?;
        let target = vault
            .get_secret(provider, &request.account_key)?
            .ok_or(QuotaError::NotFound)?;
        let target = parse_credential(provider, target)?;
        if !target.matches(provider, &request.account_key) {
            return Err(QuotaError::Corrupt);
        }
        let mut index = self.index(&cache)?;
        let entry = index.providers.entry(provider).or_default();

        let host_locks = host_locks(env, provider).await?;
        let current = self
            .read_current(env, provider, entry, provider == QuotaProvider::Codex)
            .await?;
        let idempotent = current
            .as_ref()
            .is_some_and(|creds| creds.matches(provider, &request.account_key));
        if let Some(creds) = &current {
            self.adopt(provider, entry, creds, now_ms())?;
        }
        if !idempotent && !request.force {
            let conversations = self.reaper.list_in_flight_conversations(caller_user_id, provider).await;
            let external = self.scanner.scan_external(provider)?;
            if !conversations.is_empty() || !external.is_empty() {
                self.commit_index(&mut cache, index, now_ms())?;
                return Err(QuotaError::Precondition(SwitchQuotaAccountPreconditionDetails {
                    in_flight_conversations: conversations,
                    external_processes: external,
                }));
            }
        }

        if idempotent {
            self.commit_index(&mut cache, index, now_ms())?;
        } else {
            let now = now_ms();
            self.adopt(provider, entry, &target, now)?;
            if let Some(saved) = entry.accounts.get_mut(&target.key(provider)) {
                saved.session_not_before = now;
            }
            if provider == QuotaProvider::Claude {
                entry.claude429_cooldown_until = None;
            }
            let changes = changes(env, provider, &target)?;
            changes.apply(|| self.commit_index(&mut cache, index, now))?;
        }
        Self::forget(&mut cache, provider);
        drop(host_locks);

        if !idempotent {
            let (reaped, deferred) = self.reaper.reap_sessions_for_provider(provider).await;
            tracing::info!(provider = provider.as_str(), reaped, deferred, "Quota account switched");
        }
        drop(provider_lock);
        drop(cache);
        self.refresh(Some(provider)).await
    }

    pub async fn remove_account(&self, provider: QuotaProvider, key: &str) -> Result<QuotaSnapshot, QuotaError> {
        let env = self.env.as_ref().ok_or(QuotaError::Isolated)?;
        let vault = self.vault.as_ref().ok_or(QuotaError::Unsupported)?;
        let mut cache = self.cache.lock().await;
        let _lock = file_lock(&provider_lock_path(env, provider), true).await?;
        let mut index = self.index(&cache)?;
        let entry = index.providers.entry(provider).or_default();
        let current = self.read_current(env, provider, entry, false).await?;
        if current.as_ref().is_some_and(|current| current.matches(provider, key)) {
            return Err(QuotaError::ActiveAccount);
        }
        if !valid_account_key(key) {
            return Err(QuotaError::NotFound);
        }
        if let Some(creds) = &current {
            self.adopt(provider, entry, creds, now_ms())?;
        } else {
            entry.active_account_key = None;
        }
        let indexed = entry.accounts.get(key).is_some_and(|saved| saved.has_vault_credential);
        let removed = vault.delete_secret(provider, key)?;
        if !indexed && !removed {
            return Err(QuotaError::NotFound);
        }
        entry.accounts.remove(key);
        self.commit_index(&mut cache, index, now_ms())?;
        Ok(self.snapshot(&cache))
    }
}

pub(super) async fn file_lock(path: &Path, exclusive: bool) -> Result<File, QuotaError> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    let file = options.open(path)?;
    let stop = Instant::now() + Duration::from_secs(5);
    loop {
        let result = if exclusive {
            fs2::FileExt::try_lock_exclusive(&file)
        } else {
            fs2::FileExt::try_lock_shared(&file)
        };
        match result {
            Ok(()) => return Ok(file),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
            {
                if Instant::now() >= stop {
                    return Err(QuotaError::Busy);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[derive(Default)]
struct HostLocks {
    _file: Option<File>,
    dirs: Vec<PathBuf>,
}

impl Drop for HostLocks {
    fn drop(&mut self) {
        while let Some(path) = self.dirs.pop() {
            if fs::remove_dir(path).is_err() {
                tracing::warn!("Could not release a Claude account switch lock");
            }
        }
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

async fn host_locks(env: &ProviderEnv, provider: QuotaProvider) -> Result<HostLocks, QuotaError> {
    let mut locks = HostLocks::default();
    match provider {
        QuotaProvider::Antigravity => {}
        QuotaProvider::Codex => {
            fs::create_dir_all(&env.codex_home)?;
            locks._file = Some(file_lock(&env.codex_home.join(".aionui-codex-auth.lock"), true).await?);
            if !env.codex_file_mode()? {
                return Err(QuotaError::StorageMode);
            }
        }
        QuotaProvider::Claude => {
            fs::create_dir_all(&env.claude_home)?;
            if let Some(parent) = env.claude_profile.parent() {
                fs::create_dir_all(parent)?;
            }
            let stop = Instant::now() + Duration::from_secs(5);
            for (path, stale_seconds) in [
                (env.claude_home.join(".oauth_refresh.lock"), 60),
                (suffixed(&env.claude_home, ".lock"), 60),
                (suffixed(&env.claude_profile, ".lock"), 10),
            ] {
                acquire_directory(&path, Duration::from_secs(stale_seconds), stop).await?;
                locks.dirs.push(path);
            }
        }
    }
    Ok(locks)
}

async fn acquire_directory(path: &Path, stale: Duration, stop: Instant) -> Result<(), QuotaError> {
    loop {
        match fs::create_dir(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let old_empty_dir = fs::symlink_metadata(path)
                    .ok()
                    .filter(|meta| meta.is_dir())
                    .and_then(|meta| meta.modified().ok())
                    .and_then(|time| time.elapsed().ok())
                    .is_some_and(|age| age > stale);
                if old_empty_dir && fs::remove_dir(path).is_ok() {
                    continue;
                }
                if Instant::now() >= stop {
                    return Err(QuotaError::Busy);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

enum Destination {
    File(PathBuf),
    Antigravity(Arc<dyn super::vault::VaultBackend>),
}

impl Destination {
    fn read(&self) -> Result<Option<Vec<u8>>, QuotaError> {
        match self {
            Self::File(path) => Ok(read_optional(path)?),
            Self::Antigravity(backend) => Ok(backend.read_entry(AGY_TARGET)?),
        }
    }

    fn write(&self, bytes: Option<&[u8]>) -> Result<(), QuotaError> {
        match (self, bytes) {
            (Self::File(path), Some(bytes)) => atomic_replace(path, bytes)?,
            (Self::File(path), None) => match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            },
            (Self::Antigravity(backend), Some(bytes)) => backend.write_entry(AGY_TARGET, "antigravity", bytes)?,
            (Self::Antigravity(backend), None) => {
                backend.delete_entry(AGY_TARGET)?;
            }
        }
        Ok(())
    }
}

struct Changes(Vec<(Destination, Vec<u8>)>);

impl Changes {
    fn apply(self, commit: impl FnOnce() -> Result<(), QuotaError>) -> Result<(), QuotaError> {
        let before: Vec<_> = self.0.iter().map(|(port, _)| port.read()).collect::<Result<_, _>>()?;
        let mut written = 0;
        let result = (|| {
            for (port, after) in &self.0 {
                port.write(Some(after))?;
                written += 1;
                if port.read()?.as_deref() != Some(after.as_slice()) {
                    return Err(QuotaError::Corrupt);
                }
            }
            commit()
        })();
        if result.is_err() {
            let mut rollback_failed = false;
            for ((port, _), old) in self.0.iter().zip(&before).take(written).rev() {
                if port.write(old.as_deref()).is_err() || port.read().ok().as_ref() != Some(old) {
                    rollback_failed = true;
                }
            }
            if rollback_failed {
                tracing::error!("Quota account switch rollback could not be verified");
                return Err(QuotaError::Rollback);
            }
        }
        result
    }
}

fn changes(env: &ProviderEnv, provider: QuotaProvider, target: &Credential) -> Result<Changes, QuotaError> {
    let list = match provider {
        QuotaProvider::Antigravity => vec![(
            Destination::Antigravity(env.agy_live.clone().ok_or(QuotaError::Unsupported)?),
            target.raw.clone(),
        )],
        QuotaProvider::Codex => vec![(Destination::File(env.codex_auth()), target.raw.clone())],
        QuotaProvider::Claude => {
            let target: Value = serde_json::from_slice(&target.raw).map_err(|_| QuotaError::Corrupt)?;
            let mut changes = vec![(
                Destination::File(env.claude_credentials()),
                encode(&target["credentials"])?,
            )];
            if let Some(owner) = target.get("oauthAccount").filter(|value| !value.is_null()) {
                let mut profile = match read_optional(&env.claude_profile)? {
                    Some(raw) => serde_json::from_slice::<Map<String, Value>>(&raw).map_err(|_| QuotaError::Corrupt)?,
                    None => Map::new(),
                };
                profile.insert("oauthAccount".into(), owner.clone());
                changes.push((
                    Destination::File(env.claude_profile.clone()),
                    encode(&Value::Object(profile))?,
                ));
            }
            changes
        }
    };
    Ok(Changes(list))
}

fn encode(value: &Value) -> Result<Vec<u8>, QuotaError> {
    serde_json::to_vec(value).map_err(|_| QuotaError::Corrupt)
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    use super::QuotaError;

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        pid: u32,
        heap: usize,
        module: u32,
        threads: u32,
        parent: u32,
        priority: i32,
        flags: u32,
        name: [u16; 260],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
        fn Process32FirstW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: *mut c_void, entry: *mut ProcessEntry) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    struct Snapshot(*mut c_void);

    impl Drop for Snapshot {
        fn drop(&mut self) {
            // SAFETY: The snapshot API returned the valid handle owned by this guard.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn snapshot() -> Result<Vec<(u32, u32, String)>, QuotaError> {
        // SAFETY: TH32CS_SNAPPROCESS takes an unused process ID.
        let handle = unsafe { CreateToolhelp32Snapshot(2, 0) };
        if handle as isize == -1 {
            return Err(QuotaError::Lookup);
        }
        let handle = Snapshot(handle);
        // SAFETY: Each field of ProcessEntry allows zero initialization.
        let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
        entry.size = std::mem::size_of::<ProcessEntry>() as u32;
        // SAFETY: The entry is writable and the handle is live.
        let mut next = unsafe { Process32FirstW(handle.0, &mut entry) };
        let mut rows = Vec::new();
        while next != 0 {
            let end = entry
                .name
                .iter()
                .position(|unit| *unit == 0)
                .unwrap_or(entry.name.len());
            rows.push((entry.pid, entry.parent, String::from_utf16_lossy(&entry.name[..end])));
            // SAFETY: The entry remains writable and the handle is live.
            next = unsafe { Process32NextW(handle.0, &mut entry) };
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(18) {
            return Err(QuotaError::Lookup);
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[cfg(windows)]
    #[test]
    fn host_process_scanner_reads_live_windows_snapshot() {
        let scan = HostProcessScanner.scan_external(QuotaProvider::Codex);
        assert!(scan.is_ok(), "Codex process scan failed: {scan:?}");

        let current_pid = std::process::id();
        let rows = win32::snapshot().expect("Windows process snapshot should succeed");
        assert!(
            rows.iter().any(|(pid, _, _)| *pid == current_pid),
            "Windows process snapshot should include the current PID {current_pid}"
        );
    }

    #[test]
    fn external_scan_excludes_recursive_descendants() {
        let rows = vec![
            (3, 2, "AGY.exe".into()),
            (2, 1, "launcher.exe".into()),
            (4, 0, "Antigravity.exe".into()),
            (5, 0, "codex.exe".into()),
        ];
        assert_eq!(
            external_matches(1, QuotaProvider::Antigravity, &rows),
            vec![ExternalProcessInfo {
                pid: 4,
                name: "Antigravity.exe".into()
            }]
        );
    }

    #[tokio::test]
    async fn claude_locks_release_and_profile_fields_survive_switch_and_rollback() {
        let root = tempfile::tempdir().unwrap();
        let env = ProviderEnv::new(root.path().to_owned());
        let locks = host_locks(&env, QuotaProvider::Claude).await.unwrap();
        let lock_paths = locks.dirs.clone();
        assert!(lock_paths.iter().all(|path| path.is_dir()));
        let original = json!({"mcpServers":{"fixture":{}}, "projects":{"a":true}, "customKey":[1,2],
            "oauthAccount":{"accountUuid":"old"}});
        fs::write(&env.claude_profile, encode(&original).unwrap()).unwrap();
        fs::write(env.claude_credentials(), b"old-credentials").unwrap();
        let target = parse_credential(
            QuotaProvider::Claude,
            encode(&json!({
                "credentials":{"claudeAiOauth":{"accountUuid":"new","accessToken":"fixture"}},
                "oauthAccount":{"accountUuid":"new"}
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(matches!(
            changes(&env, QuotaProvider::Claude, &target)
                .unwrap()
                .apply(|| Err(QuotaError::Lookup)),
            Err(QuotaError::Lookup)
        ));
        assert_eq!(fs::read(env.claude_credentials()).unwrap(), b"old-credentials");
        assert_eq!(fs::read(&env.claude_profile).unwrap(), encode(&original).unwrap());
        changes(&env, QuotaProvider::Claude, &target)
            .unwrap()
            .apply(|| Ok(()))
            .unwrap();
        let new: Value = serde_json::from_slice(&fs::read(&env.claude_profile).unwrap()).unwrap();
        for key in ["mcpServers", "projects", "customKey"] {
            assert_eq!(new[key], original[key]);
        }
        assert_eq!(new["oauthAccount"]["accountUuid"], "new");
        drop(locks);
        assert!(lock_paths.iter().all(|path| !path.exists()));
    }
}
