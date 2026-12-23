use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use aionui_common::now_ms;
use base64::Engine as _;
use base64::prelude::{BASE64_URL_SAFE, BASE64_URL_SAFE_NO_PAD};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use super::agy;
use super::switcher::{ExternalProcessScanner, HostProcessScanner, QuotaError, QuotaSessionReaper, file_lock};
use super::types::*;
use super::vault::{
    AccountsIndex, AccountsIndexStore, ChunkedVaultStore, IndexedAccount, ProviderIndex, VaultBackend, account_key,
    isolated_runtime, mask_display_account, read_optional,
};

const CACHE: Duration = Duration::from_secs(300);
const SIGNED_OUT: &str = "No supported local account is signed in.";
const NO_WINDOWS: &str = "Usage endpoint returned no valid quota windows.";
const EXPIRED: &str = "The local sign-in expired. Open the provider CLI and refresh again.";
const LOOKUP: &str = "Local account lookup failed.";
const ISOLATED: &str = "Local account lookup is disabled in an isolated instance.";
const AGY_WINDOWS: &str = "Antigravity quota is available only on Windows.";
const AGY_LOOKUP: &str = "Antigravity quota lookup failed.";
const AGY_ACCOUNT_CHANGED: &str = "Antigravity account changed during /usage refresh.";
const AGY_NO_READING: &str = "No saved Antigravity /usage reading.";
const AGY_OFFICIAL_USAGE_ONLY: &str = "AGY_OFFICIAL_USAGE_ONLY";
const CLAUDE_WARNING: &str = "CLAUDE_SETTINGS_TOKEN_OVERRIDE";
const CODEX_LOCAL: &str = "Local Codex session snapshot (account unverified)";
pub(super) const AGY_TARGET: &str = "gemini:antigravity";

#[derive(Clone)]
pub struct ProviderEnv {
    pub codex_home: PathBuf,
    pub claude_home: PathBuf,
    pub claude_profile: PathBuf,
    pub lock_dir: PathBuf,
    pub claude_usage_url: String,
    pub codex_usage_url: String,
    pub agy_live: Option<Arc<dyn VaultBackend>>,
}

impl ProviderEnv {
    pub fn new(home: PathBuf) -> Self {
        Self {
            codex_home: home.join(".codex"),
            claude_home: home.join(".claude"),
            claude_profile: home.join(".claude.json"),
            lock_dir: std::env::temp_dir(),
            claude_usage_url: "https://api.anthropic.com/api/oauth/usage".into(),
            codex_usage_url: "https://chatgpt.com/backend-api/wham/usage".into(),
            agy_live: None,
        }
    }

