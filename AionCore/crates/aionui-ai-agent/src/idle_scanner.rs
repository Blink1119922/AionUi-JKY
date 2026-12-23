use std::sync::Arc;
use std::time::Duration;

use aionui_common::now_ms;
use async_trait::async_trait;
use tracing::{debug, info, warn};

use crate::task_manager::IWorkerTaskManager;

pub type AntigravityIdentityProbe = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub fn probe_antigravity_identity_fingerprint() -> Option<String> {
    if std::env::var("AIONUI_E2E_TEST").ok().as_deref() == Some("1")
        || std::env::var("AIONUI_AUTH_STORAGE_NAMESPACE")
            .ok()
            .is_some_and(|namespace| namespace.trim().to_ascii_lowercase().starts_with("isolated-"))
    {
        return None;
    }
    platform_antigravity_fingerprint()
}

#[cfg(not(windows))]
fn platform_antigravity_fingerprint() -> Option<String> {
    None
}

#[cfg(windows)]
fn platform_antigravity_fingerprint() -> Option<String> {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    const CRED_TYPE_GENERIC: u32 = 1;
    const ERROR_NOT_FOUND: i32 = 1168;

    #[repr(C)]
    struct CredentialW {
        _flags: u32,
        _kind: u32,
        _target_name: *mut u16,
        _comment: *mut u16,
        _last_written: [u32; 2],
        blob_size: u32,
        blob: *mut u8,
        _persist: u32,
        _attribute_count: u32,
        _attributes: *mut c_void,
        _target_alias: *mut u16,
        _user_name: *mut u16,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn CredReadW(target_name: *const u16, kind: u32, flags: u32, credential: *mut *mut CredentialW) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    struct CredentialBuffer(NonNull<CredentialW>);

    impl Drop for CredentialBuffer {
        fn drop(&mut self) {
            // SAFETY: this is the single allocation returned by a successful CredReadW.
            unsafe { CredFree(self.0.as_ptr().cast()) };
        }
    }

    let target: Vec<u16> = "gemini:antigravity\0".encode_utf16().collect();
    let mut credential = std::ptr::null_mut();
    // SAFETY: the target is NUL-terminated and credential is a writable out pointer.
    let succeeded = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) };
    if succeeded == 0 {
        return (std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NOT_FOUND))
            .then(|| "signed_out".to_owned());
    }

    let buffer = CredentialBuffer(NonNull::new(credential)?);
    // SAFETY: CredReadW returned this CREDENTIALW and buffer owns its lifetime.
    let credential = unsafe { buffer.0.as_ref() };
    if credential.blob.is_null() || credential.blob_size == 0 {
        return None;
    }
    // SAFETY: the blob belongs to the same allocation and its size is reported in bytes.
    let blob = unsafe { std::slice::from_raw_parts(credential.blob, credential.blob_size as usize) };
    antigravity_fingerprint_from_blob(blob)
}

#[cfg(any(windows, test))]
fn antigravity_fingerprint_from_blob(blob: &[u8]) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::Value;
    use sha2::{Digest, Sha256};

    fn nonempty(value: Option<&Value>) -> Option<&str> {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    fn jwt_email(jwt: &str) -> Option<String> {
        let mut parts = jwt.split('.');
        let _header = parts.next()?;
        let payload = parts.next()?;
        let _signature = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        let decoded = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
        let claims: Value = serde_json::from_slice(&decoded).ok()?;
        nonempty(claims.get("email")).map(str::to_lowercase)
    }

    let credential: Value = serde_json::from_slice(blob).ok()?;
    let identity = nonempty(credential.get("id_token_email"))
        .map(str::to_lowercase)
        .or_else(|| nonempty(credential.pointer("/token/id_token")).and_then(jwt_email))
        .or_else(|| nonempty(credential.get("id_token")).and_then(jwt_email))
        .or_else(|| {
            nonempty(credential.pointer("/token/refresh_token"))
                .or_else(|| nonempty(credential.pointer("/token/access_token")))
                .map(str::to_owned)
        })?;
    let mut digest = Sha256::new();
    digest.update(b"antigravity\0");
    digest.update(identity.as_bytes());
    Some(hex::encode(digest.finalize()))
}

