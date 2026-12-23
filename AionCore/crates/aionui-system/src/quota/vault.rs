use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::types::{QuotaAccount, QuotaHistoryPoint, QuotaProvider};

const MAX_ENTRY_BYTES: usize = 2560;
const CHUNK_BYTES: usize = 2048;
const MAX_SECRET_BYTES: usize = 1024 * 1024;
const MAX_CHUNKS: usize = 528;

#[derive(Debug, thiserror::Error)]
pub enum QuotaVaultError {
    #[error("The quota vault account key is invalid")]
    InvalidAccountKey,
    #[error("The quota vault entry is corrupt")]
    Corrupted,
    #[error("The quota vault entry exceeds 2560 bytes")]
    BlobTooLarge,
    #[error("The quota vault backend is unavailable")]
    BackendUnavailable,
    #[error("Local account lookup is disabled in an isolated instance")]
    Isolated,
    #[error("The quota vault entry name is invalid")]
    InvalidEntryName,
    #[error("Windows Credential Manager operation failed ({0})")]
    Windows(i32),
    #[error("The quota vault payload exceeds the supported size")]
    PayloadTooLarge,
    #[error("The quota index could not be read or written")]
    IndexIo(#[from] std::io::Error),
}

pub trait VaultBackend: Send + Sync {
    fn read_entry(&self, target: &str) -> Result<Option<Vec<u8>>, QuotaVaultError>;

    fn write_entry(&self, target: &str, user_name: &str, blob: &[u8]) -> Result<(), QuotaVaultError>;

    fn delete_entry(&self, target: &str) -> Result<bool, QuotaVaultError>;
}

#[derive(Default)]
pub struct InMemoryVaultBackend {
    entries: Mutex<HashMap<String, Vec<u8>>>,
}

impl InMemoryVaultBackend {
    fn entries(&self) -> Result<MutexGuard<'_, HashMap<String, Vec<u8>>>, QuotaVaultError> {
        self.entries.lock().map_err(|_| QuotaVaultError::BackendUnavailable)
    }
}

impl VaultBackend for InMemoryVaultBackend {
    fn read_entry(&self, target: &str) -> Result<Option<Vec<u8>>, QuotaVaultError> {
        Ok(self.entries()?.get(&target.to_ascii_lowercase()).cloned())
    }

    fn write_entry(&self, target: &str, _user_name: &str, blob: &[u8]) -> Result<(), QuotaVaultError> {
        check_entry_size(blob.len())?;
        self.entries()?.insert(target.to_ascii_lowercase(), blob.to_vec());
        Ok(())
    }

    fn delete_entry(&self, target: &str) -> Result<bool, QuotaVaultError> {
        Ok(self.entries()?.remove(&target.to_ascii_lowercase()).is_some())
    }
}

fn check_entry_size(size: usize) -> Result<(), QuotaVaultError> {
    if size > MAX_ENTRY_BYTES {
        return Err(QuotaVaultError::BlobTooLarge);
    }
    Ok(())
}

pub fn isolated_runtime() -> bool {
    let namespace = std::env::var_os("AIONUI_AUTH_STORAGE_NAMESPACE");
    let e2e = std::env::var_os("AIONUI_E2E_TEST");
    let namespace = namespace.as_deref().map(std::ffi::OsStr::to_string_lossy);
    let e2e = e2e.as_deref().map(std::ffi::OsStr::to_string_lossy);
    isolated_settings(namespace.as_deref(), e2e.as_deref())
}

fn isolated_settings(namespace: Option<&str>, e2e: Option<&str>) -> bool {
    e2e == Some("1")
        || namespace
            .and_then(|value| value.trim().get(.."isolated-".len()))
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("isolated-"))
}

pub fn account_key(provider: QuotaProvider, canonical_identity: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(provider.as_str().as_bytes());
    digest.update(b"\0");
    digest.update(canonical_identity.as_bytes());
    hex::encode(&digest.finalize()[..16])
}