    fn host(home: PathBuf, backend: Option<Arc<dyn VaultBackend>>) -> Self {
        let mut env = Self::new(home);
        let configured = |key| {
            std::env::var_os(key)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        if let Some(path) = configured("CODEX_HOME") {
            env.codex_home = path;
        }
        if let Some(path) = configured("CLAUDE_CONFIG_DIR") {
            if path != env.claude_home
                && path
                    .canonicalize()
                    .ok()
                    .zip(env.claude_home.canonicalize().ok())
                    .is_none_or(|(left, right)| left != right)
            {
                env.claude_profile = path.join(".claude.json");
            }
            env.claude_home = path;
        }
        env.agy_live = backend;
        env
    }

    pub(super) fn codex_auth(&self) -> PathBuf {
        self.codex_home.join("auth.json")
    }

    pub(super) fn claude_credentials(&self) -> PathBuf {
        self.claude_home.join(".credentials.json")
    }

    pub(super) fn codex_file_mode(&self) -> Result<bool, QuotaError> {
        let Some(bytes) = read_optional(&self.codex_home.join("config.toml"))? else {
            return Ok(true);
        };
        let config: toml::Value = toml::from_str(std::str::from_utf8(&bytes).map_err(|_| QuotaError::Lookup)?)
            .map_err(|_| QuotaError::Lookup)?;
        let mode = config
            .get("cli_auth_credentials_store")
            .and_then(toml::Value::as_str)
            .unwrap_or("file");
        let private = config
            .get("features")
            .and_then(|features| features.get("secret_auth_storage"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(cfg!(windows));
        Ok(match mode {
            "file" => true,
            "auto" => self.codex_auth().try_exists()?,
            "keyring" if !private => self.codex_auth().try_exists()?,
            _ => false,
        })
    }
}

pub struct QuotaService {
    pub(super) env: Option<ProviderEnv>,
    pub(super) vault: Option<ChunkedVaultStore>,
    pub(super) store: AccountsIndexStore,
    pub(super) reaper: Arc<dyn QuotaSessionReaper>,
    pub(super) scanner: Arc<dyn ExternalProcessScanner>,
    pub(super) cache: Mutex<QuotaCache>,
    data_dir: PathBuf,
    client: Client,
    agy_sampler: Option<Box<AgySampler>>,
    agy_cli: Option<PathBuf>,
}

type AgySample = Result<Vec<QuotaWindow>, &'static str>;
type AgySampler = dyn Fn() -> Pin<Box<dyn Future<Output = AgySample> + Send>> + Send + Sync;

#[derive(Default)]
pub(super) struct QuotaCache {
    index: Option<AccountsIndex>,
    readings: BTreeMap<QuotaProvider, Memo>,
}

#[derive(Clone)]
struct Memo {
    key: Option<String>,
    at: Instant,
    manual: bool,
    reading: QuotaAccount,
}

impl QuotaService {
    pub fn production(data_dir: PathBuf, reaper: Arc<dyn QuotaSessionReaper>) -> Result<Self, QuotaError> {
        if isolated_runtime() {
            return Self::new(data_dir, None, None, reaper, Arc::new(HostProcessScanner));
        }
        #[cfg(windows)]
        let backend: Option<Arc<dyn VaultBackend>> = Some(Arc::new(super::vault::WinCredVaultBackend));
        #[cfg(not(windows))]
        let backend: Option<Arc<dyn VaultBackend>> = None;

        let env = dirs::home_dir().map(|home| ProviderEnv::host(home, backend.clone()));
        let mut service = Self::new(data_dir, env, backend, reaper, Arc::new(HostProcessScanner))?;
        service.agy_sampler = Some(Box::new(|| Box::pin(agy::sample())));
        #[cfg(windows)]
        {
            service.agy_cli = agy::resolve_agy();
        }
        Ok(service)
    }

    pub fn with_sources(
        &self,
        env: ProviderEnv,
        backend: Arc<dyn VaultBackend>,
        scanner: Arc<dyn ExternalProcessScanner>,
    ) -> Result<Self, QuotaError> {
        Self::new(
            self.data_dir.clone(),
            Some(env),
            Some(backend),
            self.reaper.clone(),
            scanner,
        )
    }

    pub fn isolated_copy(&self) -> Result<Self, QuotaError> {
        Self::new(
            self.data_dir.clone(),
            None,
            None,
            self.reaper.clone(),
            self.scanner.clone(),
        )
    }

    pub fn new(
        data_dir: PathBuf,
        env: Option<ProviderEnv>,
        backend: Option<Arc<dyn VaultBackend>>,
        reaper: Arc<dyn QuotaSessionReaper>,
        scanner: Arc<dyn ExternalProcessScanner>,
    ) -> Result<Self, QuotaError> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| QuotaError::Lookup)?;
        Ok(Self {
            env,
            vault: backend.map(ChunkedVaultStore::new),
            store: AccountsIndexStore::new(&data_dir),
            reaper,
            scanner,
            cache: Mutex::new(QuotaCache::default()),
            data_dir,
            client,
            agy_sampler: None,
            agy_cli: None,
        })
    }

    pub async fn get_quota(&self) -> Result<QuotaSnapshot, QuotaError> {
        self.query(None, false).await
    }

    pub async fn refresh(&self, provider: Option<QuotaProvider>) -> Result<QuotaSnapshot, QuotaError> {
        self.query(provider, true).await
    }

    pub(super) fn index(&self, cache: &QuotaCache) -> Result<AccountsIndex, QuotaError> {
        match &cache.index {
            Some(index) => Ok(index.clone()),
            None => Ok(self.store.load()?),
        }
    }

    pub(super) fn commit_index(
        &self,
        cache: &mut QuotaCache,
        mut index: AccountsIndex,
        now: i64,
    ) -> Result<(), QuotaError> {
        self.store.save(&mut index, now)?;
        cache.index = Some(index);
        Ok(())
    }

    pub(super) fn forget(cache: &mut QuotaCache, provider: QuotaProvider) {
        cache.readings.remove(&provider);
    }

    async fn query(&self, selected: Option<QuotaProvider>, manual: bool) -> Result<QuotaSnapshot, QuotaError> {
        let started = Instant::now();
        let Some(env) = &self.env else {
            let now = now_ms();
            return Ok(QuotaSnapshot {
                accounts: QuotaProvider::ALL
                    .into_iter()
                    .map(|p| unavailable(p, now, ISOLATED))
                    .collect(),
                history: BTreeMap::new(),
                updated_at: now,
            });
        };
        let mut cache = self.cache.lock().await;
        let mut index = self.index(&cache)?;
        let previous = index.clone();
        if let Some(agy) = index.providers.get_mut(&QuotaProvider::Antigravity) {
            for saved in agy.accounts.values_mut() {
                if retained_reading(QuotaProvider::Antigravity, saved).is_none() {
                    saved.last_reading = None;
                    saved.history.clear();
                }
            }
        }
        for provider in QuotaProvider::ALL {
            if selected.is_some_and(|selected| selected != provider) {
                continue;
            }
            if manual
                && cache
                    .readings
                    .get(&provider)
                    .is_some_and(|memo| memo.manual && memo.at >= started)
            {
                continue;
            }
            let _provider_lock = file_lock(&provider_lock_path(env, provider), true).await?;
            let entry = index.providers.entry(provider).or_default();
            let memo = self
                .refresh_one(env, provider, entry, cache.readings.get(&provider), manual)
                .await;
            cache.readings.insert(provider, memo);
        }
        if index != previous {
            self.commit_index(&mut cache, index, now_ms())?;
        } else {
            cache.index = Some(index);
        }
        Ok(self.snapshot(&cache))
    }

    pub(super) fn snapshot(&self, cache: &QuotaCache) -> QuotaSnapshot {
        let now = now_ms();
        let mut history = BTreeMap::new();
        let accounts = QuotaProvider::ALL
            .into_iter()
            .map(|provider| {
                let entry = cache.index.as_ref().and_then(|index| index.providers.get(&provider));
                let active = entry.and_then(|entry| entry.active_account_key.as_ref());
                let saved = active.and_then(|key| entry?.accounts.get(key));
                let saved_reading = saved.and_then(|saved| retained_reading(provider, saved));
                let mut account = cache
                    .readings
                    .get(&provider)
                    .filter(|memo| memo.key.as_ref() == active)
                    .map(|memo| memo.reading.clone())
                    .or_else(|| saved_reading.cloned())
                    .unwrap_or_else(|| {
                        if provider == QuotaProvider::Antigravity {
                            agy_unavailable(now, if saved.is_some() { AGY_NO_READING } else { SIGNED_OUT })
                        } else {
                            unavailable(provider, now, SIGNED_OUT)
                        }
                    });
                if agy::retains_reading(provider, &account) {
                    mark_expired(&mut account.windows, now);
                } else {
                    account.windows.clear();
                }
                if let Some(saved) = saved {
                    if provider != QuotaProvider::Antigravity || saved_reading.is_some() {
                        history.insert(provider, saved.history.clone());
                    }
                    account.account_key = Some(saved.account_key.clone());
                    account.email = Some(saved.display_account.clone());
                }
                if let Some(entry) = entry {
                    let mut summaries: Vec<_> = entry
                        .accounts
                        .values()
                        .filter(|saved| saved.has_vault_credential)
                        .map(|saved| {
                            let reading = retained_reading(provider, saved);
                            let mut windows = reading.map(|reading| reading.windows.clone());
                            if let Some(windows) = &mut windows {
                                mark_expired(windows, now);
                            }
                            SavedQuotaAccountSummary {
                                account_key: saved.account_key.clone(),
                                provider,
                                display_account: saved.display_account.clone(),
                                label: saved.label.clone(),
                                plan: saved.plan.clone(),
                                is_active: Some(&saved.account_key) == active,
                                last_active_at: saved.last_active_at,
                                last_fetched_at: reading.map(|reading| reading.fetched_at),
                                windows,
                            }
                        })
                        .collect();
                    summaries.sort_by_key(|saved| {
                        (
                            std::cmp::Reverse(saved.is_active),
                            std::cmp::Reverse(saved.last_active_at),
                        )
                    });
                    account.saved_accounts = Some(summaries);
                }
                account
            })
            .collect();
        QuotaSnapshot {
            accounts,
            history,
            updated_at: now,
        }
    }

    // CLI-only sessions are display-only. Do not create a switchable vault entry or
    // attach the sample to the last Windows account (the snapshot matches None to None).
    async fn cli_quota(path: &Path, cached: Option<&Memo>, manual: bool) -> Memo {
        let failed = |reason| memo(None, agy_unavailable(now_ms(), reason), manual);
        let identity = match agy::cli_account(path).await {
            Ok(Some(identity)) => identity,
            Ok(None) => return failed(SIGNED_OUT),
            Err(_) => return failed(AGY_LOOKUP),
        };
        let provider = QuotaProvider::Antigravity;
        let key = account_key(provider, &identity);
        if let Some(hit) = cached.filter(|m| {
            !manual
                && m.key.is_none()
                && m.at.elapsed() < CACHE
                && m.reading.account_key.as_ref() == Some(&key)
                && m.reading.status == QuotaAccountStatus::Ok
                && agy::retains_reading(provider, &m.reading)
        }) {
            return hit.clone();
        }

        let windows = match agy::sample_at(path).await {
            Ok(windows) => windows,
            Err(reason) => return failed(reason),
        };
        match agy::cli_account(path).await {
            Ok(Some(current)) if current == identity => {}
            Ok(Some(_)) => return failed(AGY_ACCOUNT_CHANGED),
            Ok(None) => return failed(SIGNED_OUT),
            Err(_) => return failed(AGY_LOOKUP),
        }
        let mut reading = unavailable(provider, now_ms(), NO_WINDOWS);
        reading.status = QuotaAccountStatus::Ok;
        reading.reason = None;
        reading.source = Some(agy::SOURCE.to_owned());
        reading.email = Some(mask_display_account(&identity, None));
        reading.account_key = Some(key);
        reading.windows = windows;
        memo(None, reading, manual)
    }

    async fn refresh_one(
        &self,
        env: &ProviderEnv,
        provider: QuotaProvider,
        index: &mut ProviderIndex,
        cached: Option<&Memo>,
        manual: bool,
    ) -> Memo {
        let now = now_ms();
        let antigravity = provider == QuotaProvider::Antigravity;
        let result = self.read_current(env, provider, index, false).await;
        let mut creds = match result {
            Ok(Some(creds)) => creds,
            Ok(None) => {
                index.active_account_key = None;
                let reading = if antigravity {
                    if let Some(path) = &self.agy_cli {
                        return Self::cli_quota(path, cached, manual).await;
                    }
                    agy_unavailable(now, SIGNED_OUT)
                } else {
                    unavailable(provider, now, SIGNED_OUT)
                };
                return memo(None, reading, manual);
            }
            Err(error) => {
                let reason = match (provider, error) {
                    (QuotaProvider::Antigravity, QuotaError::Unsupported) => AGY_WINDOWS,
                    (QuotaProvider::Antigravity, _) => AGY_LOOKUP,
                    _ => LOOKUP,
                };
                if antigravity {
                    index.active_account_key = None;
                    return memo(None, agy_unavailable(now, reason), manual);
                }
                let active = index.active_account_key.clone();
                let previous = active.as_ref().and_then(|key| index.accounts.get(key));
                let reading = reconcile(unavailable(provider, now, reason), previous);
                return memo(active, reading, manual);
            }
        };

        let key = creds.key(provider);
        let expired = !antigravity && creds.expires_at.is_some_and(|at| at <= now);
        let cached = cached.filter(|cached| {
            !manual
                && !expired
                && cached.key.as_deref() == Some(&key)
                && cached.at.elapsed() < CACHE
                && (!antigravity
                    || (cached.reading.status == QuotaAccountStatus::Ok
                        && agy::retains_reading(provider, &cached.reading)))
        });
        let agy_sample = if antigravity && cached.is_none() {
            let sample = match &self.agy_sampler {
                Some(sample) => sample().await,
                None => Err(agy::COMMAND_NOT_FOUND),
            };
            let reason = match self.read_current(env, provider, index, false).await {
                Ok(Some(current)) if current.key(provider) == key => {
                    creds = current;
                    None
                }
                Ok(Some(_)) => Some(AGY_ACCOUNT_CHANGED),
                Ok(None) => Some(SIGNED_OUT),
                Err(_) => Some(AGY_LOOKUP),
            };
            if let Some(reason) = reason {
                index.active_account_key = None;
                return memo(None, agy_unavailable(now_ms(), reason), manual);
            }
            Some(sample)
        } else {
            None
        };

        if self.adopt(provider, index, &creds, now).is_err() {
            tracing::warn!(
                provider = provider.as_str(),
                "Quota credential backup could not be updated"
            );
            let mut account = if antigravity {
                agy_unavailable(now, LOOKUP)
            } else {
                unavailable(provider, now, LOOKUP)
            };
            account.account_key = Some(key.clone());
            account.email = Some(creds.display.clone());
            return memo(index.active_account_key.clone(), account, manual);
        }
        let warning = match provider {
            QuotaProvider::Antigravity => Some(AGY_OFFICIAL_USAGE_ONLY.to_owned()),
            QuotaProvider::Claude if claude_override(env) => Some(CLAUDE_WARNING.to_owned()),
            _ => None,
        };
        if let Some(cached) = cached {
            return Memo {
                key: cached.key.clone(),
                at: cached.at,
                manual: cached.manual,
                reading: QuotaAccount {
                    warning_code: if antigravity { None } else { warning },
                    ..cached.reading.clone()
                },
            };
        }

        let mut reading = unavailable(provider, now, NO_WINDOWS);
        reading.account_key = Some(key.clone());
        reading.email = Some(creds.display.clone());
        reading.plan = creds.plan.clone();
        reading.warning_code = warning;
        let in_cooldown = provider == QuotaProvider::Claude
            && !manual
            && index.claude429_cooldown_until.is_some_and(|until| now < until);

        if let Some(sample) = agy_sample {
            match sample {
                Ok(windows) => {
                    reading.windows = windows;
                    reading.source = Some(agy::SOURCE.into());
                    reading.status = QuotaAccountStatus::Ok;
                    reading.reason = None;
                    reading.warning_code = None;
                }
                Err(reason) => reading.reason = Some(reason.into()),
            }
        } else if expired || creds.access.is_none() {
            reading.reason = Some(EXPIRED.into());
        } else if in_cooldown {
            reading.reason = Some(http_reason(429));
        } else {
            match self.usage(env, provider, &creds).await {
                Ok(usage) => {
                    if provider == QuotaProvider::Claude {
                        index.claude429_cooldown_until = None;
                    }
                    reading.windows = usage.windows;
                    reading.source = Some(usage.source.into());
                    reading.plan = usage.plan.or(reading.plan);
                    reading.extras = usage.extras;
                    if !reading.windows.is_empty() {
                        reading.status = QuotaAccountStatus::Ok;
                        reading.reason = None;
                    }
                }
                Err(failure) => {
                    reading.reason = Some(failure.reason);
                    if let Some(seconds) = failure.retry_after
                        && provider == QuotaProvider::Claude
                    {
                        index.claude429_cooldown_until = Some(now_ms().saturating_add(seconds * 1000));
                    }
                }
            }
        }
        reading.fetched_at = now_ms();

        let previous = index.accounts.get_mut(&key).expect("adopted quota account");
        if reading.status == QuotaAccountStatus::Ok {
            let point = QuotaHistoryPoint {
                t: reading.fetched_at,
                v: reading
                    .windows
                    .iter()
                    .filter_map(|window| Some((window.key.clone(), window.used_percent?)))
                    .collect(),
            };
            if (!antigravity || !point.v.is_empty())
                && previous
                    .history
                    .last()
                    .is_none_or(|last| last.t != point.t || last.v != point.v)
            {
                previous.history.push(point);
            }
            previous.plan = reading.plan.clone();
            previous.last_reading = Some(reading.clone());
        } else if provider == QuotaProvider::Codex {
            let path = env.codex_home.join("sessions");
            let watermark = previous.session_not_before;
            let failed_at = reading.fetched_at;
            if let Ok(Some((fetched_at, windows))) =
                tokio::task::spawn_blocking(move || codex_rollout(&path, watermark)).await
            {
                reading.status = QuotaAccountStatus::Stale;
                reading.windows = windows;
                reading.fetched_at = fetched_at;
                reading.failed_at = Some(failed_at);
                reading.source = Some(CODEX_LOCAL.into());
            }
        }

        memo(Some(key), reconcile(reading, Some(previous)), manual)
    }

    pub(super) fn adopt(
        &self,
        provider: QuotaProvider,
        index: &mut ProviderIndex,
        creds: &Credential,
        now: i64,
    ) -> Result<(), QuotaError> {
        let key = creds.key(provider);
        if let Some(vault) = &self.vault {
            vault.put_secret(provider, &key, &creds.raw)?;
        }
        let changed = index.active_account_key.as_deref() != Some(&key);
        let previous_login = !index.accounts.is_empty();
        let saved = index.accounts.entry(key.clone()).or_insert_with(|| IndexedAccount {
            account_key: key.clone(),
            provider,
            display_account: creds.display.clone(),
            label: None,
            plan: creds.plan.clone(),
            has_vault_credential: self.vault.is_some(),
            last_active_at: now,
            session_not_before: 0,
            last_reading: None,
            history: Vec::new(),
        });
        saved.display_account = creds.display.clone();
        saved.has_vault_credential = self.vault.is_some();
        if changed {
            saved.last_active_at = now;
            if previous_login {
                saved.session_not_before = now;
            }
        }
        index.active_account_key = Some(key);
        Ok(())
    }

    pub(super) async fn read_current(
        &self,
        env: &ProviderEnv,
        provider: QuotaProvider,
        index: &ProviderIndex,
        codex_lock_held: bool,
    ) -> Result<Option<Credential>, QuotaError> {
        match provider {
            QuotaProvider::Antigravity => {
                let live = env.agy_live.as_ref().ok_or(QuotaError::Unsupported)?;
                live.read_entry(AGY_TARGET)?
                    .map(|raw| parse_credential(provider, raw))
                    .transpose()
            }
            QuotaProvider::Codex => {
                if !env.codex_home.try_exists()? {
                    return Ok(None);
                }
                let _lock = if codex_lock_held {
                    None
                } else {
                    Some(file_lock(&env.codex_home.join(".aionui-codex-auth.lock"), false).await?)
                };
                if !env.codex_file_mode()? {
                    return Err(QuotaError::StorageMode);
                }
                let Some(raw) = read_optional(&env.codex_auth())? else {
                    return Ok(None);
                };
                let raw = if serde_json::from_slice::<Value>(&raw).is_err() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    read_optional(&env.codex_auth())?.ok_or(QuotaError::Lookup)?
                } else {
                    raw
                };
                parse_credential(provider, raw).map(Some)
            }
            QuotaProvider::Claude => {
                let Some(raw) = read_optional(&env.claude_credentials())? else {
                    return Ok(None);
                };
                let credentials: Value = serde_json::from_slice(&raw).map_err(|_| QuotaError::Lookup)?;
                let profile = read_optional(&env.claude_profile)?
                    .map(|raw| serde_json::from_slice::<Value>(&raw).map_err(|_| QuotaError::Lookup))
                    .transpose()?;
                let live_owner = profile.as_ref().and_then(|profile| profile.get("oauthAccount"));
                let saved_owner = self.claude_vault_owner(index, &credentials)?;
                let owner = saved_owner.as_ref().or(live_owner);
                let wrapped = json!({"credentials": credentials, "oauthAccount": owner});
                parse_credential(provider, serde_json::to_vec(&wrapped).map_err(|_| QuotaError::Lookup)?).map(Some)
            }
        }
    }