/// Default idle timeout for solo (single-chat) ACP agents (10 minutes).
const DEFAULT_SOLO_IDLE_TIMEOUT_SECS: i64 = 10 * 60;

/// Default idle timeout for team sessions (30 minutes).
const DEFAULT_TEAM_IDLE_TIMEOUT_SECS: i64 = 30 * 60;

/// Default scan interval for idle agent cleanup (1 minute).
const DEFAULT_SCAN_INTERVAL_SECS: u64 = 60;

/// Environment variable overriding the solo (single-chat) idle timeout, in seconds.
const ENV_SOLO_IDLE_TIMEOUT_SECS: &str = "AIONUI_IDLE_TIMEOUT_SECS";
/// Environment variable overriding the team idle timeout, in seconds.
const ENV_TEAM_IDLE_TIMEOUT_SECS: &str = "AIONUI_TEAM_IDLE_TIMEOUT_SECS";
/// Environment variable overriding the idle scan interval, in seconds.
const ENV_IDLE_SCAN_INTERVAL_SECS: &str = "AIONUI_IDLE_SCAN_INTERVAL_SECS";

#[async_trait]
pub trait IdleCleanupCoordinator: Send + Sync {
    async fn cleanup_idle_conversations(
        &self,
        idle_conversation_ids: Vec<String>,
        idle_threshold_ms: i64,
    ) -> Vec<String>;
}

/// Start the background idle agent scanner.
///
/// Periodically scans active tasks and kills ACP agents that have been
/// idle (finished or warmup-only + no activity) beyond the configured threshold.
///
/// The scanner runs until the provided `shutdown` signal resolves.
pub fn start_idle_scanner(
    worker_task_manager: Arc<dyn IWorkerTaskManager>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    solo_timeout_secs: Option<i64>,
    team_timeout_secs: Option<i64>,
    scan_interval_secs: Option<u64>,
) -> tokio::task::JoinHandle<()> {
    start_idle_scanner_with_coordinator(
        worker_task_manager,
        shutdown,
        solo_timeout_secs,
        team_timeout_secs,
        scan_interval_secs,
        None,
    )
}

pub fn start_idle_scanner_with_coordinator(
    worker_task_manager: Arc<dyn IWorkerTaskManager>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    solo_timeout_secs: Option<i64>,
    team_timeout_secs: Option<i64>,
    scan_interval_secs: Option<u64>,
    idle_cleanup_coordinator: Option<Arc<dyn IdleCleanupCoordinator>>,
) -> tokio::task::JoinHandle<()> {
    start_idle_scanner_with_probe(
        worker_task_manager,
        shutdown,
        solo_timeout_secs,
        team_timeout_secs,
        scan_interval_secs,
        idle_cleanup_coordinator,
        Arc::new(probe_antigravity_identity_fingerprint),
    )
}

pub fn start_idle_scanner_with_probe(
    worker_task_manager: Arc<dyn IWorkerTaskManager>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    solo_timeout_secs: Option<i64>,
    team_timeout_secs: Option<i64>,
    scan_interval_secs: Option<u64>,
    idle_cleanup_coordinator: Option<Arc<dyn IdleCleanupCoordinator>>,
    probe: AntigravityIdentityProbe,
) -> tokio::task::JoinHandle<()> {
    let solo_threshold = solo_timeout_secs.unwrap_or(DEFAULT_SOLO_IDLE_TIMEOUT_SECS);
    let team_threshold = team_timeout_secs.unwrap_or(DEFAULT_TEAM_IDLE_TIMEOUT_SECS);
    let scan_interval = scan_interval_secs.unwrap_or(DEFAULT_SCAN_INTERVAL_SECS);
    info!(
        solo_timeout_secs = solo_threshold,
        team_timeout_secs = team_threshold,
        scan_interval_secs = scan_interval,
        "Starting idle agent scanner"
    );

    let mut last_ag_fingerprint = probe();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(scan_interval));

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    scan_and_cleanup(
                        &worker_task_manager,
                        solo_threshold * 1000,
                        team_threshold * 1000,
                        idle_cleanup_coordinator.clone(),
                        &probe,
                        &mut last_ag_fingerprint,
                    ).await;
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("Idle scanner received shutdown signal");
                        break;
                    }
                }
            }
        }

        info!("Idle scanner stopped");
    })
}

