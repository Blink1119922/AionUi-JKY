//! Antigravity (`agy acp`) stdio server helpers and unified runtime transport
//! resolution (`agy >= 1.5.1` vs legacy direct-CLI fallback).
//!
//! Primary-source evidence (`agy 1.5.8` / `1.5.12` live CLI + `agy changelog` + `agy acp --help`):
//! - `agy acp` speaks ACP protocolVersion `1` over newline-delimited JSON-RPC stdio
//!   (`--stdio` defaults to `true`).
//! - `session/resume` restores a persisted session without replaying historical
//!   `session/update` chunks (`agy changelog` `1.5.0`, live-verified on `1.5.8`/`1.5.12`).
//! - Sending a second `session/prompt` mid-turn steers the active turn cleanly,
//!   settling the superseded prompt RPC with `stopReason: "end_turn"` and finishing
//!   under the new prompt RPC (`agy changelog` `1.5.0`, live-verified on `1.5.8`).
//! - `agy acp` advertises `default`, `accept-edits`, and `plan` modes; AionUi's
//!   unattended `"yolo"` sentinel maps to `--dangerously-skip-permissions` at spawn
//!   plus wire mode `"accept-edits"` and reverse-RPC permission auto-approval.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use aionui_common::{CapabilityOrigin, CommandSpec, EnvVar, McpTransportCapabilities, ResolvedBackendCapabilities};
use aionui_process::Spawner;
use tokio::sync::Mutex as AsyncMutex;

use super::argv::FULL_AUTO_SENTINEL;
use crate::backend::cli_version::{CliVersionProbeError, parse_version, probe_cli_version_detailed, supports_agy_acp};
use crate::backend::{AcpConnection, AcpDialectOptions, acp_capabilities_for_dialect};
use crate::capability::{Capabilities, ModeInfo};

/// Environment variable forcing Antigravity back to the one-process-per-turn
/// legacy direct-CLI (`AntigravityConnection`) even when `agy >= 1.5.1`.
pub const ENV_ANTIGRAVITY_LEGACY_CLI: &str = "AIONUI_ANTIGRAVITY_LEGACY_CLI";

const HTTP2_CLIENT_DISABLE_TOKEN: &str = "http2client=0";

const TRANSPORT_HINT_UNKNOWN: u8 = 0;
const TRANSPORT_HINT_AGY_ACP: u8 = 1;
const TRANSPORT_HINT_DIRECT_CLI: u8 = 2;

const TRANSPORT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const POSITIVE_CACHE_TTL: Duration = Duration::from_secs(300);
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_TRANSPORT_PROBE_CACHE_ENTRIES: usize = 64;

/// Stable identity key for `TRANSPORT_PROBE_CACHE` (`Y02`): excludes volatile
/// `(file_len, modified_ns)` so upgrading/replacing the CLI binary on disk updates
/// the existing slot in place instead of leaking historical keys in the global map.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ProbeCacheKey {
    spawner_id: usize,
    program_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BinaryFileStamp {
    file_len: Option<u64>,
    modified_ns: Option<u128>,
}

#[derive(Debug, Clone)]
struct CachedProbeOutcome {
    stamp: BinaryFileStamp,
    reported_version: Option<String>,
    expires_at: Instant,
}

type SingleFlightSlot = Arc<AsyncMutex<Option<CachedProbeOutcome>>>;

static TRANSPORT_PROBE_CACHE: LazyLock<std::sync::Mutex<HashMap<ProbeCacheKey, SingleFlightSlot>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn probe_key_and_stamp(spawner: &Arc<dyn Spawner>, program: &Path) -> (ProbeCacheKey, BinaryFileStamp) {
    let spawner_id = Arc::as_ptr(spawner) as *const () as usize;
    let resolved = std::fs::canonicalize(program).unwrap_or_else(|_| program.to_path_buf());
    let (file_len, modified_ns) = match std::fs::metadata(&resolved) {
        Ok(meta) => (
            Some(meta.len()),
            meta.modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos()),
        ),
        Err(_) => (None, None),
    };
    (
        ProbeCacheKey {
            spawner_id,
            program_path: resolved,
        },
        BinaryFileStamp { file_len, modified_ns },
    )
}

/// Last runtime-probed Antigravity transport observed in this process, used ONLY
/// by synchronous zero-I/O callers (`backend_supports_midturn_delivery`) when the
/// legacy env override is unset. Async callers (`factory::antigravity`,
/// `ConversationService::static_supports_midturn_delivery`, and
/// `TeamCapabilityResolver::resolve_antigravity_transport_for_user`) run
/// `resolve_antigravity_transport`, which coalesces concurrent probes via a
/// single-flight per-binary metadata cache (`🔴 #15`).
static LAST_PROBED_TRANSPORT: AtomicU8 = AtomicU8::new(TRANSPORT_HINT_UNKNOWN);