    fn claude_vault_owner(&self, index: &ProviderIndex, credentials: &Value) -> Result<Option<Value>, QuotaError> {
        let Some(vault) = &self.vault else {
            return Ok(None);
        };
        let oauth = &credentials["claudeAiOauth"];
        let mut owner = None;
        for key in index.accounts.keys() {
            let raw = match vault.get_secret(QuotaProvider::Claude, key) {
                Ok(Some(raw)) => raw,
                Ok(None) => continue,
                Err(error) => return Err(error.into()),
            };
            let saved: Value = serde_json::from_slice(&raw).map_err(|_| QuotaError::Corrupt)?;
            let saved_oauth = &saved["credentials"]["claudeAiOauth"];
            let matched = ["refreshToken", "accessToken"]
                .into_iter()
                .any(|field| text(&oauth[field]).is_some_and(|token| text(&saved_oauth[field]) == Some(token)));
            if !matched {
                continue;
            }
            let candidate = &saved["oauthAccount"];
            if let (Some(live_id), Some(saved_id)) = (
                text(&oauth["accountUuid"]),
                text(&candidate["accountUuid"]).or_else(|| text(&saved_oauth["accountUuid"])),
            ) && live_id != saved_id
            {
                return Err(QuotaError::Corrupt);
            }
            if owner.as_ref().is_some_and(|existing| existing != candidate) {
                return Err(QuotaError::Corrupt);
            }
            owner = Some(candidate.clone());
        }
        Ok(owner)
    }

    async fn usage(
        &self,
        env: &ProviderEnv,
        provider: QuotaProvider,
        creds: &Credential,
    ) -> Result<Usage, UsageFailure> {
        let bearer = creds.access.as_deref().ok_or_else(|| UsageFailure::new(EXPIRED))?;
        match provider {
            QuotaProvider::Claude => {
                let json = fetch_json(
                    self.client
                        .get(&env.claude_usage_url)
                        .bearer_auth(bearer)
                        .header("anthropic-beta", "oauth-2025-04-20")
                        .header("Content-Type", "application/json"),
                )
                .await?;
                Ok(Usage {
                    windows: claude_windows(&json),
                    source: "Claude Code · OAuth usage",
                    plan: None,
                    extras: claude_extras(&json),
                })
            }
            QuotaProvider::Codex => {
                let mut request = self
                    .client
                    .get(&env.codex_usage_url)
                    .bearer_auth(bearer)
                    .header("User-Agent", "codex-cli");
                if let Some(id) = &creds.account_id {
                    request = request.header("ChatGPT-Account-Id", id);
                }
                let json = fetch_json(request).await?;
                Ok(Usage {
                    windows: codex_windows(&json),
                    source: "Codex · wham/usage",
                    plan: plan(&json["plan_type"]),
                    extras: codex_extras(&json),
                })
            }
            QuotaProvider::Antigravity => unreachable!("Antigravity quota is available through /usage"),
        }
    }
}