async fn check_antigravity_identity(
    manager: &dyn IWorkerTaskManager,
    probe: &AntigravityIdentityProbe,
    last_ag_fingerprint: &mut Option<String>,
) {
    const PROVIDER: &str = "antigravity";

    let Some(current) = probe() else {
        return;
    };
    if manager.has_active_provider_tasks(PROVIDER) {
        let (reaped, marked) = manager
            .reap_by_provider_if_fingerprint_mismatch(PROVIDER, &current)
            .await;
        let changed = last_ag_fingerprint
            .as_ref()
            .is_some_and(|previous| previous != &current);
        if changed || reaped > 0 || marked > 0 {
            let prefix =
                (current.len() == 64 && current.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| &current[..8]);
            info!(
                fingerprint_prefix = ?prefix,
                signed_out = (current == "signed_out"),
                reaped,
                marked,
                "Antigravity identity scan evaluated active sessions"
            );
        }
    }
    *last_ag_fingerprint = Some(current);
}

/// Perform one scan: detect a provider identity change, then clean up idle tasks.
pub(crate) async fn scan_and_cleanup(
    manager: &Arc<dyn IWorkerTaskManager>,
    solo_threshold_ms: i64,
    team_threshold_ms: i64,
    idle_cleanup_coordinator: Option<Arc<dyn IdleCleanupCoordinator>>,
    probe: &AntigravityIdentityProbe,
    last_ag_fingerprint: &mut Option<String>,
) {
    let started_at = now_ms();
    check_antigravity_identity(manager.as_ref(), probe, last_ag_fingerprint).await;
    let mut idle_ids = manager.collect_idle(solo_threshold_ms);

    if idle_ids.is_empty() {
        debug!(active_count = manager.active_count(), "Idle scan: no idle agents found");
        return;
    }

    if let Some(coordinator) = idle_cleanup_coordinator {
        let before_count = idle_ids.len();
        idle_ids = coordinator
            .cleanup_idle_conversations(idle_ids, team_threshold_ms)
            .await;
        let handled_count = before_count.saturating_sub(idle_ids.len());
        if handled_count > 0 {
            info!(
                handled_count,
                remaining_count = idle_ids.len(),
                "Idle scan: coordinator handled idle agents"
            );
        }
    }

    if idle_ids.is_empty() {
        info!(
            elapsed_ms = now_ms().saturating_sub(started_at),
            "Idle scan: cleanup completed by coordinator"
        );
        return;
    }

    let count = idle_ids.len();
    info!(count, "Idle scan: cleaning up idle agents");

    let mut waits = Vec::new();
    for id in idle_ids {
        let manager = Arc::clone(manager);
        waits.push(tokio::spawn(async move {
            info!(conversation_id = %id, "Idle scan: awaiting atomic idle recheck & agent shutdown");
            let _ = manager.kill_if_still_idle(&id, solo_threshold_ms).await;
        }));
    }

    for wait in waits {
        if let Err(error) = wait.await {
            debug!(error = %error, "Idle scan: cleanup task join failed");
        }
    }

    info!(
        count,
        elapsed_ms = now_ms().saturating_sub(started_at),
        "Idle scan: cleanup completed"
    );
}

/// Parse a positive `i64` seconds value, falling back to `default` on
/// missing/invalid input (non-numeric, empty, or `<= 0`).
fn parse_positive_i64(raw: Option<String>, var: &str, default: i64) -> i64 {
    match raw {
        None => default,
        Some(value) => match value.trim().parse::<i64>() {
            Ok(parsed) if parsed > 0 => parsed,
            _ => {
                warn!(env_var = var, value = %value, default, "invalid idle-cleanup env value; using default");
                default
            }
        },
    }
}