/// Selected runtime transport for an Antigravity (`agy`) session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AntigravityTransport {
    /// Persistent `agy acp` stdio JSON-RPC server (`agy >= 1.5.1` and legacy override off).
    AgyAcp,
    /// Legacy one-process-per-turn `agy -p --output-format stream-json` fallback
    /// (`AIONUI_ANTIGRAVITY_LEGACY_CLI=1`, `agy < 1.5.1`, or version probe failure).
    DirectCli,
}

impl AntigravityTransport {
    pub fn is_acp(self) -> bool {
        matches!(self, Self::AgyAcp)
    }

    pub fn supports_midturn_delivery(self) -> bool {
        match self {
            Self::AgyAcp => true,
            Self::DirectCli => false,
        }
    }
}

/// Parse whether `AIONUI_ANTIGRAVITY_LEGACY_CLI` requests the legacy direct-CLI path.
pub fn antigravity_legacy_override_enabled(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Pure transport selector: use `agy acp` iff the legacy override env is off and
/// the probed `agy --version` satisfies `>= 1.5.1`. Missing/unparseable version
/// strings (`None` on probe failure) conservatively fall back to `DirectCli`.
pub fn resolve_antigravity_transport_from_version(
    legacy_override: Option<&str>,
    reported_version: Option<&str>,
) -> AntigravityTransport {
    if antigravity_legacy_override_enabled(legacy_override) {
        return AntigravityTransport::DirectCli;
    }
    if reported_version.is_some_and(supports_agy_acp) {
        AntigravityTransport::AgyAcp
    } else {
        AntigravityTransport::DirectCli
    }
}

/// Single authoritative runtime transport resolver shared across session build,
/// cold-start conversation capability summary, and team capability resolution.
///
/// Uses a per-`(spawner, canonical_path)` single-flight slot with in-place
/// `(file_len, mtime)` stamp validation and a 64-entry map cap (`Y02`). The
/// 15s budget covers cold starts that exceeded 5s in the field. Concurrent
/// HTTP `GET`s share one probe per binary, and a retry after a detected replacement
/// shares the same budget to stay below the 30s drift probe budget (`🔴 #15`).
/// Binary upgrades invalidate the existing slot without growing keys.
pub async fn resolve_antigravity_transport(
    spawner: &Arc<dyn Spawner>,
    cli_program: Option<&Path>,
    owner_tag: &str,
) -> (AntigravityTransport, Option<String>) {
    resolve_transport_with_probe(spawner, cli_program, |program| async move {
        probe_cli_version_detailed(spawner, &program, owner_tag).await
    })
    .await
}

async fn resolve_transport_with_probe<Fut: std::future::Future<Output = Result<String, CliVersionProbeError>>>(
    spawner: &Arc<dyn Spawner>,
    cli_program: Option<&Path>,
    mut probe: impl FnMut(PathBuf) -> Fut,
) -> (AntigravityTransport, Option<String>) {
    let legacy_override = std::env::var(ENV_ANTIGRAVITY_LEGACY_CLI).ok();
    if antigravity_legacy_override_enabled(legacy_override.as_deref()) {
        return (AntigravityTransport::DirectCli, None);
    }
    let default_program = PathBuf::from("agy");
    let program = cli_program.unwrap_or(default_program.as_path());
    let (key, _) = probe_key_and_stamp(spawner, program);
    // `J02`: strictly enforce `MAX_TRANSPORT_PROBE_CACHE_ENTRIES` (`64`). If all
    // slots are actively probing, perform a bounded wait for an evictable slot and
    // fall back to an uncached ephemeral slot rather than inserting a 65th map key.
    let mut slot_opt = None;
    for attempt in 0..5 {
        {
            let mut map = TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&key) {
                slot_opt = Some(Arc::clone(existing));
                break;
            }
            if map.len() >= MAX_TRANSPORT_PROBE_CACHE_ENTRIES {
                let now = Instant::now();
                map.retain(|_, v| {
                    v.try_lock()
                        .map(|g| g.as_ref().is_some_and(|c| now < c.expires_at))
                        .unwrap_or(true)
                });
                if map.len() >= MAX_TRANSPORT_PROBE_CACHE_ENTRIES
                    && let Some(evict_key) = map.iter().find(|(_, v)| v.try_lock().is_ok()).map(|(k, _)| k.clone())
                {
                    map.remove(&evict_key);
                }
            }
            if map.len() < MAX_TRANSPORT_PROBE_CACHE_ENTRIES {
                let created = Arc::new(AsyncMutex::new(None));
                map.insert(key.clone(), Arc::clone(&created));
                slot_opt = Some(created);
                break;
            }
        }
        if attempt + 1 < 5 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    let slot = slot_opt.unwrap_or_else(|| Arc::new(AsyncMutex::new(None)));

    let (reported, verified) = {
        let mut guard = slot.lock().await;
        let now = Instant::now();
        let (current_key, pre_check_stamp) = probe_key_and_stamp(spawner, program);
        if let Some(cached) = guard.as_ref()
            && current_key == key
            && cached.stamp == pre_check_stamp
            && now < cached.expires_at
        {
            (cached.reported_version.clone(), true)
        } else {
            // `J02`: re-verify binary metadata stamp BEFORE and AFTER probing so a
            // concurrent binary swap on disk never binds the old version string onto
            // the new binary's stamp. Retry once on mid-probe change; if still racing,
            // leave the cache slot empty instead of poisoning it.
            let mut result = (None, false);
            let deadline = tokio::time::Instant::now() + TRANSPORT_PROBE_TIMEOUT;
            for _ in 0..2 {
                let (before_key, before_stamp) = probe_key_and_stamp(spawner, program);
                let started = tokio::time::Instant::now();
                if started >= deadline {
                    break;
                }
                let probed = tokio::time::timeout_at(deadline, probe(program.to_path_buf()))
                    .await
                    .unwrap_or(Err(CliVersionProbeError::Timeout));
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let (after_key, after_stamp) = probe_key_and_stamp(spawner, program);
                let unchanged = before_key == after_key && before_stamp == after_stamp;
                let reused = if probed.is_err()
                    && unchanged
                    && after_key == key
                    && after_stamp.file_len.is_some()
                    && after_stamp.modified_ns.is_some()
                {
                    guard
                        .as_ref()
                        .filter(|cached| cached.stamp == after_stamp)
                        .and_then(|cached| cached.reported_version.as_ref())
                        .filter(|version| parse_version(version).is_some())
                        .cloned()
                } else {
                    None
                };
                log_transport_probe(&probed, elapsed_ms, reused.is_some());

                if unchanged && after_key == key {
                    let reported_version = probed.ok().or(reused);
                    let ttl = if reported_version.is_some() {
                        POSITIVE_CACHE_TTL
                    } else {
                        NEGATIVE_CACHE_TTL
                    };
                    result = (reported_version.clone(), true);
                    *guard = Some(CachedProbeOutcome {
                        stamp: after_stamp,
                        reported_version,
                        expires_at: Instant::now() + ttl,
                    });
                    break;
                }
                *guard = None;
                if unchanged {
                    // The program resolved to a different path while this call owned
                    // the old slot. A fresh result may route this call, but must not
                    // populate that slot.
                    result = (probed.ok(), true);
                    break;
                }
            }
            result
        }
    };

    let transport = resolve_antigravity_transport_from_version(legacy_override.as_deref(), reported.as_deref());
    if verified {
        LAST_PROBED_TRANSPORT.store(
            match transport {
                AntigravityTransport::AgyAcp => TRANSPORT_HINT_AGY_ACP,
                AntigravityTransport::DirectCli => TRANSPORT_HINT_DIRECT_CLI,
            },
            Ordering::Relaxed,
        );
    }
    (transport, reported)
}

fn log_transport_probe(probed: &Result<String, CliVersionProbeError>, elapsed_ms: u64, reused: bool) {
    let category = match probed {
        Ok(version) if parse_version(version).is_some() => "success",
        Ok(_) => "unparseable",
        Err(CliVersionProbeError::Timeout) => "timeout",
        Err(CliVersionProbeError::StartFailed) => "start_failed",
        Err(CliVersionProbeError::NoOutput) => "no_output",
    };
    match (category, reused) {
        ("success", _) => tracing::info!(category, elapsed_ms, "AGY transport version probe"),
        (_, true) => tracing::warn!(
            category,
            elapsed_ms,
            "AGY transport version probe failed; reusing the verified version for the unchanged binary"
        ),
        _ => tracing::warn!(category, elapsed_ms, "AGY transport version probe"),
    }
}

/// Synchronous transport predicate for callers that cannot perform async I/O.
///
/// Immediately honours `AIONUI_ANTIGRAVITY_LEGACY_CLI`; otherwise returns the
/// most recent `resolve_antigravity_transport` result when available, defaulting
/// to `AgyAcp` only before any probe has run while legacy override is off.
pub fn current_antigravity_transport_sync() -> AntigravityTransport {
    let legacy_override = std::env::var(ENV_ANTIGRAVITY_LEGACY_CLI).ok();
    if antigravity_legacy_override_enabled(legacy_override.as_deref()) {
        return AntigravityTransport::DirectCli;
    }
    match LAST_PROBED_TRANSPORT.load(Ordering::Relaxed) {
        TRANSPORT_HINT_DIRECT_CLI => AntigravityTransport::DirectCli,
        TRANSPORT_HINT_AGY_ACP | TRANSPORT_HINT_UNKNOWN => AntigravityTransport::AgyAcp,
        _ => AntigravityTransport::AgyAcp,
    }
}

#[cfg(test)]
pub(crate) fn reset_probed_transport_hint_for_test() {
    LAST_PROBED_TRANSPORT.store(TRANSPORT_HINT_UNKNOWN, Ordering::SeqCst);
    TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Independent control for native Team MCP over persistent AGY ACP.
pub const ENV_ANTIGRAVITY_TEAM_MCP: &str = "AIONUI_ANTIGRAVITY_TEAM_MCP";

pub fn antigravity_team_mcp_enabled() -> bool {
    team_mcp_enabled(std::env::var(ENV_ANTIGRAVITY_TEAM_MCP).ok().as_deref())
}

fn team_mcp_enabled(setting: Option<&str>) -> bool {
    setting.is_none_or(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Team tool capability projection for a resolved AGY runtime.
pub fn antigravity_resolved_backend_capabilities(transport: AntigravityTransport) -> ResolvedBackendCapabilities {
    ResolvedBackendCapabilities {
        mcp: McpTransportCapabilities {
            stdio: transport.is_acp() && antigravity_team_mcp_enabled(),
            sse: false,
            streamable_http: false,
        },
        cli_fallback: true,
        origin: CapabilityOrigin::DirectDescriptor,
    }
}

#[cfg(test)]
#[test]
fn native_team_mcp_is_enabled_by_default_and_has_an_independent_opt_out() {
    assert!(team_mcp_enabled(None));
    for value in ["1", "true", "yes", "on", " ON "] {
        assert!(team_mcp_enabled(Some(value)));
    }
    for value in ["0", "false", "no", "off", "invalid"] {
        assert!(!team_mcp_enabled(Some(value)));
    }
    assert!(
        !antigravity_resolved_backend_capabilities(AntigravityTransport::DirectCli)
            .mcp
            .stdio
    );
}

fn has_http2client_token(raw: &str) -> bool {
    raw.split(',').map(str::trim).any(|part| {
        part.get(.."http2client=".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http2client="))
    })
}

fn find_env_mut<'a>(env: &'a mut [EnvVar], key: &str) -> Option<&'a mut EnvVar> {
    env.iter_mut().find(|entry| entry.name.eq_ignore_ascii_case(key))
}

/// Normalize `spawn_env` for an Antigravity (`agy`) child process.
///
/// 1. Pins `PWD` to `cwd` when non-blank so `agy` resolves workspace customizations
///    against the conversation directory instead of a stale parent `PWD`.
/// 2. Merges `GODEBUG=http2client=0` without clobbering any explicit `http2client=`
///    directive or existing `GODEBUG` tokens (`agy` is a Go binary whose long-lived
///    HTTP/2 streams over local TLS/HTTP proxies can drop with `unexpected EOF`).
/// 3. Supplies `PYTHONUTF8=1` and `PYTHONIOENCODING=utf-8` defaults when unset so
///    Python helper scripts invoked by `agy` on Windows consoles do not fail with
///    CP936/CP1252 `UnicodeEncodeError`.
pub fn prepare_antigravity_spawn_env(spawn_env: &mut Vec<EnvVar>, cwd: Option<&str>) {
    prepare_antigravity_spawn_env_with(spawn_env, cwd, |key| std::env::var(key).ok());
}

fn prepare_antigravity_spawn_env_with<F>(spawn_env: &mut Vec<EnvVar>, cwd: Option<&str>, ambient_lookup: F)
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        spawn_env.retain(|entry| !entry.name.eq_ignore_ascii_case("PWD"));
        spawn_env.push(EnvVar {
            name: "PWD".to_owned(),
            value: dir.to_owned(),
        });
    }

    // Merge GODEBUG=http2client=0 non-clobberingly.
    if let Some(existing) = find_env_mut(spawn_env, "GODEBUG") {
        let trimmed = existing.value.trim();
        if trimmed.is_empty() {
            existing.value = HTTP2_CLIENT_DISABLE_TOKEN.to_owned();
        } else if !has_http2client_token(trimmed) {
            existing.value = format!("{trimmed},{HTTP2_CLIENT_DISABLE_TOKEN}");
        }
    } else {
        match ambient_lookup("GODEBUG") {
            Some(ambient) if has_http2client_token(&ambient) => {}
            Some(ambient) if !ambient.trim().is_empty() => {
                spawn_env.push(EnvVar {
                    name: "GODEBUG".to_owned(),
                    value: format!("{},{HTTP2_CLIENT_DISABLE_TOKEN}", ambient.trim()),
                });
            }
            _ => {
                spawn_env.push(EnvVar {
                    name: "GODEBUG".to_owned(),
                    value: HTTP2_CLIENT_DISABLE_TOKEN.to_owned(),
                });
            }
        }
    }

    for (key, default_val) in [("PYTHONUTF8", "1"), ("PYTHONIOENCODING", "utf-8")] {
        let present_in_spawn = spawn_env
            .iter()
            .any(|e| e.name.eq_ignore_ascii_case(key) && !e.value.trim().is_empty());
        if present_in_spawn {
            continue;
        }
        let present_in_ambient = ambient_lookup(key).is_some_and(|v| !v.trim().is_empty());
        if !present_in_ambient {
            spawn_env.retain(|e| !e.name.eq_ignore_ascii_case(key));
            spawn_env.push(EnvVar {
                name: key.to_owned(),
                value: default_val.to_owned(),
            });
        }
    }
}

/// Build argv for `agy acp` (`agy >= 1.5.1`).
///
/// Verified against `agy 1.5.8 acp --help`:
/// - `acp` starts the stdio JSON-RPC server (`--stdio` defaults to `true`).
/// - `--add-dir <workspace>` grants tool access to the conversation workspace.
/// - `--dangerously-skip-permissions` opens `agy`'s internal permission gate when
///   the conversation opens in unattended full-auto (`yolo`) mode.
/// - `extra_args` appends skill allow-list `--add-dir` flags last.
pub fn build_antigravity_acp_argv(workspace: Option<&str>, full_auto: bool, extra_args: &[String]) -> Vec<String> {
    let mut args = Vec::with_capacity(4 + extra_args.len());
    args.push("acp".to_owned());
    if let Some(w) = workspace.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--add-dir".to_owned());
        args.push(w.to_owned());
    }
    if full_auto {
        args.push("--dangerously-skip-permissions".to_owned());
    }
    args.extend(extra_args.iter().cloned());
    args
}