pub(super) fn provider_lock_path(env: &ProviderEnv, provider: QuotaProvider) -> PathBuf {
    env.lock_dir.join(format!("aionui-switch-{}.lock", provider.as_str()))
}

fn memo(key: Option<String>, reading: QuotaAccount, manual: bool) -> Memo {
    Memo {
        key,
        at: Instant::now(),
        manual,
        reading,
    }
}

fn unavailable(provider: QuotaProvider, now: i64, reason: impl Into<String>) -> QuotaAccount {
    QuotaAccount {
        provider,
        service_name: provider.service_name().into(),
        status: QuotaAccountStatus::Unavailable,
        windows: Vec::new(),
        fetched_at: now,
        failed_at: None,
        reason: Some(reason.into()),
        source: None,
        account_key: None,
        email: None,
        plan: None,
        extras: None,
        saved_accounts: None,
        warning_code: None,
    }
}

fn agy_unavailable(now: i64, reason: &str) -> QuotaAccount {
    QuotaAccount {
        warning_code: Some(AGY_OFFICIAL_USAGE_ONLY.into()),
        ..unavailable(QuotaProvider::Antigravity, now, reason)
    }
}

fn retained_reading(provider: QuotaProvider, saved: &IndexedAccount) -> Option<&QuotaAccount> {
    saved
        .last_reading
        .as_ref()
        .filter(|reading| agy::retains_reading(provider, reading))
}

fn reconcile(mut current: QuotaAccount, saved: Option<&IndexedAccount>) -> QuotaAccount {
    if !agy::retains_reading(current.provider, &current) {
        current.windows.clear();
    }
    if current.status == QuotaAccountStatus::Ok {
        return current;
    }
    let Some(previous) = saved.and_then(|saved| retained_reading(current.provider, saved)) else {
        return current;
    };
    if previous.windows.is_empty()
        || (current.status == QuotaAccountStatus::Stale && current.fetched_at > previous.fetched_at)
    {
        return current;
    }
    QuotaAccount {
        status: QuotaAccountStatus::Stale,
        reason: current.reason,
        failed_at: current.failed_at.or(Some(current.fetched_at)),
        warning_code: current.warning_code,
        ..previous.clone()
    }
}

pub(super) struct Credential {
    pub raw: Vec<u8>,
    identity: String,
    display: String,
    access: Option<String>,
    plan: Option<String>,
    account_id: Option<String>,
    expires_at: Option<i64>,
}

impl Credential {
    pub fn key(&self, provider: QuotaProvider) -> String {
        account_key(provider, &self.identity)
    }

    pub fn matches(&self, provider: QuotaProvider, key: &str) -> bool {
        match key.len() {
            32 => self.key(provider) == key,
            64 => {
                let mut digest = Sha256::new();
                digest.update(provider.as_str().as_bytes());
                digest.update(b"\0");
                digest.update(self.identity.as_bytes());
                hex::encode(digest.finalize()) == key
            }
            _ => false,
        }
    }
}

pub(super) fn parse_credential(provider: QuotaProvider, raw: Vec<u8>) -> Result<Credential, QuotaError> {
    let value: Value = serde_json::from_slice(&raw).map_err(|_| QuotaError::Corrupt)?;
    let (identity, account, org, access, refresh, plan, account_id, expires_at) = match provider {
        QuotaProvider::Antigravity => {
            let token = &value["token"];
            let claims = text(&token["id_token"])
                .or_else(|| text(&value["id_token"]))
                .and_then(jwt_claims);
            let email =
                text(&value["id_token_email"]).or_else(|| claims.as_ref().and_then(|claims| text(&claims["email"])));
            let access = text(&token["access_token"]);
            let refresh = text(&token["refresh_token"]);
            let identity = email
                .map(str::to_ascii_lowercase)
                .or_else(|| {
                    refresh
                        .or(access)
                        .map(|token| hex::encode(Sha256::digest(token.as_bytes())))
                })
                .ok_or(QuotaError::Corrupt)?;
            let account = email.map(str::to_owned).unwrap_or_else(|| "***".into());
            (
                identity,
                account,
                None,
                access,
                refresh,
                None,
                None,
                value_time(&token["expiry"]),
            )
        }
        QuotaProvider::Codex => {
            let tokens = &value["tokens"];
            let id = text(&tokens["id_token"])
                .and_then(jwt_claims)
                .ok_or(QuotaError::Corrupt)?;
            let auth = &id["https://api.openai.com/auth"];
            let email = text(&id["email"]).map(str::to_ascii_lowercase);
            let user = text(&auth["chatgpt_user_id"])
                .or_else(|| text(&id["sub"]))
                .or(email.as_deref())
                .ok_or(QuotaError::Corrupt)?;
            let account_id = text(&tokens["account_id"]).or_else(|| text(&auth["chatgpt_account_id"]));
            let identity = identity_pair(user, account_id)?;
            let account = email.as_deref().unwrap_or(user).to_owned();
            let tier = plan(&auth["chatgpt_plan_type"]);
            let org = tier
                .as_deref()
                .filter(|tier| tier.eq_ignore_ascii_case("team"))
                .map(|_| "Team");
            (
                identity,
                account,
                org,
                text(&tokens["access_token"]),
                text(&tokens["refresh_token"]),
                tier,
                account_id.map(str::to_owned),
                None,
            )
        }
        QuotaProvider::Claude => {
            let oauth = &value["credentials"]["claudeAiOauth"];
            let profile = &value["oauthAccount"];
            let credentials_id = text(&oauth["accountUuid"]);
            let profile_id = text(&profile["accountUuid"]);
            if credentials_id
                .zip(profile_id)
                .is_some_and(|(left, right)| left != right)
            {
                return Err(QuotaError::Corrupt);
            }
            let email = text(&profile["emailAddress"]).map(str::to_ascii_lowercase);
            let user = credentials_id
                .or(profile_id)
                .or(email.as_deref())
                .ok_or(QuotaError::Corrupt)?;
            let identity = identity_pair(user, text(&profile["organizationUuid"]))?;
            let account = email.as_deref().unwrap_or(user).to_owned();
            let org = text(&profile["organizationName"]).filter(|value| !value.contains('@'));
            (
                identity,
                account,
                org,
                text(&oauth["accessToken"]),
                text(&oauth["refreshToken"]),
                plan(&oauth["subscriptionType"]),
                None,
                value_time(&oauth["expiresAt"]),
            )
        }
    };
    if access.is_none() && refresh.is_none() {
        return Err(QuotaError::Corrupt);
    }
    Ok(Credential {
        identity,
        display: mask_display_account(&account, org),
        access: access.map(str::to_owned),
        plan,
        account_id,
        expires_at,
        raw,
    })
}

fn identity_pair(user: &str, tenant: Option<&str>) -> Result<String, QuotaError> {
    serde_json::to_string(&[user, tenant.unwrap_or_default()]).map_err(|_| QuotaError::Corrupt)
}

fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = BASE64_URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| BASE64_URL_SAFE.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn claude_override(env: &ProviderEnv) -> bool {
    let value = fs::read(env.claude_home.join("settings.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
    value.is_some_and(|value| {
        ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"]
            .into_iter()
            .any(|key| text(&value["env"][key]).is_some())
    })
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|text| !text.is_empty())
}

fn plan(value: &Value) -> Option<String> {
    text(value)
        .filter(|value| value.len() <= 120 && !value.contains('@'))
        .map(str::to_owned)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| text(value)?.parse().ok())
        .filter(|value| value.is_finite())
}

fn seconds(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| text(value)?.trim_end_matches('s').parse().ok())
        .filter(|seconds| *seconds > 0)
}

fn percent(value: &Value) -> Option<f64> {
    number(value).filter(|value| (0.0..=100.0).contains(value))
}

fn sanitize_key(label: &str) -> String {
    label
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase()
}

fn duration_label(seconds: u64) -> (String, String) {
    if seconds.is_multiple_of(86_400) {
        return (format!("{}d", seconds / 86_400), format!("{} days", seconds / 86_400));
    }
    if seconds.is_multiple_of(3600) {
        return (format!("{}h", seconds / 3600), format!("{} hours", seconds / 3600));
    }
    (format!("{}m", seconds / 60), format!("{} min", seconds / 60))
}

fn window(key: String, used: f64, reset: &Value, duration: Option<u64>) -> QuotaWindow {
    let (label, long_label) = duration
        .map(duration_label)
        .unwrap_or_else(|| ("Quota".into(), "Quota window".into()));
    QuotaWindow {
        key,
        label,
        long_label,
        used_percent: Some(used),
        resets_at: value_time(reset).and_then(utc_string),
        window_seconds: duration,
        expired_pending_refresh: None,
    }
}