/// Parse a positive `u64` seconds value, falling back to `default` on
/// missing/invalid input (non-numeric, empty, or `== 0`).
fn parse_positive_u64(raw: Option<String>, var: &str, default: u64) -> u64 {
    match raw {
        None => default,
        Some(value) => match value.trim().parse::<u64>() {
            Ok(parsed) if parsed > 0 => parsed,
            _ => {
                warn!(env_var = var, value = %value, default, "invalid idle-cleanup env value; using default");
                default
            }
        },
    }
}

/// Resolve idle-cleanup config from raw env values. Pure — takes the raw
/// `Option<String>` values and does not read the environment, so it is unit
/// testable. Returns `(solo_timeout_secs, team_timeout_secs, scan_interval_secs)`.
fn resolve_idle_config(
    solo_raw: Option<String>,
    team_raw: Option<String>,
    scan_raw: Option<String>,
) -> (i64, i64, u64) {
    let solo = parse_positive_i64(solo_raw, ENV_SOLO_IDLE_TIMEOUT_SECS, DEFAULT_SOLO_IDLE_TIMEOUT_SECS);
    let team = parse_positive_i64(team_raw, ENV_TEAM_IDLE_TIMEOUT_SECS, DEFAULT_TEAM_IDLE_TIMEOUT_SECS);
    let scan = parse_positive_u64(scan_raw, ENV_IDLE_SCAN_INTERVAL_SECS, DEFAULT_SCAN_INTERVAL_SECS);
    (solo, team, scan)
}