/// Dialect configuration for `agy acp` (`>= 1.5.1`, verified live on `1.5.8`).
pub fn antigravity_acp_dialect() -> AcpDialectOptions {
    AcpDialectOptions {
        antigravity: true,
        supports_prompt_steering: true,
        use_session_resume: true,
        host_full_auto_mode: Some(ModeInfo {
            id: FULL_AUTO_SENTINEL.to_owned(),
            name: "YOLO".to_owned(),
            description: None,
        }),
        full_auto_wire_mode: Some("accept-edits".to_owned()),
    }
}

/// Static capability snapshot for the `agy acp` backend.
pub fn antigravity_acp_capabilities() -> Capabilities {
    acp_capabilities_for_dialect(&antigravity_acp_dialect())
}

/// Construct an [`AcpConnection`] configured for `agy acp`.
///
/// Note: per-session `extra_args` (such as enabled skill `--add-dir` entries) and
/// `spawn_env` are merged from [`crate::backend::SessionConfig`] by
/// `AcpConnection::open_session` and `AcpSessionBackend::wake_handle`, so passing
/// `&[]` here avoids duplicating `extra_args` on spawn.
pub fn antigravity_acp_connection(
    spawner: Arc<dyn Spawner>,
    cli_program: Option<PathBuf>,
    workspace: Option<&str>,
    full_auto: bool,
) -> AcpConnection {
    let spec = CommandSpec {
        command: cli_program.unwrap_or_else(|| PathBuf::from("agy")),
        args: build_antigravity_acp_argv(workspace, full_auto, &[]),
        env: Vec::new(),
        cwd: workspace.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned),
    };
    AcpConnection::new(spawner, spec).with_dialect(antigravity_acp_dialect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_antigravity_acp_argv_handles_workspace_full_auto_and_extra_args() {
        let normal = build_antigravity_acp_argv(
            Some("G:/AgentWorkspace/work"),
            false,
            &["--add-dir".into(), "G:/skills/cron".into()],
        );
        assert_eq!(
            normal,
            vec![
                "acp",
                "--add-dir",
                "G:/AgentWorkspace/work",
                "--add-dir",
                "G:/skills/cron",
            ]
        );

        let yolo = build_antigravity_acp_argv(Some("G:/w"), true, &[]);
        assert_eq!(yolo, vec!["acp", "--add-dir", "G:/w", "--dangerously-skip-permissions"]);

        let blank_ws = build_antigravity_acp_argv(Some("   "), false, &[]);
        assert_eq!(blank_ws, vec!["acp"]);
    }

    #[test]
    fn prepare_antigravity_spawn_env_injects_defaults_without_clobbering_overrides() {
        let mut env = Vec::new();
        prepare_antigravity_spawn_env_with(&mut env, Some("/workspace/demo"), |_| None);
        assert!(env.iter().any(|e| e.name == "PWD" && e.value == "/workspace/demo"));
        assert!(env.iter().any(|e| e.name == "GODEBUG" && e.value == "http2client=0"));
        assert!(env.iter().any(|e| e.name == "PYTHONUTF8" && e.value == "1"));
        assert!(env.iter().any(|e| e.name == "PYTHONIOENCODING" && e.value == "utf-8"));

        let mut custom = vec![
            EnvVar {
                name: "PWD".into(),
                value: "/stale".into(),
            },
            EnvVar {
                name: "GODEBUG".into(),
                value: "netdns=go".into(),
            },
            EnvVar {
                name: "PYTHONUTF8".into(),
                value: "0".into(),
            },
        ];
        prepare_antigravity_spawn_env_with(&mut custom, Some("/fresh"), |k| {
            (k == "PYTHONIOENCODING").then(|| "gbk".to_owned())
        });
        assert!(custom.iter().any(|e| e.name == "PWD" && e.value == "/fresh"));
        assert!(
            custom
                .iter()
                .any(|e| e.name == "GODEBUG" && e.value == "netdns=go,http2client=0")
        );
        assert!(custom.iter().any(|e| e.name == "PYTHONUTF8" && e.value == "0"));
        assert!(
            !custom.iter().any(|e| e.name == "PYTHONIOENCODING"),
            "non-empty ambient PYTHONIOENCODING must not be overwritten"
        );

        let mut explicit_h2 = vec![EnvVar {
            name: "GODEBUG".into(),
            value: "http2client=1".into(),
        }];
        prepare_antigravity_spawn_env_with(&mut explicit_h2, None, |_| None);
        assert!(
            explicit_h2
                .iter()
                .any(|e| e.name == "GODEBUG" && e.value == "http2client=1")
        );

        let mut utf8 = vec![EnvVar {
            name: "GODEBUG".into(),
            value: "abcdefghijk中=1".into(),
        }];
        prepare_antigravity_spawn_env_with(&mut utf8, None, |_| None);
        assert_eq!(utf8[0].value, "abcdefghijk中=1,http2client=0");
    }

    #[test]
    fn antigravity_acp_capabilities_enable_midturn_steering_and_images() {
        let caps = antigravity_acp_capabilities();
        assert!(caps.supports_midturn_delivery);
        assert!(caps.supported_commands.steer);
        assert!(caps.prompt_blocks.image);
        assert!(caps.prompt_blocks.resource);
    }

    #[test]
    fn transport_selector_covers_version_floor_probe_failure_and_legacy_override() {
        assert_eq!(
            resolve_antigravity_transport_from_version(None, Some("agy 1.5.12")),
            AntigravityTransport::AgyAcp
        );
        assert_eq!(
            resolve_antigravity_transport_from_version(Some("0"), Some("1.5.1")),
            AntigravityTransport::AgyAcp
        );
        assert_eq!(
            resolve_antigravity_transport_from_version(None, Some("1.5.0")),
            AntigravityTransport::DirectCli
        );
        assert_eq!(
            resolve_antigravity_transport_from_version(None, None),
            AntigravityTransport::DirectCli,
            "probe failure must fall back to DirectCli"
        );
        for truthy in ["1", "true", "TRUE", " yes ", "on"] {
            assert_eq!(
                resolve_antigravity_transport_from_version(Some(truthy), Some("agy 1.5.12")),
                AntigravityTransport::DirectCli,
                "legacy override {truthy:?} must force DirectCli"
            );
        }
        assert!(AntigravityTransport::AgyAcp.supports_midturn_delivery());
        assert!(!AntigravityTransport::DirectCli.supports_midturn_delivery());
    }

    fn expire_transport_probe(spawner: &Arc<dyn Spawner>, program: &Path) {
        let (key, _) = probe_key_and_stamp(spawner, program);
        let slot = TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner())[&key].clone();
        slot.try_lock().unwrap().as_mut().unwrap().expires_at = Instant::now();
    }

    #[tokio::test(start_paused = true)]
    async fn transport_probe_retains_verified_version_on_failed_refresh() {
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || Capture(sink.clone()))
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agy");
        std::fs::write(&bin, b"test binary").unwrap();
        let spawner: Arc<dyn Spawner> = Arc::new(crate::testing::FakeSpawner::new());
        let reported = "agy 1.5.17 private-output-fixture";
        let expected = (AntigravityTransport::AgyAcp, Some(reported.to_owned()));

        let initial =
            resolve_transport_with_probe(&spawner, Some(&bin), |_| std::future::ready(Ok(reported.to_owned()))).await;
        assert_eq!(initial, expected);

        for error in [CliVersionProbeError::NoOutput, CliVersionProbeError::StartFailed] {
            expire_transport_probe(&spawner, &bin);
            let refreshed =
                resolve_transport_with_probe(&spawner, Some(&bin), |_| std::future::ready(Err(error))).await;
            assert_eq!(refreshed, expected);
        }
        expire_transport_probe(&spawner, &bin);
        let timed_out = resolve_transport_with_probe(&spawner, Some(&bin), |_| std::future::pending()).await;
        assert_eq!(timed_out, expected);
        let cached = resolve_transport_with_probe(&spawner, Some(&bin), |_| -> std::future::Ready<_> {
            panic!("a retained version must be cached")
        })
        .await;
        assert_eq!(cached, expected);

        expire_transport_probe(&spawner, &bin);
        let unparseable = "malformed private-output-fixture";
        let refreshed =
            resolve_transport_with_probe(&spawner, Some(&bin), |_| std::future::ready(Ok(unparseable.to_owned())))
                .await;
        assert_eq!(
            refreshed,
            (AntigravityTransport::DirectCli, Some(unparseable.to_owned()))
        );
        expire_transport_probe(&spawner, &bin);
        let failed = resolve_transport_with_probe(&spawner, Some(&bin), |_| {
            std::future::ready(Err(CliVersionProbeError::NoOutput))
        })
        .await;
        assert_eq!(failed, (AntigravityTransport::DirectCli, None));

        let bytes = output.lock().unwrap();
        let logs = std::str::from_utf8(&bytes).unwrap();
        for category in ["success", "no_output", "start_failed", "timeout", "unparseable"] {
            assert!(logs.contains(&format!("category=\"{category}\"")), "{logs}");
        }
        assert_eq!(logs.matches("reusing the verified version").count(), 3);
        assert!(logs.contains("elapsed_ms=15000"), "{logs}");
        assert!(!logs.contains("private-output-fixture"), "{logs}");
        assert!(!logs.contains("1.5.17"), "{logs}");
    }

    #[tokio::test(start_paused = true)]
    async fn transport_probe_accepts_initial_version_after_six_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agy");
        std::fs::write(&bin, b"test binary").unwrap();
        let spawner: Arc<dyn Spawner> = Arc::new(crate::testing::FakeSpawner::new());

        let result = resolve_transport_with_probe(&spawner, Some(&bin), |_| async {
            tokio::time::sleep(Duration::from_secs(6)).await;
            Ok("1.5.17".to_owned())
        })
        .await;
        assert_eq!(result, (AntigravityTransport::AgyAcp, Some("1.5.17".to_owned())));
    }

    #[tokio::test(start_paused = true)]
    async fn transport_probe_does_not_reuse_version_without_the_same_reliable_binary() {
        let dir = tempfile::tempdir().unwrap();
        let spawner: Arc<dyn Spawner> = Arc::new(crate::testing::FakeSpawner::new());
        let bin = dir.path().join("agy-first");
        let alternate = dir.path().join("agy-other-path");
        let missing = dir.path().join("agy-missing");
        std::fs::write(&bin, b"first build").unwrap();
        std::fs::hard_link(&bin, &alternate).unwrap();
        let known = (AntigravityTransport::AgyAcp, Some("1.5.17".to_owned()));
        let unknown = (AntigravityTransport::DirectCli, None);
        let success = |_| std::future::ready(Ok("1.5.17".to_owned()));
        let fail = |_| std::future::ready(Err(CliVersionProbeError::NoOutput));

        assert_eq!(resolve_transport_with_probe(&spawner, Some(&bin), success).await, known);
        assert_eq!(
            resolve_transport_with_probe(&spawner, Some(&alternate), fail).await,
            unknown
        );
        std::fs::write(&bin, b"a different build").unwrap();
        assert_eq!(resolve_transport_with_probe(&spawner, Some(&bin), fail).await, unknown);
        assert_eq!(
            resolve_transport_with_probe(&spawner, Some(&missing), success).await,
            known
        );
        expire_transport_probe(&spawner, &missing);
        assert_eq!(
            resolve_transport_with_probe(&spawner, Some(&missing), fail).await,
            unknown
        );
    }

    #[tokio::test(start_paused = true)]
    async fn transport_probe_retries_after_cold_timeout_and_negative_cache_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agy");
        std::fs::write(&bin, b"test binary").unwrap();
        let spawner: Arc<dyn Spawner> = Arc::new(crate::testing::FakeSpawner::new());
        let start = tokio::time::Instant::now();

        let cold = resolve_transport_with_probe(&spawner, Some(&bin), |_| std::future::pending()).await;
        assert_eq!(cold, (AntigravityTransport::DirectCli, None));
        assert_eq!(start.elapsed(), Duration::from_secs(15));
        let low_version = |_| std::future::ready(Ok("1.5.0".to_owned()));
        assert_eq!(
            resolve_transport_with_probe(&spawner, Some(&bin), low_version).await,
            cold
        );

        expire_transport_probe(&spawner, &bin);
        let retried = resolve_transport_with_probe(&spawner, Some(&bin), low_version).await;
        assert_eq!(retried, (AntigravityTransport::DirectCli, Some("1.5.0".to_owned())));
    }

    #[tokio::test]
    async fn resolve_antigravity_transport_coalesces_concurrent_probes_and_invalidates_on_file_change() {
        use crate::testing::FakeSpawner;

        reset_probed_transport_hint_for_test();
        let dir = tempfile::tempdir().unwrap();
        let bin_path = dir.path().join("agy-probe-stub");
        std::fs::write(&bin_path, b"v1").unwrap();

        let spawner: Arc<dyn Spawner> = Arc::new(FakeSpawner::new());
        // 8 concurrent callers against the same `(spawner, bin_path, len, mtime)` must coalesce into 1 spawn!
        let mut handles = Vec::new();
        for i in 0..8 {
            let sp = Arc::clone(&spawner);
            let p = bin_path.clone();
            handles.push(tokio::spawn(async move {
                resolve_antigravity_transport(&sp, Some(p.as_path()), &format!("caller-{i}")).await
            }));
        }
        for h in handles {
            let (transport, _) = h.await.unwrap();
            assert_eq!(transport, AntigravityTransport::DirectCli);
        }
        // FakeSpawner fails to spawn, which populates the negative cache in 1 attempt instead of 8!
        let fake_ref = unsafe { &*(Arc::as_ptr(&spawner) as *const FakeSpawner) };
        assert_eq!(
            fake_ref.call_count(),
            1,
            "concurrent transport probes for the same binary metadata must coalesce into a single spawn"
        );

        // Modifying binary size on disk changes `(file_len, modified_ns)` -> invalidates cache immediately
        // while updating the existing `(spawner_id, program_path)` entry in place (`Y02`)!
        let entries_before = TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).len();
        std::fs::write(&bin_path, b"v2-upgraded-binary-bytes").unwrap();
        let _ = resolve_antigravity_transport(&spawner, Some(bin_path.as_path()), "after-upgrade").await;
        assert_eq!(
            fake_ref.call_count(),
            2,
            "changing binary metadata on disk must invalidate the cached transport probe"
        );
        std::fs::write(&bin_path, b"v3-upgraded-binary-bytes-even-longer").unwrap();
        let _ = resolve_antigravity_transport(&spawner, Some(bin_path.as_path()), "after-second-upgrade").await;
        assert_eq!(fake_ref.call_count(), 3);
        let entries_after = TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).len();
        assert_eq!(
            entries_after, entries_before,
            "repeated binary upgrades on disk must replace cached stamp in place without growing map keys (Y02)"
        );
    }

    #[tokio::test]
    async fn transport_probe_cache_enforces_hard_cap_and_rejects_mid_probe_binary_swap() {
        use crate::testing::FakeSpawner;

        reset_probed_transport_hint_for_test();
        let dir = tempfile::tempdir().unwrap();
        let spawner: Arc<dyn Spawner> = Arc::new(FakeSpawner::new());

        // 1) `J02`: Fill all 64 slots AND hold every slot's async mutex (simulating 64
        //    concurrent in-flight probes). A 65th distinct path MUST NOT grow the global map!
        let mut locked_guards = Vec::with_capacity(MAX_TRANSPORT_PROBE_CACHE_ENTRIES);
        for i in 0..MAX_TRANSPORT_PROBE_CACHE_ENTRIES {
            let slot = Arc::new(AsyncMutex::new(None));
            let guard = slot.clone().lock_owned().await;
            locked_guards.push(guard);
            TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).insert(
                ProbeCacheKey {
                    spawner_id: 0xDEAD_BEEF,
                    program_path: dir.path().join(format!("busy-slot-{i}")),
                },
                slot,
            );
        }
        assert_eq!(
            TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).len(),
            MAX_TRANSPORT_PROBE_CACHE_ENTRIES
        );

        let extra_path = dir.path().join("agy-65th-slot");
        std::fs::write(&extra_path, b"v65").unwrap();
        let (transport, _) = resolve_antigravity_transport(&spawner, Some(&extra_path), "slot-65").await;
        assert_eq!(transport, AntigravityTransport::DirectCli);
        assert_eq!(
            TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).len(),
            MAX_TRANSPORT_PROBE_CACHE_ENTRIES,
            "busy 64-slot cache must never insert a 65th key (J02)"
        );
        let mut swaps = 0;
        LAST_PROBED_TRANSPORT.store(TRANSPORT_HINT_AGY_ACP, Ordering::Relaxed);
        let result = resolve_transport_with_probe(&spawner, Some(&extra_path), |path| {
            swaps += 1;
            std::fs::write(path, vec![b'x'; 16 + swaps]).unwrap();
            std::future::ready(Ok("1.5.15".to_owned()))
        })
        .await;
        assert_eq!(swaps, 2);
        assert_eq!(result, (AntigravityTransport::DirectCli, None));
        assert_eq!(LAST_PROBED_TRANSPORT.load(Ordering::Relaxed), TRANSPORT_HINT_AGY_ACP);
        assert_eq!(
            TRANSPORT_PROBE_CACHE.lock().unwrap_or_else(|e| e.into_inner()).len(),
            MAX_TRANSPORT_PROBE_CACHE_ENTRIES,
        );
        drop(locked_guards);
        reset_probed_transport_hint_for_test();

        // 2) `J02`: Mid-probe binary replacement must never bind old probe output to the new stamp.
        struct SwapOnFirstProbeSpawner {
            bin_path: PathBuf,
            calls: std::sync::atomic::AtomicUsize,
        }
        #[async_trait::async_trait]
        impl Spawner for SwapOnFirstProbeSpawner {
            async fn spawn(
                &self,
                _spec: CommandSpec,
                _env: &[(String, String)],
                _owner: &str,
            ) -> Result<Arc<aionui_process::ManagedProcess>, aionui_process::ProcessError> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Mutate binary on disk during first probe so pre_stamp != post_stamp!
                    std::fs::write(&self.bin_path, b"new-binary-contents-after-swap").unwrap();
                }
                Err(aionui_process::ProcessError::internal("synthetic probe stub"))
            }
        }
        let swap_path = dir.path().join("agy-swapped");
        std::fs::write(&swap_path, b"old").unwrap();
        let swap_spawner = Arc::new(SwapOnFirstProbeSpawner {
            bin_path: swap_path.clone(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let sp: Arc<dyn Spawner> = swap_spawner.clone();
        let _ = resolve_antigravity_transport(&sp, Some(&swap_path), "swap-test").await;
        assert_eq!(
            swap_spawner.calls.load(Ordering::SeqCst),
            2,
            "mid-probe binary swap must discard stale probe and re-probe once (J02)"
        );
    }
}