fn mark_expired(windows: &mut [QuotaWindow], now: i64) {
    for window in windows {
        window.expired_pending_refresh = window
            .resets_at
            .as_deref()
            .and_then(parse_time)
            .filter(|at| *at <= now)
            .map(|_| true);
    }
}

fn claude_windows(body: &Value) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();
    let mut keys = HashSet::new();
    for limit in body["limits"].as_array().into_iter().flatten() {
        let (key, duration, model) = match text(&limit["kind"]) {
            Some("session") => ("five_hour".into(), 18_000, None),
            Some("weekly_all") => ("seven_day".into(), 604_800, None),
            Some("weekly_scoped") => {
                let Some(model) = text(&limit["scope"]["model"]["display_name"])
                    .or_else(|| text(&limit["scope"]["model"]))
                    .or_else(|| text(&limit["model"]))
                    .filter(|model| !model.contains('@'))
                else {
                    continue;
                };
                (format!("seven_day_{}", sanitize_key(model)), 604_800, Some(model))
            }
            _ => continue,
        };
        if let Some(used) = percent(&limit["percent"])
            && keys.insert(key.clone())
        {
            let mut entry = window(key, used, &limit["resets_at"], Some(duration));
            if let Some(model) = model {
                entry.label = format!("7d {model}");
                entry.long_label = format!("7 days · {model}");
            }
            windows.push(entry);
        }
    }
    for (key, duration) in [
        ("five_hour", 18_000),
        ("seven_day", 604_800),
        ("seven_day_sonnet", 604_800),
        ("seven_day_opus", 604_800),
    ] {
        let legacy = &body[key];
        if !keys.contains(key)
            && let Some(used) = percent(&legacy["utilization"])
        {
            windows.push(window(key.into(), used, &legacy["resets_at"], Some(duration)));
        }
    }
    windows
}

fn claude_extras(body: &Value) -> Option<QuotaExtras> {
    let extra = &body["extra_usage"];
    extra.as_object()?;
    Some(QuotaExtras {
        extra_usage: Some(QuotaExtraUsage {
            enabled: extra["is_enabled"] == true || extra["enabled"] == true,
            used: number(&extra["used_credits"]).map(|cents| cents / 100.0),
            limit: number(&extra["monthly_limit"]).map(|cents| cents / 100.0),
            utilization: percent(&extra["utilization"]),
            currency: plan(&extra["currency"]).or_else(|| Some("USD".into())),
        }),
        ..QuotaExtras::default()
    })
}

fn codex_windows(body: &Value) -> Vec<QuotaWindow> {
    [
        ("codex_primary", "primary_window"),
        ("codex_secondary", "secondary_window"),
    ]
    .into_iter()
    .filter_map(|(key, name)| {
        let entry = &body["rate_limit"][name];
        Some(window(
            key.into(),
            percent(&entry["used_percent"])?,
            &entry["reset_at"],
            seconds(&entry["limit_window_seconds"]),
        ))
    })
    .collect()
}

fn codex_extras(body: &Value) -> Option<QuotaExtras> {
    let reset = &body["rate_limit_reset_credits"];
    let credits = &body["credits"];
    let balance = credits["balance"]
        .as_number()
        .cloned()
        .map(CreditsBalance::Number)
        .or_else(|| {
            text(&credits["balance"])
                .filter(|value| number(&json!(value)).is_some())
                .map(|value| CreditsBalance::Text(value.to_owned()))
        });
    let extras = QuotaExtras {
        reset_cards_available: reset["available_count"].as_u64(),
        reset_cards_applicable: reset["applicable_available_count"].as_u64(),
        credits_balance: balance,
        credits_unlimited: (credits["unlimited"] == true).then_some(true),
        extra_usage: None,
    };
    (extras != QuotaExtras::default()).then_some(extras)
}

struct Usage {
    windows: Vec<QuotaWindow>,
    source: &'static str,
    plan: Option<String>,
    extras: Option<QuotaExtras>,
}

#[derive(Debug)]
struct UsageFailure {
    reason: String,
    retry_after: Option<i64>,
}

impl UsageFailure {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            retry_after: None,
        }
    }
}

fn http_reason(status: u16) -> String {
    format!("Usage endpoint returned HTTP {status}.")
}

async fn fetch_json(request: RequestBuilder) -> Result<Value, UsageFailure> {
    let response = request.send().await.map_err(|error| {
        UsageFailure::new(if error.is_timeout() {
            "Usage request timed out."
        } else {
            "Usage response could not be read."
        })
    })?;
    let status = response.status();
    if !status.is_success() {
        let retry_after = (status.as_u16() == 429).then(|| {
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<i64>().ok())
                .unwrap_or(600)
                .clamp(60, 3600)
        });
        return Err(UsageFailure {
            reason: http_reason(status.as_u16()),
            retry_after,
        });
    }
    response.json().await.map_err(|error| {
        UsageFailure::new(if error.is_timeout() {
            "Usage request timed out."
        } else {
            "Usage response could not be read."
        })
    })
}

fn codex_rollout(root: &Path, watermark: i64) -> Option<(i64, Vec<QuotaWindow>)> {
    let mut dirs = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let path = entry.path();
            if kind.is_dir() {
                dirs.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|extension| extension == "jsonl") {
                let modified = entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                files.push((modified, path));
            }
        }
    }
    files.sort_unstable_by(|left, right| right.cmp(left));
    files
        .into_iter()
        .take(20)
        .filter_map(|(_, path)| rollout_tail(&path, watermark))
        .max_by_key(|(at, _)| *at)
}

fn rollout_tail(path: &Path, watermark: i64) -> Option<(i64, Vec<QuotaWindow>)> {
    const TAIL: u64 = 2 * 1024 * 1024;
    let mut file = fs::File::open(path).ok()?;
    let offset = file.metadata().ok()?.len().saturating_sub(TAIL);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(TAIL).read_to_end(&mut bytes).ok()?;
    bytes
        .split(|byte| *byte == b'\n')
        .skip(usize::from(offset > 0))
        .filter_map(|line| {
            if !line
                .windows(b"\"rate_limits\"".len())
                .any(|fragment| fragment == b"\"rate_limits\"")
            {
                return None;
            }
            let entry: Value = serde_json::from_slice(line).ok()?;
            let at = parse_time(text(&entry["timestamp"])?)?;
            if at <= watermark {
                return None;
            }
            let limits = &entry["payload"]["rate_limits"];
            let windows: Vec<_> = [("codex_primary", "primary"), ("codex_secondary", "secondary")]
                .into_iter()
                .filter_map(|(key, side)| {
                    let item = &limits[side];
                    Some(window(
                        key.into(),
                        percent(&item["used_percent"])?,
                        &item["resets_at"],
                        seconds(&item["window_minutes"]).and_then(|minutes| minutes.checked_mul(60)),
                    ))
                })
                .collect();
            (!windows.is_empty()).then_some((at, windows))
        })
        .max_by_key(|(at, _)| *at)
}

fn value_time(value: &Value) -> Option<i64> {
    if let Some(at) = value.as_i64().filter(|at| *at > 0) {
        return if at < 100_000_000_000 {
            at.checked_mul(1000)
        } else {
            Some(at)
        };
    }
    parse_time(text(value)?)
}

fn days_in_year(year: i64) -> i64 {
    365 + i64::from(year % 4 == 0 && (year % 100 != 0 || year % 400 == 0))
}

fn month_lengths(year: i64) -> [i64; 12] {
    [
        31,
        28 + days_in_year(year) - 365,
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ]
}

fn parse_time(value: &str) -> Option<i64> {
    let value = value.as_bytes();
    let part = |start, end| std::str::from_utf8(value.get(start..end)?).ok()?.parse::<i64>().ok();
    if value.get(4) != Some(&b'-')
        || value.get(7) != Some(&b'-')
        || value.get(10) != Some(&b'T')
        || value.get(13) != Some(&b':')
        || value.get(16) != Some(&b':')
    {
        return None;
    }
    let (year, month, day) = (part(0, 4)?, usize::try_from(part(5, 7)?).ok()?, part(8, 10)?);
    let (hour, minute, second) = (part(11, 13)?, part(14, 16)?, part(17, 19)?);
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&minute)
        || !(0..60).contains(&second)
    {
        return None;
    }
    let months = month_lengths(year);
    if !(1..=months[month - 1]).contains(&day) {
        return None;
    }
    let mut zone = value.get(19..)?;
    let mut millis = 0;
    if let Some(fraction) = zone.strip_prefix(b".") {
        let count = fraction.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if count == 0 {
            return None;
        }
        for index in 0..3 {
            millis =
                10 * millis + i64::from(fraction.get(index).filter(|_| index < count).copied().unwrap_or(b'0') - b'0');
        }
        zone = &fraction[count..];
    }
    let offset = match zone {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] if [h1, h2, m1, m2].into_iter().all(u8::is_ascii_digit) => {
            let hours = 10 * i64::from(h1 - b'0') + i64::from(h2 - b'0');
            let minutes = 10 * i64::from(m1 - b'0') + i64::from(m2 - b'0');
            if hours >= 24 || minutes >= 60 {
                return None;
            }
            (if *sign == b'+' { 1 } else { -1 }) * (hours * 3600 + minutes * 60)
        }
        _ => return None,
    };
    let days = (1970..year).map(days_in_year).sum::<i64>() + months[..month - 1].iter().sum::<i64>() + day - 1;
    Some((days * 86_400 + hour * 3600 + minute * 60 + second - offset) * 1000 + millis)
}