/// Read the idle-cleanup env vars and resolve the effective config.
/// Returns `(solo_timeout_secs, team_timeout_secs, scan_interval_secs)`.
pub fn resolve_idle_config_from_env() -> (i64, i64, u64) {
    resolve_idle_config(
        std::env::var(ENV_SOLO_IDLE_TIMEOUT_SECS).ok(),
        std::env::var(ENV_TEAM_IDLE_TIMEOUT_SECS).ok(),
        std::env::var(ENV_IDLE_SCAN_INTERVAL_SECS).ok(),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use aionui_common::AgentKillReason;
    use async_trait::async_trait;

    use super::*;
    use crate::agent_task::AgentInstance;
    use crate::error::AgentError;
    use crate::types::BuildTaskOptions;

    struct RecordingTaskManager {
        idle_ids: Vec<String>,
        killed: Arc<Mutex<Vec<String>>>,
        collect_threshold: Arc<Mutex<Option<i64>>>,
        antigravity_active: std::sync::atomic::AtomicBool,
        provider_reaps: Mutex<Vec<(String, String)>>,
    }

    impl RecordingTaskManager {
        fn new(idle_ids: Vec<&str>) -> Self {
            Self {
                idle_ids: idle_ids.into_iter().map(str::to_owned).collect(),
                killed: Arc::new(Mutex::new(Vec::new())),
                collect_threshold: Arc::new(Mutex::new(None)),
                antigravity_active: std::sync::atomic::AtomicBool::new(false),
                provider_reaps: Mutex::new(Vec::new()),
            }
        }

        fn killed(&self) -> Vec<String> {
            self.killed.lock().unwrap().clone()
        }

        fn collect_threshold(&self) -> Option<i64> {
            *self.collect_threshold.lock().unwrap()
        }
    }

    #[async_trait]
    impl IWorkerTaskManager for RecordingTaskManager {
        fn get_task(&self, _conversation_id: &str) -> Option<AgentInstance> {
            None
        }

        async fn get_or_build_task(
            &self,
            _conversation_id: &str,
            _options: BuildTaskOptions,
        ) -> Result<AgentInstance, AgentError> {
            Err(AgentError::internal("not used"))
        }

        fn kill(&self, conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
            self.killed.lock().unwrap().push(conversation_id.to_owned());
            Ok(())
        }

        fn kill_and_wait(
            &self,
            conversation_id: &str,
            reason: Option<AgentKillReason>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            let _ = self.kill(conversation_id, reason);
            Box::pin(std::future::ready(()))
        }

        async fn clear(&self) {}

        fn active_count(&self) -> usize {
            self.idle_ids.len()
        }

        fn collect_idle(&self, idle_threshold_ms: i64) -> Vec<String> {
            *self.collect_threshold.lock().unwrap() = Some(idle_threshold_ms);
            self.idle_ids.clone()
        }

        fn has_active_provider_tasks(&self, provider: &str) -> bool {
            provider == "antigravity" && self.antigravity_active.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn reap_by_provider_if_fingerprint_mismatch(
            &self,
            provider: &str,
            current_fingerprint: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (usize, usize)> + Send>> {
            self.provider_reaps
                .lock()
                .unwrap()
                .push((provider.to_owned(), current_fingerprint.to_owned()));
            Box::pin(std::future::ready((0, 0)))
        }
    }

    struct RecordingCoordinator {
        seen: Arc<Mutex<Vec<String>>>,
        threshold: Arc<Mutex<Option<i64>>>,
    }

    #[async_trait]
    impl IdleCleanupCoordinator for RecordingCoordinator {
        async fn cleanup_idle_conversations(
            &self,
            idle_conversation_ids: Vec<String>,
            idle_threshold_ms: i64,
        ) -> Vec<String> {
            *self.threshold.lock().unwrap() = Some(idle_threshold_ms);
            self.seen.lock().unwrap().extend(idle_conversation_ids);
            vec!["solo".to_owned()]
        }
    }

    #[tokio::test]
    async fn scan_uses_coordinator_and_default_kills_only_unhandled_ids() {
        let manager_impl = Arc::new(RecordingTaskManager::new(vec!["team-lead", "solo"]));
        let manager: Arc<dyn IWorkerTaskManager> = manager_impl.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let coordinator: Arc<dyn IdleCleanupCoordinator> = Arc::new(RecordingCoordinator {
            seen: seen.clone(),
            threshold: Arc::new(Mutex::new(None)),
        });

        let probe: AntigravityIdentityProbe = Arc::new(|| None);
        let mut last_fingerprint = None;
        scan_and_cleanup(
            &manager,
            600_000,
            1_800_000,
            Some(coordinator),
            &probe,
            &mut last_fingerprint,
        )
        .await;

        assert_eq!(seen.lock().unwrap().clone(), vec!["team-lead", "solo"]);
        assert_eq!(manager_impl.killed(), vec!["solo"]);
    }

    #[tokio::test]
    async fn scan_passes_solo_to_collect_and_team_to_coordinator() {
        let manager_impl = Arc::new(RecordingTaskManager::new(vec!["team-lead", "solo"]));
        let manager: Arc<dyn IWorkerTaskManager> = manager_impl.clone();
        let coordinator_impl = Arc::new(RecordingCoordinator {
            seen: Arc::new(Mutex::new(Vec::new())),
            threshold: Arc::new(Mutex::new(None)),
        });
        let coordinator: Arc<dyn IdleCleanupCoordinator> = coordinator_impl.clone();

        let probe: AntigravityIdentityProbe = Arc::new(|| None);
        let mut last_fingerprint = None;
        scan_and_cleanup(
            &manager,
            600_000,
            1_800_000,
            Some(coordinator),
            &probe,
            &mut last_fingerprint,
        )
        .await;

        assert_eq!(manager_impl.collect_threshold(), Some(600_000));
        assert_eq!(*coordinator_impl.threshold.lock().unwrap(), Some(1_800_000));
    }

    #[tokio::test]
    async fn external_antigravity_account_switch_triggers_provider_reap() {
        use std::sync::atomic::Ordering;

        let recording = Arc::new(RecordingTaskManager::new(vec![]));
        let manager: Arc<dyn IWorkerTaskManager> = recording.clone();
        let current = Arc::new(Mutex::new(None::<String>));
        let probe: AntigravityIdentityProbe = Arc::new({
            let current = Arc::clone(&current);
            move || current.lock().unwrap().clone()
        });
        let mut last_fingerprint = None;
        let mut expected_reaps = Vec::new();
        for (active, reading, baseline) in [
            (true, Some("fp_account_a"), Some("fp_account_a")),
            (true, Some("fp_account_b"), Some("fp_account_b")),
            (true, Some("fp_account_b"), Some("fp_account_b")),
            (true, None, Some("fp_account_b")),
            (false, None, Some("fp_account_b")),
            (false, Some("fp_account_c"), Some("fp_account_c")),
            (true, Some("fp_account_c"), Some("fp_account_c")),
            (true, Some("signed_out"), Some("signed_out")),
        ] {
            recording.antigravity_active.store(active, Ordering::Relaxed);
            *current.lock().unwrap() = reading.map(str::to_owned);
            if active && let Some(fingerprint) = reading {
                expected_reaps.push(("antigravity".to_owned(), fingerprint.to_owned()));
            }
            scan_and_cleanup(&manager, 600_000, 1_800_000, None, &probe, &mut last_fingerprint).await;
            assert_eq!(last_fingerprint.as_deref(), baseline);
            assert_eq!(*recording.provider_reaps.lock().unwrap(), expected_reaps);
        }
    }

    #[test]
    fn antigravity_fingerprint_normalizes_email_and_uses_ordered_fallbacks() {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        use sha2::{Digest, Sha256};

        let fingerprint =
            |value: serde_json::Value| antigravity_fingerprint_from_blob(&serde_json::to_vec(&value).unwrap()).unwrap();
        let digest = |identity: &str| hex::encode(Sha256::digest(format!("antigravity\0{identity}")));
        let email = "sample@example.invalid";
        let payload = URL_SAFE_NO_PAD.encode(br#"{"email":" Sample@Example.Invalid "}"#);
        let jwt = format!("header.{payload}.signature");

        assert_eq!(
            fingerprint(serde_json::json!({
                "id_token_email": " Sample@Example.Invalid ",
                "token": { "refresh_token": "fixture-refresh" },
            })),
            digest(email)
        );
        assert_eq!(
            fingerprint(serde_json::json!({
                "token": { "id_token": "invalid", "refresh_token": "fixture-refresh" },
                "id_token": jwt,
            })),
            digest(email)
        );
        assert_eq!(
            fingerprint(serde_json::json!({
                "token": { "refresh_token": "fixture-refresh", "access_token": "fixture-access" },
            })),
            digest("fixture-refresh")
        );
        assert!(antigravity_fingerprint_from_blob(b"invalid").is_none());
        assert!(antigravity_fingerprint_from_blob(br#"{"token":{"refresh_token":" "}}"#).is_none());
    }

    #[test]
    fn resolve_idle_config_defaults_when_absent() {
        let (solo, team, scan) = resolve_idle_config(None, None, None);
        assert_eq!(solo, 600);
        assert_eq!(team, 1800);
        assert_eq!(scan, 60);
    }

    #[test]
    fn resolve_idle_config_parses_valid_values() {
        let (solo, team, scan) =
            resolve_idle_config(Some("300".to_string()), Some("300".to_string()), Some("10".to_string()));
        assert_eq!(solo, 300);
        assert_eq!(team, 300);
        assert_eq!(scan, 10);
    }

    #[test]
    fn resolve_idle_config_falls_back_on_invalid_values() {
        // negative, zero, non-numeric, empty -> defaults
        let (solo, team, scan) =
            resolve_idle_config(Some("-5".to_string()), Some("0".to_string()), Some("abc".to_string()));
        assert_eq!(solo, 600);
        assert_eq!(team, 1800);
        assert_eq!(scan, 60);

        let (solo2, _, _) = resolve_idle_config(Some("".to_string()), None, None);
        assert_eq!(solo2, 600);
    }
}