pub fn valid_account_key(key: &str) -> bool {
    matches!(key.len(), 32 | 64) && key.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn mask_display_account(raw_email_or_id: &str, org_suffix: Option<&str>) -> String {
    let mut masked = if let Some((local, domain)) = raw_email_or_id.rsplit_once('@') {
        let chars: Vec<char> = local.chars().collect();
        match chars.as_slice() {
            [first, second, _, .., last] => format!("{first}{second}***{last}@{domain}"),
            [first, _, ..] => format!("{first}***@{domain}"),
            _ => format!("***@{domain}"),
        }
    } else {
        let chars: Vec<char> = raw_email_or_id.chars().collect();
        if chars.len() > 6 {
            let first: String = chars[..3].iter().copied().collect();
            let last: String = chars[chars.len() - 2..].iter().copied().collect();
            format!("{first}***{last}")
        } else {
            "***".to_owned()
        }
    };

    if let Some(org) = org_suffix.map(str::trim).filter(|org| !org.is_empty()) {
        masked.push_str(" · ");
        masked.push_str(org);
    }
    masked
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum Payload {
    Inline { payload: String },
    ZstdInline { payload: String },
    ZstdChunked { chunks: usize },
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    v: u32,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot: Option<u8>,
    #[serde(flatten)]
    payload: Payload,
}

/// The service holds the provider file lock around each operation so that
/// separate Core processes cannot reuse or retire an in-use generation.
pub struct ChunkedVaultStore {
    backend: Arc<dyn VaultBackend>,
    transaction: Mutex<()>,
}

impl ChunkedVaultStore {
    pub fn new(backend: Arc<dyn VaultBackend>) -> Self {
        Self {
            backend,
            transaction: Mutex::new(()),
        }
    }

    pub fn get_secret(&self, provider: QuotaProvider, account_key: &str) -> Result<Option<Vec<u8>>, QuotaVaultError> {
        let target = vault_target(provider, account_key)?;
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| QuotaVaultError::BackendUnavailable)?;
        self.read_manifest(&target)?
            .map(|manifest| self.read_payload(&target, &manifest))
            .transpose()
    }

    pub fn put_secret(&self, provider: QuotaProvider, account_key: &str, raw: &[u8]) -> Result<(), QuotaVaultError> {
        let target = vault_target(provider, account_key)?;
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| QuotaVaultError::BackendUnavailable)?;
        if raw.len() > MAX_SECRET_BYTES {
            return Err(QuotaVaultError::PayloadTooLarge);
        }

        let previous = self.read_manifest(&target)?;
        let sha256 = hex::encode(Sha256::digest(raw));
        if previous
            .as_ref()
            .is_some_and(|prior| prior.sha256 == sha256 && self.read_payload(&target, prior).is_ok())
        {
            return Ok(());
        }

        let mut slot = None;
        let payload = if raw.len() <= 1800 {
            Payload::Inline {
                payload: BASE64_STANDARD.encode(raw),
            }
        } else {
            let compressed = zstd::stream::encode_all(raw, 3)?;
            if compressed.len() <= 1350 {
                Payload::ZstdInline {
                    payload: BASE64_STANDARD.encode(compressed),
                }
            } else {
                slot = Some(if previous.as_ref().and_then(|prior| prior.slot) == Some(1) {
                    2
                } else {
                    1
                });
                let chunks = compressed.chunks(CHUNK_BYTES);
                let count = chunks.len();
                if count > MAX_CHUNKS {
                    return Err(QuotaVaultError::PayloadTooLarge);
                }
                for (index, chunk) in chunks.enumerate() {
                    self.backend
                        .write_entry(&chunk_target(&target, slot, index + 1), "AionUi", chunk)?;
                }
                Payload::ZstdChunked { chunks: count }
            }
        };

        let manifest = Manifest {
            v: 1,
            sha256,
            slot,
            payload,
        };
        let bytes = serde_json::to_vec(&manifest).map_err(|_| QuotaVaultError::Corrupted)?;
        self.backend.write_entry(&target, "AionUi", &bytes)?;

        let live = match manifest.payload {
            Payload::ZstdChunked { chunks } => Some((slot, chunks)),
            _ => None,
        };
        if self.clean_chunks(&target, live).is_err() {
            tracing::warn!(
                provider = provider.as_str(),
                "Quota vault committed with pending chunk cleanup"
            );
        }
        Ok(())
    }

    pub fn delete_secret(&self, provider: QuotaProvider, account_key: &str) -> Result<bool, QuotaVaultError> {
        let target = vault_target(provider, account_key)?;
        let _guard = self
            .transaction
            .lock()
            .map_err(|_| QuotaVaultError::BackendUnavailable)?;
        let existed = self.backend.delete_entry(&target)?;
        self.clean_chunks(&target, None)?;
        Ok(existed)
    }

    fn clean_chunks(&self, target: &str, live: Option<(Option<u8>, usize)>) -> Result<(), QuotaVaultError> {
        let mut failure = None;
        for slot in [None, Some(1), Some(2)] {
            let first = live
                .filter(|(active, _)| *active == slot)
                .map_or(1, |(_, count)| count + 1);
            for index in first..=MAX_CHUNKS {
                if let Err(error) = self.backend.delete_entry(&chunk_target(target, slot, index)) {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn read_manifest(&self, target: &str) -> Result<Option<Manifest>, QuotaVaultError> {
        let Some(raw) = self.backend.read_entry(target)? else {
            return Ok(None);
        };
        check_entry_size(raw.len())?;
        let manifest: Manifest = serde_json::from_slice(&raw).map_err(|_| QuotaVaultError::Corrupted)?;
        if manifest.v != 1
            || manifest.sha256.len() != 64
            || !valid_account_key(&manifest.sha256)
            || !matches!(manifest.slot, None | Some(1 | 2))
            || (manifest.slot.is_some() && !matches!(manifest.payload, Payload::ZstdChunked { .. }))
        {
            return Err(QuotaVaultError::Corrupted);
        }
        Ok(Some(manifest))
    }

    fn read_payload(&self, target: &str, manifest: &Manifest) -> Result<Vec<u8>, QuotaVaultError> {
        let secret = match &manifest.payload {
            Payload::Inline { payload } => decode_base64(payload)?,
            Payload::ZstdInline { payload } => decompress(&decode_base64(payload)?)?,
            Payload::ZstdChunked { chunks } => {
                if !(1..=MAX_CHUNKS).contains(chunks) {
                    return Err(QuotaVaultError::Corrupted);
                }
                let mut compressed = Vec::with_capacity(chunks * CHUNK_BYTES);
                for index in 1..=*chunks {
                    let chunk = self
                        .backend
                        .read_entry(&chunk_target(target, manifest.slot, index))?
                        .ok_or(QuotaVaultError::Corrupted)?;
                    if chunk.is_empty() || chunk.len() > CHUNK_BYTES || (index < *chunks && chunk.len() != CHUNK_BYTES)
                    {
                        return Err(QuotaVaultError::Corrupted);
                    }
                    compressed.extend_from_slice(&chunk);
                }
                decompress(&compressed)?
            }
        };

        if hex::encode(Sha256::digest(&secret)) != manifest.sha256 {
            return Err(QuotaVaultError::Corrupted);
        }
        Ok(secret)
    }
}

fn vault_target(provider: QuotaProvider, key: &str) -> Result<String, QuotaVaultError> {
    if !valid_account_key(key) {
        return Err(QuotaVaultError::InvalidAccountKey);
    }
    Ok(format!("aionui:account-vault:{}:{key}", provider.as_str()))
}

fn chunk_target(target: &str, slot: Option<u8>, index: usize) -> String {
    match slot {
        Some(slot) => format!("{target}#g{slot}-{index}"),
        None => format!("{target}#{index}"),
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AccountsIndex {
    pub version: u32,
    pub updated_at: i64,
    pub providers: BTreeMap<QuotaProvider, ProviderIndex>,
}

impl Default for AccountsIndex {
    fn default() -> Self {
        Self {
            version: 2,
            updated_at: 0,
            providers: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct ProviderIndex {
    pub active_account_key: Option<String>,
    pub claude429_cooldown_until: Option<i64>,
    pub accounts: BTreeMap<String, IndexedAccount>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct IndexedAccount {
    pub account_key: String,
    pub provider: QuotaProvider,
    pub display_account: String,
    pub label: Option<String>,
    pub plan: Option<String>,
    pub has_vault_credential: bool,
    pub last_active_at: i64,
    pub session_not_before: i64,
    pub last_reading: Option<QuotaAccount>,
    pub history: Vec<QuotaHistoryPoint>,
}

pub(super) struct AccountsIndexStore {
    path: PathBuf,
}

impl AccountsIndexStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("quota-panel").join("accounts-index.json"),
        }
    }

    pub fn load(&self) -> Result<AccountsIndex, QuotaVaultError> {
        let Some(raw) = read_optional(&self.path)? else {
            return Ok(AccountsIndex::default());
        };
        let index: AccountsIndex = serde_json::from_slice(&raw).map_err(|_| QuotaVaultError::Corrupted)?;
        if index.version != 2 {
            return Err(QuotaVaultError::Corrupted);
        }
        Ok(index)
    }

    pub fn save(&self, index: &mut AccountsIndex, now: i64) -> Result<(), QuotaVaultError> {
        index.updated_at = now;
        for provider in index.providers.values_mut() {
            for account in provider.accounts.values_mut() {
                if let Some((local, _)) = account.display_account.rsplit_once('@')
                    && !local.contains("***")
                {
                    account.display_account = mask_display_account(&account.display_account, None);
                }
                if let Some(reading) = &mut account.last_reading {
                    reading.email = Some(account.display_account.clone());
                    reading.saved_accounts = None;
                }
                account
                    .history
                    .retain(|point| point.t >= now.saturating_sub(8 * 86_400_000));
                account.history.sort_by_key(|point| point.t);
                let excess = account.history.len().saturating_sub(2000);
                account.history.drain(..excess);
            }
        }
        let bytes = serde_json::to_vec(index).map_err(|_| QuotaVaultError::Corrupted)?;
        atomic_replace(&self.path, &bytes)?;
        Ok(())
    }
}

pub(super) fn read_optional(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn atomic_replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".aionui-{}.tmp", uuid::Uuid::now_v7()));
    let temporary = PathBuf::from(name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn decode_base64(payload: &str) -> Result<Vec<u8>, QuotaVaultError> {
    BASE64_STANDARD.decode(payload).map_err(|_| QuotaVaultError::Corrupted)
}

fn decompress(compressed: &[u8]) -> Result<Vec<u8>, QuotaVaultError> {
    let mut decoder = zstd::stream::read::Decoder::new(compressed).map_err(|_| QuotaVaultError::Corrupted)?;
    decoder.window_log_max(21).map_err(|_| QuotaVaultError::Corrupted)?;
    let mut secret = Vec::new();
    decoder
        .take((MAX_SECRET_BYTES + 1) as u64)
        .read_to_end(&mut secret)
        .map_err(|_| QuotaVaultError::Corrupted)?;
    if secret.len() > MAX_SECRET_BYTES {
        return Err(QuotaVaultError::Corrupted);
    }
    Ok(secret)
}

#[cfg(windows)]
pub use wincred::WinCredVaultBackend;

#[cfg(windows)]
mod wincred {
    use std::ffi::c_void;
    use std::io;
    use std::ptr::{NonNull, null_mut};

    use super::{QuotaVaultError, VaultBackend, check_entry_size, isolated_runtime};

    const CRED_TYPE_GENERIC: u32 = 1;
    const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
    const ERROR_NOT_FOUND: i32 = 1168;

    #[repr(C)]
    struct CredentialW {
        flags: u32,
        credential_type: u32,
        target_name: *mut u16,
        comment: *mut u16,
        last_written: [u32; 2],
        blob_size: u32,
        blob: *mut u8,
        persist: u32,
        attribute_count: u32,
        attributes: *mut c_void,
        target_alias: *mut u16,
        user_name: *mut u16,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn CredReadW(target: *const u16, credential_type: u32, flags: u32, out: *mut *mut CredentialW) -> i32;
        fn CredWriteW(credential: *mut CredentialW, flags: u32) -> i32;
        fn CredDeleteW(target: *const u16, credential_type: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    struct OwnedCredential(NonNull<CredentialW>);

    impl Drop for OwnedCredential {
        fn drop(&mut self) {
            // SAFETY: CredReadW returned the allocation owned by this guard.
            unsafe { CredFree(self.0.as_ptr().cast()) };
        }
    }

    #[derive(Default)]
    pub struct WinCredVaultBackend;

    impl VaultBackend for WinCredVaultBackend {
        fn read_entry(&self, target: &str) -> Result<Option<Vec<u8>>, QuotaVaultError> {
            let target = host_target(target)?;
            let mut result = null_mut();
            // SAFETY: The target is NUL-terminated and result points to writable storage.
            if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut result) } == 0 {
                let code = last_error();
                return if code == ERROR_NOT_FOUND {
                    Ok(None)
                } else {
                    Err(QuotaVaultError::Windows(code))
                };
            }
            let result = OwnedCredential(NonNull::new(result).ok_or(QuotaVaultError::Corrupted)?);
            // SAFETY: A successful CredReadW returned an initialized CredentialW.
            let credential = unsafe { result.0.as_ref() };
            let size = credential.blob_size as usize;
            check_entry_size(size)?;
            if size == 0 {
                return Ok(Some(Vec::new()));
            }
            if credential.blob.is_null() {
                return Err(QuotaVaultError::Corrupted);
            }
            // SAFETY: The blob belongs to the guarded allocation and spans blob_size bytes.
            let blob = unsafe { std::slice::from_raw_parts(credential.blob, size) };
            Ok(Some(blob.to_vec()))
        }

        fn write_entry(&self, target: &str, user_name: &str, blob: &[u8]) -> Result<(), QuotaVaultError> {
            let mut target = host_target(target)?;
            check_entry_size(blob.len())?;
            let mut user_name = wide_string(user_name)?;
            let mut blob = blob.to_vec();
            let mut credential = CredentialW {
                flags: 0,
                credential_type: CRED_TYPE_GENERIC,
                target_name: target.as_mut_ptr(),
                comment: null_mut(),
                last_written: [0, 0],
                blob_size: blob.len() as u32,
                blob: if blob.is_empty() { null_mut() } else { blob.as_mut_ptr() },
                persist: CRED_PERSIST_LOCAL_MACHINE,
                attribute_count: 0,
                attributes: null_mut(),
                target_alias: null_mut(),
                user_name: user_name.as_mut_ptr(),
            };
            // SAFETY: All input buffers are live for this synchronous call.
            if unsafe { CredWriteW(&mut credential, 0) } == 0 {
                return Err(QuotaVaultError::Windows(last_error()));
            }
            Ok(())
        }

        fn delete_entry(&self, target: &str) -> Result<bool, QuotaVaultError> {
            let target = host_target(target)?;
            // SAFETY: The target is NUL-terminated and valid for the duration of the call.
            if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
                return Ok(true);
            }
            let code = last_error();
            if code == ERROR_NOT_FOUND {
                Ok(false)
            } else {
                Err(QuotaVaultError::Windows(code))
            }
        }
    }

    fn host_target(target: &str) -> Result<Vec<u16>, QuotaVaultError> {
        if isolated_runtime() {
            return Err(QuotaVaultError::Isolated);
        }
        wide_string(target)
    }

    fn wide_string(value: &str) -> Result<Vec<u16>, QuotaVaultError> {
        if value.contains('\0') {
            return Err(QuotaVaultError::InvalidEntryName);
        }
        Ok(value.encode_utf16().chain(std::iter::once(0)).collect())
    }

    fn last_error() -> i32 {
        io::Error::last_os_error().raw_os_error().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn account_mask_counts_unicode_characters() {
        for (raw, org, expected) in [
            ("blink@example.com", None, "bl***k@example.com"),
            ("東京大阪@example.com", Some("Team"), "東京***阪@example.com · Team"),
            ("猫犬@example.com", None, "猫***@example.com"),
            ("x@example.com", None, "***@example.com"),
            ("abcdefg", None, "abc***fg"),
            ("abcdef", Some(" "), "***"),
        ] {
            assert_eq!(mask_display_account(raw, org), expected);
        }
    }

    #[test]
    fn account_keys_require_one_of_the_two_supported_lengths() {
        let key = account_key(QuotaProvider::Codex, "fixture");
        assert_eq!(key.len(), 32);
        assert!(valid_account_key(&key));
        assert!(valid_account_key(&"a".repeat(64)));
        assert!(!valid_account_key(&"a".repeat(33)));
        assert!(!valid_account_key(&"A".repeat(32)));
        assert_ne!(key, account_key(QuotaProvider::Claude, "fixture"));
    }

    #[test]
    fn isolated_settings_match_without_mutating_process_environment() {
        assert!(isolated_settings(Some("  IsOLaTeD-fixture "), None));
        assert!(isolated_settings(None, Some("1")));
        assert!(!isolated_settings(Some("production"), Some("0")));
        assert!(!isolated_settings(Some("測isolated-fixture"), None));
    }

    #[test]
    fn memory_backend_enforces_the_wincred_entry_cap() {
        let backend = InMemoryVaultBackend::default();
        backend
            .write_entry("fixture", "test", &vec![0; MAX_ENTRY_BYTES])
            .unwrap();
        assert!(matches!(
            backend.write_entry("fixture", "test", &vec![0; MAX_ENTRY_BYTES + 1]),
            Err(QuotaVaultError::BlobTooLarge)
        ));
        assert_eq!(backend.read_entry("fixture").unwrap().unwrap().len(), MAX_ENTRY_BYTES);
        assert!(backend.delete_entry("fixture").unwrap());
        assert!(!backend.delete_entry("fixture").unwrap());
    }

    #[test]
    fn reads_inline_v1_and_rejects_wrong_digest() {
        let backend = Arc::new(InMemoryVaultBackend::default());
        let key = account_key(QuotaProvider::Claude, "fixture");
        let target = format!("aionui:account-vault:claude:{key}");
        let store = ChunkedVaultStore::new(backend.clone());
        let raw = b"offline fixture";
        let mut manifest = json!({
            "v": 1,
            "mode": "inline",
            "sha256": hex::encode(Sha256::digest(raw)),
            "payload": BASE64_STANDARD.encode(raw),
        });

        backend
            .write_entry(&target, "test", &serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        assert_eq!(store.get_secret(QuotaProvider::Claude, &key).unwrap().unwrap(), raw);

        manifest["payload"] = json!(BASE64_STANDARD.encode(b"changed fixture"));
        backend
            .write_entry(&target, "test", &serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        assert!(matches!(
            store.get_secret(QuotaProvider::Claude, &key),
            Err(QuotaVaultError::Corrupted)
        ));
    }

    #[test]
    fn reads_high_entropy_chunks_and_rejects_a_damaged_or_missing_chunk() {
        let backend = Arc::new(InMemoryVaultBackend::default());
        let key = account_key(QuotaProvider::Codex, "fixture");
        let target = format!("aionui:account-vault:codex:{key}");
        let store = ChunkedVaultStore::new(backend.clone());
        let mut state = 0x1a2b_3c4d_u32;
        let entropy: Vec<_> = (0..4200)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let raw = serde_json::to_vec(&json!({"fixture": BASE64_STANDARD.encode(entropy)})).unwrap();
        let compressed = zstd::stream::encode_all(raw.as_slice(), 3).unwrap();
        assert!(compressed.len() > CHUNK_BYTES);
        let chunks = compressed.chunks(CHUNK_BYTES);
        let manifest = json!({
            "v": 1,
            "mode": "zstd_chunked",
            "chunks": chunks.len(),
            "sha256": hex::encode(Sha256::digest(&raw)),
        });

        for (index, chunk) in chunks.enumerate() {
            backend
                .write_entry(&format!("{target}#{}", index + 1), "test", chunk)
                .unwrap();
        }
        backend
            .write_entry(&target, "test", &serde_json::to_vec(&manifest).unwrap())
            .unwrap();
        assert_eq!(store.get_secret(QuotaProvider::Codex, &key).unwrap().unwrap(), raw);

        let mut damaged = compressed[..CHUNK_BYTES].to_vec();
        damaged[0] ^= 1;
        let first = format!("{target}#1");
        backend.write_entry(&first, "test", &damaged).unwrap();
        assert!(matches!(
            store.get_secret(QuotaProvider::Codex, &key),
            Err(QuotaVaultError::Corrupted)
        ));
        assert!(backend.delete_entry(&first).unwrap());
        assert!(matches!(
            store.get_secret(QuotaProvider::Codex, &key),
            Err(QuotaVaultError::Corrupted)
        ));
    }

    struct FaultBackend {
        memory: InMemoryVaultBackend,
        fail_second_slot: std::sync::atomic::AtomicBool,
    }

    impl VaultBackend for FaultBackend {
        fn read_entry(&self, target: &str) -> Result<Option<Vec<u8>>, QuotaVaultError> {
            self.memory.read_entry(target)
        }

        fn write_entry(&self, target: &str, user_name: &str, blob: &[u8]) -> Result<(), QuotaVaultError> {
            if target.ends_with("#g2-2") && self.fail_second_slot.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(QuotaVaultError::BackendUnavailable);
            }
            self.memory.write_entry(target, user_name, blob)
        }

        fn delete_entry(&self, target: &str) -> Result<bool, QuotaVaultError> {
            self.memory.delete_entry(target)
        }
    }

    fn high_entropy(seed: u32) -> Vec<u8> {
        let mut state = seed;
        (0..6100)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    #[test]
    fn failed_generation_keeps_old_payload_and_delete_removes_all_slots() {
        let backend = Arc::new(FaultBackend {
            memory: InMemoryVaultBackend::default(),
            fail_second_slot: std::sync::atomic::AtomicBool::new(true),
        });
        let store = ChunkedVaultStore::new(backend.clone());
        let provider = QuotaProvider::Codex;
        let key = account_key(provider, "fixture");
        let old = high_entropy(42);
        let next = high_entropy(43);
        let target = vault_target(provider, &key).unwrap();

        store.put_secret(provider, &key, &old).unwrap();
        assert!(store.put_secret(provider, &key, &next).is_err());
        assert!(backend.read_entry(&format!("{target}#g2-1")).unwrap().is_some());
        assert_eq!(store.get_secret(provider, &key).unwrap(), Some(old));
        backend
            .fail_second_slot
            .store(false, std::sync::atomic::Ordering::Relaxed);
        store.put_secret(provider, &key, &next).unwrap();
        assert_eq!(store.get_secret(provider, &key).unwrap(), Some(next));
        backend.write_entry(&format!("{target}#5"), "test", b"orphan").unwrap();
        assert!(store.delete_secret(provider, &key).unwrap());
        assert_eq!(store.get_secret(provider, &key).unwrap(), None);
        assert!(backend.memory.entries().unwrap().is_empty());
    }

    #[test]
    fn index_sanitizes_reading_and_prunes_history() {
        let root = tempfile::tempdir().unwrap();
        let store = AccountsIndexStore::new(root.path());
        let provider = QuotaProvider::Claude;
        let key = account_key(provider, "fixture");
        let now = 9 * 86_400_000;
        let mut index = AccountsIndex::default();
        index.providers.entry(provider).or_default().accounts.insert(
            key.clone(),
            IndexedAccount {
                account_key: key.clone(),
                provider,
                display_account: "blink@example.com".into(),
                label: None,
                plan: None,
                has_vault_credential: true,
                last_active_at: now,
                session_not_before: 0,
                last_reading: Some(
                    serde_json::from_value(json!({
                        "provider": "claude",
                        "serviceName": "CLAUDE CODE",
                        "status": "ok",
                        "windows": [],
                        "fetchedAt": now,
                        "email": "blink@example.com",
                        "access_token": "never persisted",
                        "refresh_token": "never persisted"
                    }))
                    .unwrap(),
                ),
                history: std::iter::once(0)
                    .chain((0..2001).map(|offset| now - offset))
                    .map(|t| QuotaHistoryPoint { t, v: BTreeMap::new() })
                    .collect(),
            },
        );
        store.save(&mut index, now).unwrap();
        let text = fs::read_to_string(root.path().join("quota-panel").join("accounts-index.json")).unwrap();
        for secret in ["blink@example.com", "access_token", "refresh_token", "never persisted"] {
            assert!(!text.contains(secret));
        }
        assert!(text.contains("bl***k@example.com"));
        let index = store.load().unwrap();
        assert_eq!(index.providers[&provider].accounts[&key].history.len(), 2000);
        assert_eq!(index.providers[&provider].accounts[&key].history[0].t, now - 1999);
    }

    #[test]
    fn decompression_rejects_oversized_output() {
        let raw = vec![0; MAX_SECRET_BYTES + 1];
        let compressed = zstd::stream::encode_all(raw.as_slice(), 3).unwrap();
        assert!(matches!(decompress(&compressed), Err(QuotaVaultError::Corrupted)));
    }
}