fn utc_string(timestamp: i64) -> Option<String> {
    let mut day = timestamp.div_euclid(86_400_000);
    if !(0..=2_932_896).contains(&day) {
        return None;
    }
    let mut year = 1970;
    while day >= days_in_year(year) {
        day -= days_in_year(year);
        year += 1;
    }
    let mut month = 1;
    for length in month_lengths(year) {
        if day < length {
            break;
        }
        day -= length;
        month += 1;
    }
    let second = timestamp.div_euclid(1000).rem_euclid(86_400);
    let hour = second / 3600;
    let minute = second / 60 % 60;
    let second = second % 60;
    let day = day + 1;
    let millis = timestamp.rem_euclid(1000);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::quota::switcher::NoopQuotaSessionReaper;
    use crate::quota::vault::InMemoryVaultBackend;

    const AGY_FIRST: &[u8] = br#"{"id_token_email":"first@example.com","token":{"refresh_token":"first"}}"#;
    const AGY_SECOND: &[u8] = br#"{"id_token_email":"second@example.com","token":{"refresh_token":"second"}}"#;

    fn mock_agy(service: &mut QuotaService, result: impl Fn() -> AgySample + Send + Sync + 'static) {
        service.agy_sampler = Some(Box::new(move || {
            let result = result();
            Box::pin(async move { result })
        }));
    }

    fn mock_agy_window(percent: f64) -> Vec<QuotaWindow> {
        vec![window("agy_gemini_5h".into(), percent, &Value::Null, Some(18_000))]
    }

    fn fixture(root: &tempfile::TempDir) -> (ProviderEnv, Arc<InMemoryVaultBackend>) {
        let vault = Arc::new(InMemoryVaultBackend::default());
        let mut env = ProviderEnv::new(root.path().to_owned());
        env.lock_dir = root.path().join("locks");
        env.agy_live = Some(vault.clone());
        fs::create_dir(&env.lock_dir).unwrap();
        (env, vault)
    }

    fn service(root: &tempfile::TempDir, env: ProviderEnv, vault: Arc<InMemoryVaultBackend>) -> QuotaService {
        QuotaService::new(
            root.path().join("data"),
            Some(env),
            Some(vault),
            Arc::new(NoopQuotaSessionReaper),
            Arc::new(|_| Ok(Vec::new())),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn agy_saved_readings_and_history_require_the_exact_cli_source() {
        let root = tempfile::tempdir().unwrap();
        let (env, vault) = fixture(&root);
        let service = service(&root, env, vault);
        let provider = QuotaProvider::Antigravity;
        let now = now_ms();

        for source in [
            None,
            Some("retrieveUserQuotaSummary · v1internal"),
            Some("Antigravity CLI · /usage"),
            Some("Antigravity CLI · agy -p /usage (legacy)"),
            Some("Antigravity CLI · agy -p /usage"),
        ] {
            let mut index = AccountsIndex::default();
            let entry = index.providers.entry(provider).or_default();
            let mut keys = Vec::new();
            for email in ["inactive@example.com", "active@example.com"] {
                let raw = serde_json::to_vec(&json!({
                    "id_token_email": email,
                    "token": {"refresh_token": "fixture"}
                }))
                .unwrap();
                let creds = parse_credential(provider, raw).unwrap();
                service.adopt(provider, entry, &creds, now).unwrap();
                let key = creds.key(provider);
                let saved = entry.accounts.get_mut(&key).unwrap();
                saved.last_reading = Some(QuotaAccount {
                    status: QuotaAccountStatus::Ok,
                    source: source.map(str::to_owned),
                    windows: vec![window("agy_gemini_5h".into(), 25.0, &json!(now - 1000), Some(18_000))],
                    ..unavailable(provider, now, NO_WINDOWS)
                });
                saved.history.push(QuotaHistoryPoint {
                    t: now,
                    v: BTreeMap::from([("agy_gemini_5h".into(), 25.0)]),
                });
                keys.push(key);
            }

            let snapshot = service.snapshot(&QuotaCache {
                index: Some(index),
                ..Default::default()
            });
            let account = &snapshot.accounts[2];
            assert_eq!(account.account_key.as_ref(), Some(&keys[1]));
            let inactive = account
                .saved_accounts
                .as_ref()
                .unwrap()
                .iter()
                .find(|saved| saved.account_key == keys[0])
                .unwrap();
            assert!(!inactive.is_active);
            if source == Some("Antigravity CLI · agy -p /usage") {
                assert_eq!(account.status, QuotaAccountStatus::Ok);
                assert_eq!(account.windows[0].expired_pending_refresh, Some(true));
                assert_eq!(inactive.last_fetched_at, Some(now));
                assert_eq!(inactive.windows.as_ref().unwrap(), &account.windows);
                assert_eq!(snapshot.history[&provider][0].v["agy_gemini_5h"], 25.0);
            } else {
                assert!(account.windows.is_empty(), "{source:?}");
                assert_eq!(inactive.last_fetched_at, None, "{source:?}");
                assert_eq!(inactive.windows, None, "{source:?}");
                assert!(!snapshot.history.contains_key(&provider), "{source:?}");
            }
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn agy_cli_without_windows_entry_shows_usage_without_saving_a_login() {
        let root = tempfile::tempdir().unwrap();
        let (env, vault) = fixture(&root);
        let mut service = service(&root, env, vault.clone());
        let script = root.path().join("agy-fixture.cmd");
        fs::write(
            &script,
            concat!(
                "@echo off\r\n",
                "if \"%~1 %~2\"==\"login --status\" goto status\r\n",
                "if not \"%~1 %~2 %~3 %~4\"==\"-p /usage --output-format json\" exit /b 9\r\n",
                "echo Gemini Models\t5h\t75%%\t-\r\nexit /b 0\r\n",
                ":status\r\necho Signed in as fixture@example.com (Google OAuth).\r\nexit /b 0\r\n",
            ),
        )
        .unwrap();
        service.agy_cli = Some(script);
        let provider = QuotaProvider::Antigravity;
        let snap = service.refresh(Some(provider)).await.unwrap();
        let account = &snap.accounts[2];
        assert_eq!(account.status, QuotaAccountStatus::Ok, "{:?}", account.reason);
        assert_eq!(account.source.as_deref(), Some(agy::SOURCE));
        assert_eq!(account.windows.len(), 1);
        assert_eq!(account.email.as_deref(), Some("fi***e@example.com"));
        assert_eq!(account.warning_code, None);
        assert!(account.saved_accounts.as_ref().unwrap().is_empty());
        assert!(service.store.load().unwrap().providers[&provider].accounts.is_empty());
        assert!(vault.read_entry(AGY_TARGET).unwrap().is_none());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn agy_cli_rechecks_identity_before_using_cache_and_after_sampling() {
        let root = tempfile::tempdir().unwrap();
        let (env, vault) = fixture(&root);
        let mut service = service(&root, env, vault);
        let script = root.path().join("agy-fixture.cmd");
        service.agy_cli = Some(script.clone());
        let provider = QuotaProvider::Antigravity;
        let fixture = |status: &str, usage: &str| {
            fs::write(&script, format!(
                "@echo off\r\nif \"%~1\"==\"login\" goto status\r\n{usage}\r\nexit /b 0\r\n:status\r\n{status}\r\nexit /b 0\r\n"
            )).unwrap();
        };
        let first = "echo Signed in as first@example.com (Google OAuth).";
        let valid = "echo Gemini Models\t5h\t75%%\t-";
        fixture(first, valid);
        let initial = service.refresh(Some(provider)).await.unwrap();
        assert_eq!(initial.accounts[2].status, QuotaAccountStatus::Ok);
        fixture(first, "exit /b 9");
        let cached = service.get_quota().await.unwrap();
        assert_eq!(cached.accounts[2].windows, initial.accounts[2].windows);
        fixture("echo Signed in as second@example.com (Google OAuth).", "exit /b 9");
        let changed = service.get_quota().await.unwrap();
        assert!(changed.accounts[2].windows.is_empty());
        assert_eq!(
            changed.accounts[2].reason.as_deref(),
            Some("AGY /usage command failed.")
        );

        let swap = "if exist \"%~dp0switched\" goto second\r\necho Signed in as first@example.com\r\nexit /b 0\r\n:second\r\necho Signed in as second@example.com";
        for (status, expected) in [
            (swap, AGY_ACCOUNT_CHANGED),
            ("exit /b 1", SIGNED_OUT),
            ("echo bad", AGY_LOOKUP),
        ] {
            fixture(status, &format!("type nul > \"%~dp0switched\"\r\n{valid}"));
            let snap = service.refresh(Some(provider)).await.unwrap();
            assert_eq!(snap.accounts[2].reason.as_deref(), Some(expected), "{status}");
            assert!(snap.accounts[2].windows.is_empty());
            assert!(snap.accounts[2].email.is_none());
        }
    }

    #[tokio::test]
    async fn agy_refresh_preserves_accounts_without_using_legacy_usage() {
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let (env, vault) = fixture(&root);
        let http_probe = server.uri();
        let provider = QuotaProvider::Antigravity;
        let raw = br#"{"id_token_email":"fixture@example.com","token":{"access_token":"test","refresh_token":"test"}}"#;
        vault.write_entry(AGY_TARGET, "test", raw).unwrap();
        let mut service = service(&root, env, vault.clone());
        mock_agy(&mut service, || Ok(mock_agy_window(50.0)));
        service.client = Client::builder()
            .proxy(reqwest::Proxy::all(http_probe).unwrap())
            .build()
            .unwrap();

        let now = now_ms();
        let mut index = AccountsIndex::default();
        let entry = index.providers.entry(provider).or_default();
        let creds = parse_credential(provider, raw.to_vec()).unwrap();
        service.adopt(provider, entry, &creds, now).unwrap();
        let key = creds.key(provider);
        let saved = entry.accounts.get_mut(&key).unwrap();
        let legacy_window = window("legacy".into(), 25.0, &Value::Null, Some(18_000));
        saved.last_reading = Some(QuotaAccount {
            status: QuotaAccountStatus::Ok,
            windows: vec![legacy_window],
            ..unavailable(provider, now, NO_WINDOWS)
        });
        let legacy_point = QuotaHistoryPoint {
            t: now,
            v: BTreeMap::from([("legacy".into(), 25.0)]),
        };
        saved.history.push(legacy_point);
        service.store.save(&mut index, now).unwrap();

        let snapshot = service.refresh(Some(QuotaProvider::Codex)).await.unwrap();
        assert!(snapshot.accounts[2].windows.is_empty());
        assert!(!snapshot.history.contains_key(&provider));

        // A lookup error must neither revive legacy usage nor be reused after recovery.
        vault.write_entry(AGY_TARGET, "test", b"{").unwrap();
        let snapshot = service.get_quota().await.unwrap();
        assert_eq!(snapshot.accounts[2].status, QuotaAccountStatus::Unavailable);
        assert!(snapshot.accounts[2].windows.is_empty());
        assert_eq!(snapshot.accounts[2].account_key, None);
        assert!(!snapshot.history.contains_key(&provider));
        assert_eq!(
            snapshot.accounts[2].warning_code.as_deref(),
            Some(AGY_OFFICIAL_USAGE_ONLY)
        );

        vault.write_entry(AGY_TARGET, "test", raw).unwrap();
        let snapshot = service.get_quota().await.unwrap();
        let account = &snapshot.accounts[2];
        assert_eq!(account.status, QuotaAccountStatus::Ok);
        assert_eq!(account.warning_code, None);
        assert_eq!(account.source.as_deref(), Some("Antigravity CLI · agy -p /usage"));
        assert_eq!(account.reason, None);
        assert_eq!(account.windows, mock_agy_window(50.0));
        assert_eq!(
            snapshot.history[&provider][0].v,
            BTreeMap::from([("agy_gemini_5h".into(), 50.0)])
        );
        let summaries = account.saved_accounts.as_ref().unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].account_key, key);
        assert!(summaries[0].is_active);
        assert_eq!(summaries[0].windows.as_ref().unwrap(), &account.windows);
        let stored_index = service.store.load().unwrap();
        let stored = &stored_index.providers[&provider].accounts[&key];
        assert_eq!(stored.history, snapshot.history[&provider]);
        assert_eq!(stored.last_reading.as_ref().unwrap().windows, account.windows);

        vault.delete_entry(AGY_TARGET).unwrap();
        mock_agy(&mut service, || panic!("signed-out quota must not start AGY"));
        let signed_out = service.refresh(Some(provider)).await.unwrap();
        let account = &signed_out.accounts[2];
        assert_eq!(account.status, QuotaAccountStatus::Unavailable);
        assert_eq!(account.reason.as_deref(), Some(SIGNED_OUT));
        assert_eq!(account.warning_code.as_deref(), Some(AGY_OFFICIAL_USAGE_ONLY));
        assert!(!account.saved_accounts.as_ref().unwrap()[0].is_active);
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn agy_saved_accounts_can_still_be_switched_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let (env, vault) = fixture(&root);
        let mut service = service(&root, env, vault.clone());
        let count = AtomicUsize::new(0);
        mock_agy(&mut service, move || {
            Ok(mock_agy_window(
                [25.0, 75.0, 50.0][count.fetch_add(1, Ordering::SeqCst)],
            ))
        });
        let service = Arc::new(service);
        let provider = QuotaProvider::Antigravity;
        vault.write_entry(AGY_TARGET, "test", AGY_FIRST).unwrap();
        let snapshot = service.refresh(Some(provider)).await.unwrap();
        let first_key = snapshot.accounts[2].account_key.clone().unwrap();
        let first_at = snapshot.accounts[2].fetched_at;
        vault.write_entry(AGY_TARGET, "test", AGY_SECOND).unwrap();
        let snapshot = service.refresh(Some(provider)).await.unwrap();
        let second_key = snapshot.accounts[2].account_key.clone().unwrap();
        assert_eq!(snapshot.accounts[2].windows, mock_agy_window(75.0));
        let first = &snapshot.accounts[2].saved_accounts.as_ref().unwrap()[1];
        assert_eq!(first.account_key, first_key);
        assert!(!first.is_active);
        assert_eq!(first.last_fetched_at, Some(first_at));
        assert_eq!(first.windows.as_ref().unwrap(), &mock_agy_window(25.0));
        assert_eq!(snapshot.history[&provider][0].v["agy_gemini_5h"], 75.0);

        let snapshot = service
            .switch(
                "fixture-user".into(),
                SwitchQuotaAccountRequest {
                    provider,
                    account_key: first_key.clone(),
                    force: false,
                },
            )
            .await
            .unwrap();
        let account = &snapshot.accounts[2];
        assert_eq!(account.warning_code, None);
        assert_eq!(account.windows, mock_agy_window(50.0));
        let accounts = account.saved_accounts.as_ref().unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].account_key, first_key);
        assert!(accounts[0].is_active);
        assert_eq!(vault.read_entry(AGY_TARGET).unwrap().unwrap(), AGY_FIRST);

        let snapshot = service.remove_account(provider, &second_key).await.unwrap();
        let accounts = snapshot.accounts[2].saved_accounts.as_ref().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].account_key, first_key);
        assert!(accounts[0].is_active);
    }

    #[tokio::test]
    async fn agy_failures_only_fall_back_to_the_same_accounts_official_reading() {
        let provider = QuotaProvider::Antigravity;
        for reason in [
            "AGY CLI not found.",
            "AGY /usage timed out.",
            "AGY /usage command failed.",
            "AGY /usage returned no valid quota windows.",
        ] {
            let root = tempfile::tempdir().unwrap();
            let (env, vault) = fixture(&root);
            let mut service = service(&root, env, vault.clone());
            vault.write_entry(AGY_TARGET, "test", AGY_FIRST).unwrap();
            mock_agy(&mut service, || Ok(mock_agy_window(40.0)));
            let snapshot = service.refresh(Some(provider)).await.unwrap();
            let fresh = &snapshot.accounts[2];
            mock_agy(&mut service, || {
                panic!("a fresh reading for the same identity should be reused")
            });
            assert_eq!(service.get_quota().await.unwrap().accounts[2], *fresh);

            mock_agy(&mut service, move || Err(reason));
            let stale = service.refresh(Some(provider)).await.unwrap();
            let account = &stale.accounts[2];
            assert_eq!(account.status, QuotaAccountStatus::Stale, "{reason}");
            assert_eq!(account.windows, fresh.windows, "{reason}");
            assert_eq!(account.source, fresh.source, "{reason}");
            assert_eq!(account.fetched_at, fresh.fetched_at, "{reason}");
            assert!(
                account.failed_at.is_some_and(|time| time >= fresh.fetched_at),
                "{reason}"
            );
            assert_eq!(account.reason.as_deref(), Some(reason));
            assert_eq!(account.warning_code.as_deref(), Some(AGY_OFFICIAL_USAGE_ONLY));

            vault.write_entry(AGY_TARGET, "test", AGY_SECOND).unwrap();
            let failure = service.get_quota().await.unwrap();
            let account = &failure.accounts[2];
            assert_eq!(account.status, QuotaAccountStatus::Unavailable, "{reason}");
            assert_ne!(account.account_key, fresh.account_key, "{reason}");
            assert!(account.windows.is_empty(), "{reason}");
            assert_eq!(account.source, None, "{reason}");
            assert_eq!(account.reason.as_deref(), Some(reason));
            assert_eq!(account.warning_code.as_deref(), Some(AGY_OFFICIAL_USAGE_ONLY));
            assert!(!failure.history.contains_key(&provider), "{reason}");
        }
    }

    #[tokio::test]
    async fn agy_discards_a_sample_when_the_active_identity_changes() {
        let provider = QuotaProvider::Antigravity;
        for (after, reason) in [
            (Some(AGY_SECOND), AGY_ACCOUNT_CHANGED),
            (None, SIGNED_OUT),
            (Some(b"{".as_slice()), AGY_LOOKUP),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (env, vault) = fixture(&root);
            let mut service = service(&root, env, vault.clone());
            vault.write_entry(AGY_TARGET, "test", AGY_FIRST).unwrap();
            mock_agy(&mut service, || Ok(mock_agy_window(25.0)));
            let initial = service.refresh(Some(provider)).await.unwrap();
            let first = &initial.accounts[2];
            let vault = vault.clone();
            mock_agy(&mut service, move || {
                match after {
                    Some(raw) => vault.write_entry(AGY_TARGET, "test", raw).unwrap(),
                    None => {
                        vault.delete_entry(AGY_TARGET).unwrap();
                    }
                }
                Ok(mock_agy_window(99.0))
            });

            let snapshot = service.refresh(Some(provider)).await.unwrap();
            let observed = &snapshot.accounts[2];
            assert_eq!(observed.status, QuotaAccountStatus::Unavailable, "{reason}");
            assert_eq!(observed.reason.as_deref(), Some(reason));
            assert_eq!(observed.warning_code.as_deref(), Some(AGY_OFFICIAL_USAGE_ONLY));
            assert!(observed.windows.is_empty(), "{reason}");
            assert_eq!(observed.account_key, None, "{reason}");
            assert!(!snapshot.history.contains_key(&provider), "{reason}");
            let accounts = observed.saved_accounts.as_ref().unwrap();
            assert_eq!(accounts.len(), 1, "{reason}");
            assert_eq!(accounts[0].windows.as_ref().unwrap(), &first.windows);
            assert_eq!(accounts[0].last_fetched_at, Some(first.fetched_at));
            assert!(!accounts[0].is_active, "{reason}");
            let stored = service.store.load().unwrap();
            let entry = &stored.providers[&provider];
            assert_eq!(entry.accounts.len(), 1, "{reason}");
            let saved = &entry.accounts[first.account_key.as_ref().unwrap()];
            assert_eq!(saved.last_reading.as_ref().unwrap().windows, first.windows);
            assert_eq!(saved.history, initial.history[&provider]);
        }
    }

    #[tokio::test]
    async fn isolated_quota_never_starts_agy_or_exposes_saved_usage() {
        let root = tempfile::tempdir().unwrap();
        let (env, vault) = fixture(&root);
        let mut service = service(&root, env, vault.clone());
        let provider = QuotaProvider::Antigravity;
        vault.write_entry(AGY_TARGET, "test", AGY_FIRST).unwrap();
        mock_agy(&mut service, || Ok(mock_agy_window(25.0)));
        service.refresh(Some(provider)).await.unwrap();
        let mut isolated = service.isolated_copy().unwrap();
        mock_agy(&mut isolated, || panic!("an isolated quota request must not start AGY"));
        let snapshot = isolated.refresh(Some(provider)).await.unwrap();
        let account = &snapshot.accounts[2];
        assert_eq!(account.status, QuotaAccountStatus::Unavailable);
        assert_eq!(account.reason.as_deref(), Some(ISOLATED));
        assert_eq!(account.warning_code, None);
        assert!(account.windows.is_empty());
        assert!(account.saved_accounts.is_none());
        assert!(snapshot.history.is_empty());
    }

    #[tokio::test]
    async fn codex_reads_replaced_truncated_file_and_reports_unlimited() {
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let (mut env, vault) = fixture(&root);
        env.codex_usage_url = format!("{}/usage", server.uri());
        fs::create_dir(&env.codex_home).unwrap();
        fs::write(env.codex_auth(), b"{").unwrap();
        let path = env.codex_auth();
        let claims = BASE64_URL_SAFE_NO_PAD.encode(br#"{"email":"fixture@example.com","sub":"fixture"}"#);
        let raw =
            serde_json::to_vec(&json!({"tokens":{"id_token":format!("x.{claims}.x"),"access_token":"test"}})).unwrap();
        let service = service(&root, env.clone(), vault);
        let index = ProviderIndex::default();
        let read = service.read_current(&env, QuotaProvider::Codex, &index, false);
        tokio::pin!(read);
        assert!(futures_poll_pending(read.as_mut()).await);
        fs::write(path, raw).unwrap();
        assert!(read.await.unwrap().is_some());

        Mock::given(method("GET")).and(wiremock::matchers::path("/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rate_limit":{"primary_window":{"used_percent":37,"limit_window_seconds":18000,"reset_at":1_700_000_000}},
                "credits":{"unlimited":true,"balance":"10"}
            }))).expect(1).mount(&server).await;
        let account = &service.refresh(Some(QuotaProvider::Codex)).await.unwrap().accounts[1];
        assert_eq!(account.extras.as_ref().unwrap().credits_unlimited, Some(true));
        assert_eq!(account.windows[0].expired_pending_refresh, Some(true));
        assert_eq!(account.windows[0].used_percent, Some(37.0));
    }

    async fn futures_poll_pending<F: std::future::Future>(mut future: std::pin::Pin<&mut F>) -> bool {
        std::future::poll_fn(|context| std::task::Poll::Ready(future.as_mut().poll(context).is_pending())).await
    }

    #[test]
    fn codex_rollout_requires_event_timestamp_strictly_after_watermark() {
        let root = tempfile::tempdir().unwrap();
        let event = |timestamp: Value, used| {
            json!({
                "timestamp": timestamp, "payload":{"rate_limits":{"primary":{"used_percent":used}}}
            })
        };
        let at = parse_time("2026-12-01T12:00:00.000Z").unwrap();
        fs::write(
            root.path().join("rollout.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                event(json!("2026-12-01T12:00:00.000Z"), 20),
                event(json!("2026-12-01T12:00:01.000Z"), 30),
                event(Value::Null, 90)
            ),
        )
        .unwrap();
        let (timestamp, windows) = codex_rollout(root.path(), at).unwrap();
        assert_eq!(timestamp, at + 1000);
        assert_eq!(windows[0].used_percent, Some(30.0));
        assert!(codex_rollout(root.path(), at + 1000).is_none());
    }

    #[tokio::test]
    async fn claude_retains_token_owner_and_honors_usage_cooldown() {
        let server = MockServer::start().await;
        let root = tempfile::tempdir().unwrap();
        let (mut env, vault) = fixture(&root);
        env.claude_usage_url = format!("{}/usage", server.uri());
        fs::create_dir(&env.claude_home).unwrap();
        fs::write(
            env.claude_credentials(),
            br#"{"claudeAiOauth":{"accessToken":"old-access","refreshToken":"owner-token"}}"#,
        )
        .unwrap();
        fs::write(
            &env.claude_profile,
            br#"{"oauthAccount":{"accountUuid":"x","emailAddress":"owner@example.com"}}"#,
        )
        .unwrap();
        fs::write(
            env.claude_home.join("settings.json"),
            br#"{"env":{"ANTHROPIC_API_KEY":"fixture"}}"#,
        )
        .unwrap();
        let success = Mock::given(path("/usage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "limits":[{"kind":"session","percent":35}],
                "extra_usage":{"enabled":true,"used_credits":123,"monthly_limit":500,"utilization":24.6}
            })))
            .expect(1)
            .mount_as_scoped(&server)
            .await;
        let service = service(&root, env.clone(), vault);
        let snapshot = service.refresh(Some(QuotaProvider::Claude)).await.unwrap();
        let old_key = snapshot.accounts[0].account_key.clone();
        let account = &snapshot.accounts[0];
        assert_eq!(account.warning_code.as_deref(), Some(CLAUDE_WARNING));
        assert_eq!(
            account.extras.as_ref().unwrap().extra_usage.as_ref().unwrap().used,
            Some(1.23)
        );
        drop(success);

        fs::write(
            &env.claude_profile,
            br#"{"oauthAccount":{"accountUuid":"y","emailAddress":"other@example.com"}}"#,
        )
        .unwrap();
        Mock::given(path("/usage"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "120"))
            .expect(1)
            .mount(&server)
            .await;
        let snapshot = service.refresh(Some(QuotaProvider::Claude)).await.unwrap();
        assert_eq!(snapshot.accounts[0].account_key, old_key);
        assert_eq!(
            snapshot.accounts[0].reason.as_deref(),
            Some("Usage endpoint returned HTTP 429.")
        );
        {
            let mut cache = service.cache.lock().await;
            let index = service.index(&cache).unwrap();
            assert!(
                index.providers[&QuotaProvider::Claude]
                    .claude429_cooldown_until
                    .unwrap()
                    >= now_ms() + 119_000
            );
            QuotaService::forget(&mut cache, QuotaProvider::Claude);
        }
        let snapshot = service.get_quota().await.unwrap();
        assert_eq!(snapshot.accounts[0].status, QuotaAccountStatus::Stale);
    }
}
