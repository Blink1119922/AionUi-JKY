//! 007 §C1 (ACP variant): `AcpConnection` / `AcpSessionBackend` — the third
//! `SessionBackend`, over the **Agent Client Protocol** (`session/*` JSON-RPC)
//! spoken by ACP CLIs / bridges (hermes, codex-acp, claude-acp, opencode, …).
//!
//! Like codex (`codex_conn`), this talks RAW JSON-RPC over the `AgentIo` byte
//! duplex — it does NOT use the `agent-client-protocol` SDK (that crate lives in
//! the upper `aionui-ai-agent` Domain crate; `aionui-session` must stay
//! transport-agnostic and SDK-free, so a backend here parses `serde_json::Value`
//! and matches on field strings). The reader-task / dispatch / capabilities
//! contract is identical in shape to codex; the wire dialect differs.
//!
//! THE ONE STRUCTURAL DIFFERENCE vs codex (and why this file exists): an ACP
//! turn's TERMINAL is the `session/prompt` REQUEST's RESPONSE (`{stopReason}`),
//! out-of-band of the `session/update` notification stream — there is NO
//! `turn/completed` notification (verified against real hermes/codex-acp wire).
//! So `dispatch(Send)` does NOT await the prompt response inline; it records
//! `rpc_id → client_msg_id` in `pending_prompts` and the reader claims that
//! response, synthesizes the `TurnResult` from its `stopReason`, and (because the
//! reader is the single ordered consumer of stdout) every `session/update` delta
//! has already been folded before the terminal — no cross-task race. This is the
//! codex GAP-A pending-sends pattern, reused for the terminal rather than the ack.
//!
//! Freeze-blocker parity with codex:
//!  - A1 (anti-panic): `session/update` is matched on the `sessionUpdate` STRING,
//!    never deserialized into a closed SDK enum. Unknown variant → `AdapterSpecific`.
//!  - A2/A3 (reverse-RPC deadlock): the reader writes a JSON-RPC response for
//!    every server-initiated request. `session/request_permission` surfaces as
//!    `Permission` (answered by `dispatch(AnswerPermission)`); all other reverse
//!    methods (`fs/*`, `terminal/*`, …) get an immediate `-32601` so the channel
//!    never hangs (matches the SDK's own auto-reject of unhandled reverse RPC).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use aionui_process::Spawner;
use futures_util::FutureExt as _;
use futures_util::stream::{BoxStream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};

use super::suspend::{ProcHandle, SuspendController, spawn_idle_timer};
use super::types::{
    Admission, BackendError, CancelTarget, Command, CommandReceipt, ContentBlock, PendingPermissionView,
    PermissionDecision, SessionEnvelope, SessionSpec,
};
use super::{BackendConnection, SessionBackend, SessionConfig};
use crate::adapter::AgentIo;
use crate::capability::{
    BlockSet, Capabilities, CapabilityTier, CommandSet, ModeInfo, ModelInfo, PromptAcceptedSource, SignalSet,
};
use crate::event::{PermissionKind, SessionEvent, StopReason, SubagentKind, TruncationKind, TurnOutcome};

/// Dialect overrides for ACP agents that extend the baseline ACP v1 wire.
///
/// Default (`AcpDialectOptions::default()`) preserves the exact baseline ACP
/// behavior (no mid-turn prompt steering, `session/load` on resume, no host
/// full-auto sentinel mode). `agy acp` (`>= 1.5.1`, live-verified on `1.5.8`/`1.5.12`)
/// opts into:
/// - `supports_prompt_steering`: sending a second `session/prompt` mid-turn
///   steers the active turn cleanly (`agy` settles the superseded prompt RPC
///   with `stopReason: "end_turn"` within ~12ms and continues streaming on the
///   same session until the steered prompt RPC settles).
/// - `use_session_resume`: sends `session/resume` instead of `session/load` on
///   reconnect so `agy` restores server-side history without replaying every
///   past `session/update` chunk over stdio (`agy changelog` 1.5.0).
/// - `host_full_auto_mode` and `full_auto_wire_mode`: surfaces AionUi's `"yolo"`
///   sentinel in `available_modes`, translates `Command::SetMode { mode: "yolo" }`
///   to wire `modeId: "accept-edits"`, preserves `"yolo"` across `ConfigChanged`
///   echoes while active, and auto-approves `session/request_permission` frames
///   at runtime.
#[derive(Debug, Clone, Default)]
pub struct AcpDialectOptions {
    pub antigravity: bool,
    pub supports_prompt_steering: bool,
    pub use_session_resume: bool,
    pub host_full_auto_mode: Option<ModeInfo>,
    pub full_auto_wire_mode: Option<String>,
}

/// Connection-level factory for ACP. Holds the injected `Spawner` (S14 — never
/// raw-spawn) and the command that launches the ACP CLI/bridge. One process per
/// logical session (P1; ACP `session/new` could multiplex, a later refinement).
#[cfg(any(test, feature = "test-support"))]
type TestStartupIo = Arc<dyn Fn() -> Box<dyn AgentIo> + Send + Sync>;

pub struct AcpConnection {
    spawner: Arc<dyn Spawner>,
    /// The command that starts the ACP agent (e.g. `hermes acp`, the codex-acp
    /// bridge binary, or `agy acp`). Connection-static; per-session
    /// `cwd`/`extra_args`/`spawn_env` come from `SessionConfig` at `open_session`.
    command: aionui_common::CommandSpec,
    dialect: AcpDialectOptions,
    #[cfg(any(test, feature = "test-support"))]
    test_startup_io: Option<TestStartupIo>,
    #[cfg(any(test, feature = "test-support"))]
    test_wake_io: Option<TestStartupIo>,
}

impl AcpConnection {
    pub fn new(spawner: Arc<dyn Spawner>, command: aionui_common::CommandSpec) -> Self {
        Self {
            spawner,
            command,
            dialect: AcpDialectOptions::default(),
            #[cfg(any(test, feature = "test-support"))]
            test_startup_io: None,
            #[cfg(any(test, feature = "test-support"))]
            test_wake_io: None,
        }
    }

    pub fn with_dialect(mut self, dialect: AcpDialectOptions) -> Self {
        self.dialect = dialect;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_startup_io_for_test(mut self, io: impl Fn() -> Box<dyn AgentIo> + Send + Sync + 'static) -> Self {
        self.test_startup_io = Some(Arc::new(io));
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_wake_io_for_test(mut self, io: impl Fn() -> Box<dyn AgentIo> + Send + Sync + 'static) -> Self {
        self.test_wake_io = Some(Arc::new(io));
        self
    }

    async fn spawn_io(&self, command: aionui_common::CommandSpec) -> Result<Box<dyn AgentIo>, BackendError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(io) = &self.test_startup_io {
            return Ok(io());
        }
        let process = self
            .spawner
            .spawn(command, &[], "aionui-session")
            .await
            .map_err(|error| BackendError::from_spawn("acp spawn failed", error))?;
        Ok(Box::new(crate::adapter::ManagedProcessIo::new(process)))
    }
}

#[async_trait::async_trait]
impl BackendConnection for AcpConnection {
    async fn open_session(
        &self,
        spec: SessionSpec,
        mut config: SessionConfig,
    ) -> Result<Arc<dyn SessionBackend>, BackendError> {
        if self.dialect.antigravity {
            config.model = aionui_common::ModelSelectionKind::explicit(config.model.as_deref()).map(str::to_owned);
        }
        let logical_id = match &spec {
            SessionSpec::Fresh { session_id } => session_id.clone(),
            SessionSpec::Resume { session_id, .. } => session_id.clone(),
            // Clean-slate ACP backend is not factory-wired yet; the live ACP
            // fork path is AcpAgentManager's `session/fork`. Explicit reject —
            // never silently open fresh under a fork spec.
            SessionSpec::Fork { .. } => {
                return Err(BackendError::Transport(
                    "acp_conn does not support SessionSpec::Fork (use the ACP manager fork path)".into(),
                ));
            }
        };

        // Live spawn via the injected Spawner (records into the unified registry
        // so the supervisor reaps the ACP child + its bun/node tree on a
        // crash-restart — feature 006, automatic here because we go through
        // Spawner/ManagedProcess rather than the legacy CliAgentProcess path).
        let mut cmd = self.command.clone();
        cmd.args.extend(config.extra_args.iter().cloned());
        cmd.env.extend(config.spawn_env.iter().cloned());
        if let Some(cwd) = &config.cwd {
            cmd.cwd = Some(cwd.clone());
        }
        let io = self.spawn_io(cmd).await?;
        // F-4 wake recipe: a Dormant→dispatch wake re-spawns the ACP CLI and
        // replays the resume handshake (`session/load` or `session/resume`
        // against the bound sid). An idle AGY exit can also trigger a wake
        // even when no idle TTL is configured.
        let wake = AcpWakeRecipe {
            #[cfg(any(test, feature = "test-support"))]
            test_wake_io: self.test_wake_io.clone(),
            spawner: Some(self.spawner.clone()),
            command: Some(self.command.clone()),
            config: config.clone(),
            dialect: self.dialect.clone(),
        };
        let mut backend = AcpSessionBackend::spawn_with_wake(logical_id, io, wake, config.idle_ttl_ms).await;

        // Seed the immutable capability snapshot's current model/mode from config
        // (parity with codex/claude). SetModel/SetMode updates flow via
        // ConfigChanged, not by mutably changing this open-time snapshot (§5.5).
        backend.capabilities.current_model = config.model.clone();
        backend.capabilities.current_mode = config.mode.clone();
        *backend.current_model.lock().await = config.model.clone();

        // JSON-RPC handshake (shared with wake_handle so the wire shape is in one
        // place).
        let resume_sid = match &spec {
            SessionSpec::Fresh { .. } => None,
            // lost backend session → fresh under the same logical id (§4.1).
            SessionSpec::Resume { backend_session_id, .. } => backend_session_id.clone(),
            // Unreachable: the logical-id match above already rejected Fork.
            SessionSpec::Fork { .. } => unreachable!("acp_conn rejects SessionSpec::Fork at open"),
        };
        let handshake = async {
            backend.run_handshake(resume_sid.as_deref()).await?;
            backend.bound_session().await
        };
        if let Err(error) = handshake.await {
            return Err(super::close_failed_open(&backend, error).await);
        }

        let backend = Arc::new(backend);
        // Kick off eager background calibration during warmup; `dispatch(Send)`
        // ALSO synchronizes on the same `calibration_gate` so the first prompt
        // never overtakes mode/model/thought_level calibration (closed-loop R10).
        if !self.dialect.antigravity && backend.needs_startup_calibration() && !backend.suspend.is_terminated() {
            let reconcile = Arc::clone(&backend);
            tokio::spawn(async move {
                let _dispatch_guard = reconcile.dispatch_gate.lock().await;
                let _ = reconcile.ensure_startup_calibrated().await;
            });
        }
        Ok(backend as Arc<dyn SessionBackend>)
    }

    async fn close_session(&self, _session_id: &str) -> Result<(), BackendError> {
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        acp_capabilities_for_dialect(&self.dialect)
    }
}

/// `initialize` params (ACP). `protocolVersion` + client-side capabilities; we
/// advertise the reverse-RPC we actually handle (`session/request_permission`).
fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false } }
    })
}

/// `session/new` params: workspace cwd + the resolved MCP servers (Wave 0c).
fn new_session_params(config: &SessionConfig) -> Value {
    json!({
        "cwd": config.cwd.clone().unwrap_or_else(|| ".".into()),
        "mcpServers": build_mcp_servers(&config.resolved_mcp_servers()),
    })
}

/// `session/load` params: the ACP session id to re-attach + cwd + MCP servers.
///
/// RESUME RE-INJECTS MCP (Wave 0c): a resumed ACP session re-runs `session/load`,
/// so the servers must be supplied here too — otherwise a resumed conversation
/// silently loses every MCP tool (the pre-0c `mcpServers: []` regression).
fn load_session_params(sid: &str, config: &SessionConfig) -> Value {
    json!({
        "sessionId": sid,
        "cwd": config.cwd.clone().unwrap_or_else(|| ".".into()),
        "mcpServers": build_mcp_servers(&config.resolved_mcp_servers()),
    })
}

/// Serialize neutral [`McpServerSpec`]s into the ACP `session/new`|`session/load`
/// `mcpServers[]` JSON — BYTE-IDENTICAL to what the ACP SDK `McpServer` produces
/// (so the agent sees the same wire the legacy path sent): a Stdio entry is
/// untagged `{name, command, args, env:[{name,value}]}`; Http/Sse carry a `type`
/// discriminator + `{name, url, headers:[{name,value}]}`. Pure `serde_json`, no
/// ACP SDK (acp_conn stays SDK-free, §module header). env/headers are emitted in
/// the spec's order — the app boundary already sorts them (parity with the legacy
/// `session_server_to_sdk_mcp_server` deterministic sort) so hermetic assertions
/// are stable.
fn build_mcp_servers(servers: &[crate::backend::McpServerSpec]) -> Vec<Value> {
    use crate::backend::McpTransport;
    let kv = |pairs: &[(String, String)]| -> Vec<Value> {
        pairs.iter().map(|(k, v)| json!({ "name": k, "value": v })).collect()
    };
    servers
        .iter()
        .map(|s| match &s.transport {
            McpTransport::Stdio { command, args, env } => json!({
                "name": s.name,
                "command": command,
                "args": args,
                "env": kv(env),
            }),
            McpTransport::Http { url, headers } => json!({
                "type": "http",
                "name": s.name,
                "url": url,
                "headers": kv(headers),
            }),
            McpTransport::Sse { url, headers } => json!({
                "type": "sse",
                "name": s.name,
                "url": url,
                "headers": kv(headers),
            }),
        })
        .collect()
}

/// ACP's declared capabilities (§C5.5 parity). tier=Parsed (ACP is fully
/// structured JSON-RPC). ACP supports per-turn permission, mode/model switching,
/// and (when advertised) auth; it has NO native steer / tool-scoped cancel /
/// rewind / checkpoint-list on the base wire, so those are advertised false and
/// `dispatch` rejects them with `CommandNotSupported` (the cap-behavior invariant).
pub fn acp_capabilities() -> Capabilities {
    Capabilities {
        tier: CapabilityTier::Parsed,
        // ACP's schema explicitly allows `session/set_mode` "at any time during a session,
        // whether the Agent is idle or actively generating a response"
        // (agent-client-protocol-schema-1.5.0/src/v1/agent.rs). It says nothing about WHEN
        // the new mode starts governing, and the `SetSessionModeResponse` is empty, so
        // there is nothing to read either way. This path is not the one the ACP manager
        // uses for confirmation — that one waits for an observed value — so `Immediate`
        // here only reflects "the request is not deferred by us".
        mode_switch_effect: crate::capability::ModeSwitchEffect::Immediate,
        emits: SignalSet {
            // ACP has no liveness heartbeat notification; the turn terminal is the
            // prompt response (no idle-timeout in AionCore anyway, post-007).
            heartbeat: false,
            tool_lifecycle: true,
            terminal_result: true,
        },
        supported_commands: CommandSet {
            // ACP base wire has no turn/steer-equivalent.
            steer: false,
            // No tool-scoped cancel (only whole-session `session/cancel`).
            cancel_tool: false,
            answer_permission: true,
            // No standard mid-session auth reverse-RPC in the base ACP turn loop
            // we drive (auth is a connection-level concern); advertise false.
            answer_auth: false,
            acknowledge: true,
            set_mode: true,
            set_model: true,
            rewind: false,
            list_checkpoints: false,
            query_session_info: false,
        },
        prompt_blocks: BlockSet {
            // ACP baseline mandates Text + ResourceLink; image/audio are optional
            // (PromptCapabilities). We advertise the safe baseline + image.
            text: true,
            image: true,
            audio: false,
            resource: true,
            at_mention: false,
        },
        // ACP's `session/prompt` response is BOTH the accept ack and the terminal
        // (one return). We synthesize PromptAccepted optimistically when the prompt
        // is written to the wire, so the conversation's pending queue drains
        // immediately rather than only at turn end.
        prompt_accepted: PromptAcceptedSource::Synthesized,
        available_models: Vec::new(),
        available_modes: Vec::new(),
        current_model: None,
        current_mode: None,
        current_effort: None,
        auth_methods: Vec::new(),
        // 009 R2: ACP is one session/prompt at a time — no proactive next-turn
        // input path from the conv layer. can_queue degrades to false (= can_send).
        accepts_proactive_input: false,
        supports_midturn_delivery: false,
        // #101: static default empty; filled from the `available_commands_update`
        // session/update (capabilities() merges the discovered set on read).
        slash_commands: Vec::new(),
        ..Default::default()
    }
}

/// Capabilities for an ACP connection configured with `dialect`.
pub fn acp_capabilities_for_dialect(dialect: &AcpDialectOptions) -> Capabilities {
    let mut caps = acp_capabilities();
    if dialect.supports_prompt_steering {
        caps.supported_commands.steer = true;
        caps.supports_midturn_delivery = true;
    }
    if let Some(mode) = &dialect.host_full_auto_mode {
        caps.available_modes.push(mode.clone());
    }
    caps
}

#[derive(Debug, Clone, Default)]
struct DesiredSessionConfig {
    mode: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    config_options: BTreeMap<String, String>,
    mode_seq: u64,
    mode_repair_needed: bool,
    /// Desired-configuration revision (`R14`). Incremented BEFORE any
    /// explicit `SetMode` / `SetModel` / `SetConfigOption` `.await` so cancelling
    /// a pre-turn update invalidates calibration. A rejected update can restore
    /// the previous revision together with the previous value.
    config_seq: u64,
}

impl DesiredSessionConfig {
    fn has_any(&self) -> bool {
        self.mode.is_some()
            || self.model.is_some()
            || self.effort.is_some()
            || self.mode_repair_needed
            || !self.config_options.is_empty()
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct CalibrationState {
    /// Highest `DesiredSessionConfig::config_seq` confirmed (with ACK when
    /// `await_acks` / `live_rpc` is active) on the current process (`R14`).
    acked_calibrated_seq: u64,
    await_acks: bool,
}

impl CalibrationState {
    fn is_calibrated_for(&self, desired_seq: u64) -> bool {
        self.acked_calibrated_seq >= desired_seq
    }
}

const MODE_COMMIT_PENDING: u8 = 0;
const MODE_COMMIT_CANCELLED: u8 = 1;
const MODE_COMMIT_COMMITTED: u8 = 2;

#[derive(Debug, Clone)]
struct PendingSetEntry {
    label: String,
    mode_seq: Option<u64>,
    mode_waits_for_caller: bool,
}

enum SetRpcFailure {
    Rejected(String),
    ModelRejected(String),
    Other(BackendError),
}

impl From<BackendError> for SetRpcFailure {
    fn from(error: BackendError) -> Self {
        Self::Other(error)
    }
}

impl From<SetRpcFailure> for BackendError {
    fn from(error: SetRpcFailure) -> Self {
        match error {
            SetRpcFailure::Rejected(message) => Self::Transport(message),
            SetRpcFailure::ModelRejected(message) => Self::ModelRejected(message),
            SetRpcFailure::Other(error) => error,
        }
    }
}

struct ModeCallGuard<'a> {
    backend: &'a AcpSessionBackend,
    key: (u64, u64),
    seq: u64,
    prev_desired: Option<String>,
    mode: String,
    full_auto: bool,
    await_ack: bool,
    state: std::sync::atomic::AtomicU8,
}

impl ModeCallGuard<'_> {
    fn commit(self) -> Result<(), BackendError> {
        let b = self.backend;
        let mut disc = b.discovered.lock().unwrap_or_else(|e| e.into_inner());
        let mut desired = b.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
        if desired.mode_seq != self.seq
            || b.proc_epoch.load(Ordering::SeqCst) != self.key.0
            || b.suspend.is_terminated()
        {
            return Err(BackendError::Transport("ACP mode change was superseded".into()));
        }
        self.state
            .compare_exchange(
                MODE_COMMIT_PENDING,
                MODE_COMMIT_COMMITTED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .map_err(|_| BackendError::Transport("ACP mode change was cancelled".into()))?;
        desired.mode_repair_needed = false;
        b.mode_change_pending.store(false, Ordering::SeqCst);
        if self.await_ack {
            disc.current_mode = Some(self.mode.clone());
            b.full_auto_active.store(self.full_auto, Ordering::SeqCst);
            emit(
                &b.event_tx,
                &b.session_id,
                b.turn_gen.load(Ordering::SeqCst),
                SessionEvent::ConfigChanged {
                    mode: Some(self.mode.clone()),
                    model: None,
                },
            );
        }
        Ok(())
    }
}

impl Drop for ModeCallGuard<'_> {
    fn drop(&mut self) {
        if self
            .state
            .compare_exchange(
                MODE_COMMIT_PENDING,
                MODE_COMMIT_CANCELLED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            return;
        }
        let b = self.backend;
        b.pending_set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        b.pending_set_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
        let mut desired = b.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
        if desired.mode_seq == self.seq {
            desired.mode_seq = desired.mode_seq.wrapping_add(1);
            desired.config_seq = desired.config_seq.saturating_add(1);
            desired.mode = self.prev_desired.take();
            // The agent may have applied the write even though this caller
            // did not commit. Send must put the previous mode back on the wire.
            desired.mode_repair_needed = true;
            b.mode_change_pending.store(false, Ordering::SeqCst);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HandshakeStage {
    Initialize,
    SessionNew,
    SessionResume,
}

#[derive(Debug, Clone)]
struct HandshakeOpenError {
    stage: HandshakeStage,
    api_error_status: Option<u16>,
    upstream_attempts: Option<aionui_api_types::InnerAttemptCount>,
    message: String,
}

const DISCOVERY_CONFIG_OPTIONS_BUDGET: std::time::Duration = std::time::Duration::from_millis(250);

type PendingSetMap = Arc<std::sync::Mutex<HashMap<(u64, u64), PendingSetEntry>>>;
type SetResponse = Result<(), SetRpcFailure>;
type PendingSetWaiters = Arc<std::sync::Mutex<HashMap<(u64, u64), tokio::sync::oneshot::Sender<SetResponse>>>>;
type OpenErrorSlot = Arc<Mutex<Option<HandshakeOpenError>>>;

/// Per-session ACP handle. `&self`-concurrent (stdin write behind a Mutex).
pub struct AcpSessionBackend {
    session_id: String,
    /// Base capability snapshot: the static `acp_capabilities()` + open-time
    /// current_model/current_mode (seeded mutably in `open_session` before the
    /// backend is Arc'd, parity with codex/claude). Immutable after open; the
    /// reader-discovered available models/modes are merged in `capabilities()`.
    capabilities: Capabilities,
    /// Reader-filled available models/modes (from the `session/new`|`load`
    /// response). Behind a sync Mutex so the sync `capabilities()` merges them
    /// without awaiting (the static base cannot carry per-session discovery).
    discovered: Arc<std::sync::Mutex<Discovered>>,
    rpc_id: AtomicU64,
    /// Live turn epoch (bumped on dispatch(Send), read by the reader to stamp).
    turn_gen: Arc<AtomicU64>,
    has_dispatched_prompt: Arc<std::sync::atomic::AtomicBool>,
    stdin: Arc<Mutex<Option<aionui_process::BoxedStdin>>>,
    event_tx: broadcast::Sender<SessionEnvelope>,
    /// F-4 self-suspend controller owning the live `{reader, io}` pair. ACP CLIs/
    /// bridges are persistent (stdout never EOFs mid-session), so the reader is
    /// aborted on suspend AND on Drop (`abort_on_drop`, M5) to reap the child. When
    /// idle_ttl=None (default) the slot stays Active for life — pre-F-4 parity.
    suspend: Arc<SuspendController>,
    /// Per-backend idle timer (Some only when idle_ttl is set). Aborted on Drop.
    idle_timer: Option<tokio::task::JoinHandle<()>>,
    /// What a Dormant→dispatch wake needs to re-spawn the ACP CLI + replay the
    /// resume handshake (`session/load` against the bound acp_session_id).
    wake: AcpWakeRecipe,
    /// Shared reader inputs, cloned into the open-time reader AND every post-wake
    /// reader so they drain into the same broadcast/atomics/bindings.
    reader_state: AcpReaderState,
    /// F-4 turn-active flag (shared with the reader via `reader_state`): set on
    /// dispatch(Send), cleared by the reader at the terminal. The idle timer reads
    /// it so a streaming turn is never suspended mid-flight.
    turn_in_flight: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic counter incremented on each terminal envelope (`TurnResult` /
    /// `Detached`) emitted onto `event_tx`, paired with `last_terminal`.
    terminal_seq: Arc<AtomicU64>,
    /// Sticky last terminal envelope for lag recovery in `events()`.
    last_terminal: Arc<std::sync::Mutex<Option<StickyTerminal>>>,
    /// Logical session_id ← ACP backend session id binding. Filled by the reader
    /// when it claims the `session/new` response (which carries `sessionId`) or the
    /// `session/load` response (which does NOT — the sid is taken from
    /// `pending_resume_sid`). NOT pre-seeded on Resume: the ACP spec requires the
    /// client to wait for the full `session/load` response before prompting (the
    /// agent replays history via `session/update` first, then responds), so binding
    /// only on the response makes `bound_session()` gate the first prompt correctly.
    /// Never escapes upward except via BackendBound (the resume anchor). Two-id (§4.1).
    acp_session_id: Arc<Mutex<Option<String>>>,
    /// The resume sid an in-flight `session/load` is re-attaching to. Set in
    /// `run_handshake`'s Resume branch (instead of pre-seeding `acp_session_id`) and
    /// consumed by the reader when the load RESPONSE arrives: `session/load` returns
    /// no `sessionId`, so the reader binds `acp_session_id` to THIS value on success.
    pending_resume_sid: Arc<Mutex<Option<String>>>,
    /// The current model id (for SetMode/SetModel tracking + ConfigChanged).
    current_model: Arc<Mutex<Option<String>>>,
    /// rpc_id of the in-flight `session/new`|`session/load` request, so the reader
    /// claims its response → binds the ACP session id + fills discovery.
    pending_open: Arc<Mutex<Option<u64>>>,
    /// rpc_id of the in-flight `initialize` request, so the reader claims its
    /// RESPONSE and parses `authMethods[]` into `Discovered.auth_methods` (the auth
    /// capability the agent advertises at connect — hermes carries it, claude does
    /// not). Symmetric with `pending_open`.
    pending_init: Arc<Mutex<Option<u64>>>,
    /// rpc_id → client_msg_id for in-flight `session/prompt` requests. The reader
    /// claims the response, reads its `stopReason`, and synthesizes the terminal
    /// `TurnResult` (THE ACP-specific terminal path — see the module header).
    /// Sync mutex so `PromptDispatchGuard::drop` can clean up synchronously on
    /// future cancellation (`R15`).
    pending_prompts: Arc<std::sync::Mutex<PendingPromptsState>>,
    /// `(proc_epoch, rpc_id)` → `"mode→<v>"` / `"model→<v>"` / `"config:<k>→<v>"` for
    /// in-flight `session/set_*` requests (`B05`). Keyed by `proc_epoch` and cleaned up
    /// synchronously on timeout, cancellation, or superseding `SetMode` so a stale/late
    /// ACK can NEVER re-enable `full_auto_active` or overwrite a newer choice.
    pending_set: PendingSetMap,
    /// Monotonic child-process generation (`B05`), incremented on every `wake_handle`
    /// respawn so late responses from an older process epoch are impossible to match.
    proc_epoch: Arc<AtomicU64>,
    /// request_id → the options the agent OFFERED on a `session/request_permission`
    /// (each `(optionId, kind)`, kind ∈ allow_once/allow_always/reject_once/
    /// reject_always). The response MUST echo one of THOSE real optionIds — we used
    /// to hardcode "allow_once"/"cancelled", which bridges reject (→ tool silently
    /// denied) or mis-route (deny→client-abort). dispatch(AnswerPermission) looks up
    /// this set and picks the optionId matching the decision's kind.
    pending_perm_options: PendingPermOptions,
    /// Wave 0c-F: the composed first-message preamble (`[Assistant Rules]` block
    /// from `SessionConfig.init.preset_context`). ACP has no system-prompt wire
    /// field, so the preset is delivered by prepending this to the FIRST
    /// `session/prompt`. `take()`-drained on the first `dispatch(Send)` so it is
    /// applied exactly once; `None` = no preset (the pre-0c first prompt unchanged).
    pending_preamble: std::sync::Mutex<Option<String>>,
    /// Whether the session is currently CONFIRMED in a host-side full-auto sentinel
    /// mode (e.g. Antigravity `"yolo"`). Shared with the reader so incoming
    /// `session/request_permission` requests auto-approve ONLY after initial full-auto
    /// open or a confirmed `session/set_mode` JSON-RPC success response (`🔴 #4`).
    full_auto_active: Arc<std::sync::atomic::AtomicBool>,
    /// True while an outbound `session/set_mode` targeting the full-auto sentinel is
    /// in flight, used ONLY to normalize `agy acp`'s synchronous `current_mode_update`
    /// echo notification without prematurely auto-approving permissions (`🔴 #4`).
    mode_change_pending: Arc<std::sync::atomic::AtomicBool>,
    /// True when the currently running ACP child process was spawned with
    /// `--dangerously-skip-permissions` on its CLI argv (`🔴 #4`). Leaving full-auto
    /// while this is true requires respawning the ACP process without that CLI flag.
    spawned_with_skip_permissions: std::sync::atomic::AtomicBool,
    /// True once `run_handshake` has been invoked on a live/gated transport so
    /// runtime `SetMode` switches on full-auto dialects await JSON-RPC ACKs.
    live_rpc: std::sync::atomic::AtomicBool,
    /// Synchronous mirror of the bound ACP `sessionId` so `SessionBackend::current_backend_session_id`
    /// can read it immediately after `events()` subscription (`🔴 #11`).
    bound_sid_snapshot: Arc<std::sync::Mutex<Option<String>>>,
    /// Connect/resume JSON-RPC error captured from `initialize` or
    /// `session/new|resume|load`, surfaced immediately by `bound_session()`.
    open_error: OpenErrorSlot,
    /// `B15`: `true` ONLY while the most recent handshake error specifically came
    /// from `session/resume` / `session/load` (never `initialize`, `session/new`,
    /// or post-resume Turn-1 `session/prompt`).
    last_open_error_was_resume: Arc<std::sync::atomic::AtomicBool>,
    /// Wakes `bound_session_within` and `ensure_startup_calibrated` as soon as
    /// `pending_open` settles or `terminate()` revokes the session.
    open_notify: Arc<tokio::sync::Notify>,
    /// Waiters for in-flight `session/set_mode`, `session/set_model`, and
    /// `session/set_config_option` RPCs so startup calibration can confirm
    /// the agent accepted desired settings before releasing the first prompt.
    pending_set_waiters: PendingSetWaiters,
    /// Latest desired `(mode, model, effort)` across open-time seed and explicit
    /// runtime switches (`SetMode` / `SetModel` / `SetConfigOption`), preventing
    /// startup calibration from overwriting an explicit switch and preserving
    /// choices across idle-wake respawns.
    runtime_desired: Arc<std::sync::Mutex<DesiredSessionConfig>>,
    /// Single-flight gate ensuring startup/wake config calibration completes
    /// before the first business `session/prompt` is emitted (closed-loop R10).
    calibration_gate: Mutex<CalibrationState>,
    /// Shared admission mutex (`B06` + `B16`) serializing business turn start
    /// (`Command::Send`) against permission-tightening respawns (`SetMode`) and
    /// explicit `SetModel` / `SetConfigOption` updates.
    dispatch_gate: Mutex<()>,
    /// Optional turn-locked model expectation set by `send_with_stable_model` (`🔴 2`),
    /// re-verified after `ensure_awake_with_mode` + `ensure_startup_calibrated` before
    /// writing `session/prompt` so an unselected session cannot silently cross-model
    /// replay if a wake handshake switches the server's default model.
    expected_turn_model: std::sync::Mutex<Option<Option<String>>>,
}

/// Per-request_id offered permission options, wire id, and recovery metadata recorded
/// on `session/request_permission`, behind a sync Mutex so both `AnswerPermission`
/// and `SessionBackend::pending_permission_requests` (`GET /confirmations`) can
/// read/update it synchronously in insertion order.
#[derive(Debug, Clone)]
struct PendingPermEntry {
    seq: u64,
    wire_id: Value,
    options: Vec<(String, String)>,
    tool_name: String,
    questions: Option<Value>,
}

#[derive(Debug, Default)]
struct PendingPermRegistry {
    next_seq: u64,
    entries: HashMap<String, PendingPermEntry>,
}

impl PendingPermRegistry {
    fn insert(
        &mut self,
        request_id: String,
        wire_id: Value,
        options: Vec<(String, String)>,
        tool_name: String,
        questions: Option<Value>,
    ) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.entries.insert(
            request_id,
            PendingPermEntry {
                seq,
                wire_id,
                options,
                tool_name,
                questions,
            },
        );
    }

    fn remove(&mut self, request_id: &str) -> Option<PendingPermEntry> {
        self.entries.remove(request_id)
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn snapshot(&self) -> Vec<PendingPermissionView> {
        let mut items: Vec<(u64, PendingPermissionView)> = self
            .entries
            .iter()
            .map(|(request_id, entry)| {
                (
                    entry.seq,
                    PendingPermissionView {
                        request_id: request_id.clone(),
                        tool_name: entry.tool_name.clone(),
                        questions: entry.questions.clone(),
                    },
                )
            })
            .collect();
        items.sort_by_key(|(seq, _)| *seq);
        items.into_iter().map(|(_, view)| view).collect()
    }
}

type PendingPermOptions = Arc<std::sync::Mutex<PendingPermRegistry>>;

/// What a pending `session/prompt` carries so the reader can synthesize the
/// terminal when its response lands.
#[derive(Clone)]
struct PendingPrompt {
    /// The turn epoch this prompt opened (stamped on the synthesized TurnResult).
    turn_gen: u64,
    wire_committed: bool,
    frame_written: bool,
}

#[derive(Default)]
struct PendingPromptsState {
    requests: HashMap<u64, PendingPrompt>,
    deferred_terminal: Option<(u64, SessionEvent)>,
}

impl PendingPromptsState {
    fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    fn clear(&mut self) {
        self.requests.clear();
        self.deferred_terminal = None;
    }

    fn begin_write(&mut self, id: u64) -> bool {
        let Some(prompt) = self.requests.get_mut(&id) else {
            return false;
        };
        prompt.wire_committed = true;
        if self
            .deferred_terminal
            .as_ref()
            .is_some_and(|(epoch, _)| *epoch == prompt.turn_gen)
        {
            self.deferred_terminal = None;
        }
        true
    }

    fn finish_write(&mut self, id: u64) {
        if let Some(prompt) = self.requests.get_mut(&id) {
            prompt.frame_written = true;
        }
    }

    fn remove_uncommitted(&mut self, id: u64) -> Option<PendingPrompt> {
        if self.requests.get(&id).is_some_and(|prompt| !prompt.wire_committed) {
            self.requests.remove(&id)
        } else {
            None
        }
    }
}

/// Reader-discovered models/modes (from the `session/new`|`load` response).
/// `capabilities()` merges these into the returned snapshot.
#[derive(Default, Clone)]
struct Discovered {
    models: Vec<ModelInfo>,
    modes: Vec<ModeInfo>,
    current_model: Option<String>,
    last_observed_model: Option<String>,
    current_mode: Option<String>,
    current_thought_level: Option<String>,
    /// Auth method ids advertised in the `initialize` RESPONSE (`authMethods[].id`).
    /// hermes returns e.g. `[bedrock, hermes-setup]`; claude ACP returns none.
    /// Non-empty ⇒ `capabilities().auth_methods` + `answer_auth` cap flip true.
    auth_methods: Vec<String>,
    /// #101: slash commands from the `available_commands_update` session/update
    /// (`update.availableCommands[{name, description, input?}]` — wire-pinned from
    /// hermes + claude-acp captures). `capabilities()` merges them on read.
    slash_commands: Vec<crate::capability::SlashCommandInfo>,
    /// G4: the ids of GENERIC config options the agent advertised in the
    /// `session/new|load` response `configOptions[]` (and `config_option_update`
    /// notifications) — e.g. claude-acp `effort` (category `thought_level`). `mode`/
    /// `model` are EXCLUDED (they have dedicated set_mode/set_model arms). A
    /// non-empty set is what gates `Command::SetConfigOption` (advertised ⟺ settable),
    /// keeping the cap-behavior invariant honest. Ids only — the rich catalog
    /// (values/labels) surfaces to the UI via the existing modes/models path; this
    /// is purely the dispatch allowlist.
    config_options: Vec<String>,
    /// Dialect configuration shared with the reader and `map_update`.
    dialect: AcpDialectOptions,
    /// Shared confirmed full-auto sentinel latch (`true` while confirmed in `"yolo"`).
    full_auto_active: Arc<std::sync::atomic::AtomicBool>,
    /// Suppress mode echoes while a waiting caller still owns the change.
    mode_change_pending: Arc<std::sync::atomic::AtomicBool>,
    /// Shared desired mode for stale ACK and unconfirmed echo filtering.
    runtime_desired: Arc<std::sync::Mutex<DesiredSessionConfig>>,
    /// Count of non-empty stdout lines observed in the current process epoch.
    stdout_frames: Arc<AtomicU64>,
    /// Whether a stdout line in the current process epoch began with a UTF-8 BOM (`\u{feff}`).
    bom_prefixed: Arc<std::sync::atomic::AtomicBool>,
}

impl Discovered {
    /// Normalize an agent-reported wire mode id back to the host full-auto
    /// sentinel (e.g. `"accept-edits"` -> `"yolo"`) while full-auto is confirmed
    /// for the current process.
    fn normalize_observed_mode(&self, mode: Option<String>) -> Option<String> {
        let mode = mode?;
        if self.full_auto_active.load(Ordering::SeqCst)
            && let (Some(host_mode), Some(wire_mode)) = (
                self.dialect.host_full_auto_mode.as_ref(),
                self.dialect.full_auto_wire_mode.as_deref(),
            )
            && mode == wire_mode
        {
            return Some(host_mode.id.clone());
        }
        Some(mode)
    }

    fn observe_mode_update(&mut self, wire_mode: Option<String>) -> Option<String> {
        if self.mode_change_pending.load(Ordering::SeqCst)
            || self
                .runtime_desired
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mode_repair_needed
        {
            return None;
        }
        let mode = self.normalize_observed_mode(wire_mode)?;
        if self.current_mode.as_ref() == Some(&mode)
            || (!self.full_auto_active.load(Ordering::SeqCst)
                && self
                    .dialect
                    .host_full_auto_mode
                    .as_ref()
                    .is_some_and(|host| mode == host.id))
        {
            return None;
        }
        self.current_mode = Some(mode.clone());
        Some(mode)
    }

    /// Resolve a `configOptions["model"].currentValue` token against the
    /// discovered `available_models` list. `agy acp` reports full suffixed ids
    /// in top-level `models.availableModels` (`"gemini-3-flash-low"`) while
    /// splitting `configOptions` into `model: "gemini-3-flash"` plus
    /// `thought_level: "low"` (live-verified on `agy 1.5.8`). Recombining
    /// `"{model}-{thought_level}"` when `model` alone is absent from
    /// `self.models` keeps `ConfigChanged` aligned with `available_models`
    /// without altering bridges whose `model` token already matches directly.
    fn normalize_observed_model(&self, model: Option<String>, thought_level: Option<&str>) -> Option<String> {
        let model = model?;
        if !self.models.is_empty()
            && !self.models.iter().any(|m| m.id == model)
            && let Some(level) = thought_level
        {
            let candidate = format!("{model}-{level}");
            if self.models.iter().any(|m| m.id == candidate) {
                return Some(candidate);
            }
        }
        Some(model)
    }
}

/// Broadcast ring capacity for `AcpSessionBackend::event_tx`. Sized to absorb
/// high-frequency subagent / `/swarm` / tool updates while downstream consumers
/// flush SQLite segments; paired with [`StickyTerminal`] so a dropped terminal
/// (`TurnResult` / `Detached`) is still recovered on broadcast lag.
const EVENT_CHANNEL_CAPACITY: usize = 4_096;

/// Sticky record of the most recent terminal envelope (`TurnResult` / `Detached`),
/// keyed by a monotonic sequence number so a lagging `events()` subscriber can
/// recover a terminal that fell off `event_tx`'s ring buffer without replaying
/// terminals that occurred before the subscriber attached.
#[derive(Clone)]
struct StickyTerminal {
    seq: u64,
    envelope: SessionEnvelope,
}

impl AcpSessionBackend {
    /// Test-support seam: build over an injected `AgentIo` replaying an ACP
    /// JSON-RPC fixture WITHOUT spawning a real CLI — proves the
    /// parse/reverse-RPC/dispatch contract end-to-end.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn build_with_io(session_id: impl Into<String>, io: Box<dyn AgentIo>) -> Self {
        Self::spawn(session_id.into(), io).await
    }

    /// Test-support seam: build over an injected `AgentIo` with explicit
    /// [`AcpDialectOptions`] and optional initial `SessionConfig`.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn build_with_io_and_dialect(
        session_id: impl Into<String>,
        io: Box<dyn AgentIo>,
        dialect: AcpDialectOptions,
        config: SessionConfig,
    ) -> Self {
        let wake = AcpWakeRecipe {
            #[cfg(any(test, feature = "test-support"))]
            test_wake_io: None,
            spawner: None,
            command: None,
            config,
            dialect,
        };
        Self::spawn_with_wake(session_id.into(), io, wake, None).await
    }

    /// Test-support seam: build a SUSPENDABLE backend with a caller-supplied
    /// `Spawner` + ACP `command` (to observe the wake re-spawn) and an `idle_ttl_ms`.
    /// Lets a test drive the suspend→wake path: the idle slot suspends, and the
    /// next dispatch wakes via the supplied spawner (asserting the resume re-spawn).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn build_with_io_suspending(
        session_id: impl Into<String>,
        io: Box<dyn AgentIo>,
        spawner: Arc<dyn Spawner>,
        command: aionui_common::CommandSpec,
        idle_ttl_ms: i64,
    ) -> Self {
        let wake = AcpWakeRecipe {
            #[cfg(any(test, feature = "test-support"))]
            test_wake_io: None,
            spawner: Some(spawner),
            command: Some(command),
            config: SessionConfig::default(),
            dialect: AcpDialectOptions::default(),
        };
        Self::spawn_with_wake(session_id.into(), io, wake, Some(idle_ttl_ms)).await
    }

    /// Test-support seam: pre-bind the ACP session id (what the `session/new`
    /// response does on the live path). `open_session` runs the handshake;
    /// `build_with_io` skips it, so a hermetic `dispatch(Send)` / terminal test
    /// uses this to satisfy `bound_session()` without a live process.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn bind_for_test(&self, acp_session_id: impl Into<String>) {
        let sid = acp_session_id.into();
        *self.bound_sid_snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
        *self.acp_session_id.lock().await = Some(sid);
        *self.pending_open.lock().await = None;
        self.calibration_gate.lock().await.await_acks = false;
        self.open_notify.notify_waiters();
    }

    /// Test-support seam: register a pending `session/new`|`session/load` rpc id
    /// so a hermetic fixture can replay that response and exercise the reader's
    /// open-response path (bind ACP sid → `BackendBound{Some}` + discovery fill).
    /// On the live path `open_session` sets this; `build_with_io` skips it.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn set_pending_open_for_test(&self, rpc_id: u64) {
        *self.pending_open.lock().await = Some(rpc_id);
    }

    /// Test-support seam: register a pending `initialize` rpc id so a hermetic
    /// fixture can replay that response and exercise the reader's auth-discovery
    /// path (parse `authMethods[]` → `Discovered.auth_methods` → capabilities()).
    /// On the live path `run_handshake` sets this; `build_with_io` skips it.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn set_pending_init_for_test(&self, rpc_id: u64) {
        *self.pending_init.lock().await = Some(rpc_id);
    }

    /// Test-support seam: stash the in-flight resume sid, marking the reader as
    /// inside a `session/load` replay window (what `run_handshake`'s Resume branch
    /// sets). Lets a hermetic fixture prove the reader SUPPRESSES the historical
    /// `session/update` replay from the UI event stream while a resume load is
    /// in flight. `build_with_io` skips the handshake, so a test seeds it here.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn set_pending_resume_sid_for_test(&self, sid: impl Into<String>) {
        *self.pending_resume_sid.lock().await = Some(sid.into());
    }

    /// Test-support seam: register a pending `session/set_model`|`session/set_mode`
    /// rpc id + label so a hermetic fixture can replay an error response and assert
    /// the reader surfaces a `Notice` (not a silent drop). On the live path
    /// `dispatch(SetModel/SetMode)` registers it.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn set_pending_set_for_test(&self, rpc_id: u64, label: impl Into<String>) {
        let epoch = self.proc_epoch.load(Ordering::SeqCst);
        self.pending_set.lock().unwrap_or_else(|e| e.into_inner()).insert(
            (epoch, rpc_id),
            PendingSetEntry {
                label: label.into(),
                mode_seq: None,
                mode_waits_for_caller: false,
            },
        );
    }

    /// Test-support seam: check whether startup/explicit calibration has settled for the latest `config_seq`.
    #[cfg(test)]
    async fn is_calibrated_for_test(&self) -> bool {
        let seq = self
            .runtime_desired
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config_seq;
        self.calibration_gate.lock().await.is_calibrated_for(seq)
    }

    /// Test-support seam: set the Wave 0c-F first-message preamble (the production
    /// path composes it from `SessionConfig.init.preset_context` in
    /// `spawn_with_wake`; `build_with_io` uses an inert config, so a hermetic test
    /// seeds it here to exercise the first-prompt prepend).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn set_pending_preamble_for_test(&self, preamble: impl Into<String>) {
        *self.pending_preamble.lock().unwrap_or_else(|e| e.into_inner()) = Some(preamble.into());
    }

    #[cfg(any(test, feature = "test-support"))]
    async fn spawn(session_id: String, io: Box<dyn AgentIo>) -> Self {
        Self::spawn_with_wake(session_id, io, AcpWakeRecipe::inert(), None).await
    }

    /// G6 test seam: build a backend whose wake recipe carries DESIRED mode/model
    /// (what the conversation wanted), so `reconcile_startup_config` has something
    /// to align the agent's OBSERVED values to. No spawner (never suspends).
    #[cfg(any(test, feature = "test-support"))]
    pub async fn build_with_io_and_desired(
        session_id: impl Into<String>,
        io: Box<dyn AgentIo>,
        desired_mode: Option<String>,
        desired_model: Option<String>,
    ) -> Self {
        let wake = AcpWakeRecipe {
            #[cfg(any(test, feature = "test-support"))]
            test_wake_io: None,
            spawner: None,
            command: None,
            config: SessionConfig {
                mode: desired_mode,
                model: desired_model,
                ..SessionConfig::default()
            },
            dialect: AcpDialectOptions::default(),
        };
        Self::spawn_with_wake(session_id.into(), io, wake, None).await
    }

    /// G6 test seam: seed the reader-discovered (OBSERVED) current mode/model, as if
    /// the `session/new|load` response had already been parsed, so a test can drive
    /// `reconcile_startup_config` without a live handshake round-trip.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn seed_observed_for_test(&self, mode: Option<String>, model: Option<String>) {
        let mut disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
        disc.current_mode = mode;
        disc.current_model = model;
    }

    /// Spawn + (optionally) enable F-4 idle self-suspend. `wake` carries what a
    /// Dormant→dispatch wake needs (the ACP command + spawner + config);
    /// idle_ttl=None = never suspend (the `spawn` default).
    async fn spawn_with_wake(
        session_id: String,
        io: Box<dyn AgentIo>,
        wake: AcpWakeRecipe,
        idle_ttl_ms: Option<i64>,
    ) -> Self {
        let io: Arc<dyn AgentIo> = Arc::from(io);
        crate::StartupCleanup::register_io(&io);
        let turn_gen = Arc::new(AtomicU64::new(0));
        let acp_session_id = Arc::new(Mutex::new(None));
        let pending_resume_sid = Arc::new(Mutex::new(None));
        let current_model = Arc::new(Mutex::new(None));
        let pending_open = Arc::new(Mutex::new(None));
        let pending_init = Arc::new(Mutex::new(None));
        let pending_prompts = Arc::new(std::sync::Mutex::new(PendingPromptsState::default()));
        let pending_set: PendingSetMap = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let pending_set_waiters: PendingSetWaiters = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let proc_epoch = Arc::new(AtomicU64::new(1));
        let pending_perm_options: PendingPermOptions = Arc::new(std::sync::Mutex::new(PendingPermRegistry::default()));
        let open_error: OpenErrorSlot = Arc::new(Mutex::new(None));
        let last_open_error_was_resume = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let open_notify = Arc::new(tokio::sync::Notify::new());
        let initial_skip_perms = wake
            .command
            .iter()
            .flat_map(|cmd| &cmd.args)
            .chain(&wake.config.extra_args)
            .any(|a| a == "--dangerously-skip-permissions");
        // `B05`: NEVER pre-activate `full_auto_active` on cold start before the current
        // process epoch's handshake or `session/set_mode` ACK confirms full-auto mode!
        let full_auto_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mode_change_pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let initial_model = if wake.dialect.antigravity {
            aionui_common::ModelSelectionKind::explicit(wake.config.model.as_deref()).map(str::to_owned)
        } else {
            wake.config.model.clone()
        };
        let has_desired = wake.config.mode.is_some() || initial_model.is_some() || wake.config.effort.is_some();
        let initial_desired = DesiredSessionConfig {
            mode: wake.config.mode.clone(),
            model: initial_model,
            effort: wake.config.effort.clone(),
            config_options: BTreeMap::new(),
            mode_seq: 0,
            mode_repair_needed: false,
            config_seq: u64::from(has_desired),
        };
        let runtime_desired = Arc::new(std::sync::Mutex::new(initial_desired));
        let bound_sid_snapshot = Arc::new(std::sync::Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered {
            dialect: wake.dialect.clone(),
            full_auto_active: full_auto_active.clone(),
            mode_change_pending: mode_change_pending.clone(),
            runtime_desired: runtime_desired.clone(),
            ..Discovered::default()
        }));
        let turn_in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let terminal_seq = Arc::new(AtomicU64::new(0));
        let last_terminal = Arc::new(std::sync::Mutex::new(None));
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);

        let (stdin, stdout) = match io.take_stdio().await {
            Some((stdin, stdout)) => (Some(stdin), Some(stdout)),
            None => (None, None),
        };
        let stdin = Arc::new(Mutex::new(stdin));

        let suspend_slot = Arc::new(std::sync::OnceLock::new());
        let reader_state = AcpReaderState {
            antigravity: wake.dialect.antigravity,
            session_id: session_id.clone(),
            current_proc_epoch: proc_epoch.clone(),
            idle_exit_epoch: Arc::new(AtomicU64::new(0)),
            turn_gen: turn_gen.clone(),
            event_tx: event_tx.clone(),
            acp_session_id: acp_session_id.clone(),
            bound_sid_snapshot: bound_sid_snapshot.clone(),
            pending_resume_sid: pending_resume_sid.clone(),
            current_model: current_model.clone(),
            pending_open: pending_open.clone(),
            pending_init: pending_init.clone(),
            pending_prompts: pending_prompts.clone(),
            pending_set: pending_set.clone(),
            pending_set_waiters: pending_set_waiters.clone(),
            pending_perm_options: pending_perm_options.clone(),
            open_error: open_error.clone(),
            last_open_error_was_resume: last_open_error_was_resume.clone(),
            open_notify: open_notify.clone(),
            discovered: discovered.clone(),
            stdin: stdin.clone(),
            turn_in_flight: turn_in_flight.clone(),
            terminal_seq: terminal_seq.clone(),
            last_terminal: last_terminal.clone(),
            suspend_slot: suspend_slot.clone(),
            writer_failed: Arc::new(tokio::sync::Notify::new()),
        };
        let reader = start_acp_reader(&reader_state, 1, stdout, io.clone());

        // Wave 0c-F: compose the first-message preamble from the preset context.
        // ACP has no system-prompt field, so a non-empty preset is delivered by
        // prepending an `[Assistant Rules]` block to the first prompt (light-mode
        // format, byte-identical to the legacy first_message_injector). Skip on a
        // resumed session (its history already carries the initial rules block)
        // and avoid double-wrapping when the caller already composed `[Assistant Rules]`.
        let pending_preamble = std::sync::Mutex::new(if wake.config.init.resume {
            None
        } else {
            wake.config
                .init
                .preset_context
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|ctx| {
                    if ctx.starts_with("[Assistant Rules]") {
                        ctx.to_string()
                    } else {
                        format!("[Assistant Rules]\n{ctx}\n[/Assistant Rules]")
                    }
                })
        });

        let suspend = Arc::new(SuspendController::active(
            ProcHandle::new(reader, io),
            idle_ttl_ms,
            aionui_common::now_ms(),
        ));
        suspend.register_startup();
        let _ = suspend_slot.set(Arc::downgrade(&suspend));
        let idle_timer = {
            let tif = turn_in_flight.clone();
            // 009 R6 cleanup path 3: emit BackendSuspended on idle-reap → orchestrator
            // clears the workflow_roster (a running workflow's task_notification will
            // never arrive once the process is reaped).
            let etx = event_tx.clone();
            let sid = session_id.clone();
            let tgen = turn_gen.clone();
            spawn_idle_timer(
                &suspend,
                idle_check_interval_ms(idle_ttl_ms),
                aionui_common::now_ms,
                move || tif.load(std::sync::atomic::Ordering::SeqCst),
                move || {
                    let _ = etx.send(SessionEnvelope {
                        session_id: sid.clone(),
                        turn_gen: tgen.load(std::sync::atomic::Ordering::SeqCst),
                        event: SessionEvent::BackendSuspended,
                    });
                },
            )
        };

        let capabilities = acp_capabilities_for_dialect(&wake.dialect);

        Self {
            session_id,
            capabilities,
            discovered,
            rpc_id: AtomicU64::new(0),
            turn_gen,
            has_dispatched_prompt: Arc::default(),
            stdin,
            event_tx,
            suspend,
            idle_timer,
            wake,
            reader_state,
            turn_in_flight,
            terminal_seq,
            last_terminal,
            acp_session_id,
            pending_resume_sid,
            pending_perm_options,
            current_model,
            pending_open,
            pending_init,
            pending_prompts,
            pending_set,
            proc_epoch,
            pending_preamble,
            full_auto_active,
            mode_change_pending,
            spawned_with_skip_permissions: std::sync::atomic::AtomicBool::new(initial_skip_perms),
            live_rpc: std::sync::atomic::AtomicBool::new(false),
            bound_sid_snapshot,
            open_error,
            last_open_error_was_resume,
            open_notify,
            pending_set_waiters,
            runtime_desired,
            calibration_gate: Mutex::new(CalibrationState {
                acked_calibrated_seq: 0,
                await_acks: false,
            }),
            dispatch_gate: Mutex::new(()),
            expected_turn_model: std::sync::Mutex::new(None),
        }
    }

    /// Write one JSON-RPC frame (request or response) as a single line.
    /// On partial write / timeout / cancellation (`R15`), seals stdin and
    /// terminates the child process so corrupted framing is NEVER reused.
    async fn write_frame(&self, frame: Value) -> Result<(), BackendError> {
        write_frame_to(&self.stdin, Some(self.frame_teardown()), frame, || Ok(()), || {}).await
    }

    fn frame_teardown(&self) -> FrameTeardown<'_> {
        FrameTeardown {
            suspend: &self.suspend,
            writer_failed: &self.reader_state.writer_failed,
        }
    }

    /// Write one handshake JSON-RPC frame while `SuspendController.slot` may be
    /// held by `ensure_awake`: seals stdin on error/timeout/cancellation without
    /// re-entering `SuspendController.slot` (the enclosing `open_session` or
    /// `ensure_awake` reaps the child immediately).
    async fn write_handshake_frame(&self, frame: Value) -> Result<(), BackendError> {
        write_frame_to(&self.stdin, None, frame, || Ok(()), || {}).await
    }

    async fn write_prompt_frame(&self, id: u64, frame: Value) -> Result<(), BackendError> {
        let pending = Arc::clone(&self.pending_prompts);
        let dispatched = Arc::clone(&self.has_dispatched_prompt);
        write_frame_to(
            &self.stdin,
            Some(self.frame_teardown()),
            frame,
            || {
                let mut state = self.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
                if state.begin_write(id) {
                    Ok(())
                } else {
                    Err(BackendError::Transport(
                        "acp prompt superseded or turn already terminated before write".into(),
                    ))
                }
            },
            move || {
                let mut state = pending.lock().unwrap_or_else(|e| e.into_inner());
                state.finish_write(id);
                dispatched.store(true, Ordering::SeqCst);
            },
        )
        .await
    }

    fn next_rpc_id(&self) -> u64 {
        self.rpc_id.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Resolve the bound ACP session id, waiting briefly for the session/new|load
    /// response the reader binds. Every `session/prompt` + `session/set_*` needs it.
    async fn bound_session(&self) -> Result<String, BackendError> {
        self.bound_session_within(super::handshake_budget()).await
    }

    /// Inner (test seam, mirrors codex bound_thread_within): wait for the `acp_session_id`
    /// binding within `budget` while immediately surfacing `terminate()` or connect/resume
    /// JSON-RPC errors (`initialize` / `session/new|load|resume`) instead of spinning for 30s.
    async fn bound_session_within(&self, budget: std::time::Duration) -> Result<String, BackendError> {
        let deadline = tokio::time::Instant::now() + budget;
        loop {
            if self.suspend.is_terminated() {
                return Err(BackendError::Transport("acp session has been terminated".into()));
            }
            let notified = self.open_notify.notified();
            if let Some(open_err) = self.open_error.lock().await.clone() {
                // `B15`: ONLY map to `BackendError::SessionNotFound` when the failure came
                // specifically from `session/resume` / `session/load`, NEVER from `initialize`
                // or `session/new`.
                if open_err.stage == HandshakeStage::SessionResume {
                    let reason = crate::state::ErrorReason::Backend {
                        api_error_status: open_err.api_error_status,
                        message: open_err.message.clone(),
                    };
                    if crate::state::is_unrecoverable_resume_error(&reason) {
                        return Err(BackendError::SessionNotFound(open_err.message));
                    }
                }
                if let Some(inner_attempts) = open_err.upstream_attempts {
                    return Err(BackendError::UpstreamUnavailable {
                        message: open_err.message,
                        inner_attempts,
                    });
                }
                return Err(BackendError::Transport(open_err.message));
            }
            if self.pending_open.lock().await.is_none()
                && let Some(sid) = self.acp_session_id.lock().await.clone()
            {
                return Ok(sid);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let step = (deadline - now).min(std::time::Duration::from_millis(50));
            let _ = tokio::time::timeout(step, notified).await;
        }
        let init_pending = self.pending_init.lock().await.is_some();
        let open_pending = self.pending_open.lock().await.is_some();
        let is_resume = self.pending_resume_sid.lock().await.is_some();
        let resume_method = if self.wake.dialect.use_session_resume {
            "session/resume"
        } else {
            "session/load"
        };
        let (stage, reason_detail) = if init_pending {
            (
                "initialize",
                "initialize response not received within handshake budget".to_owned(),
            )
        } else if !open_pending {
            (
                "session_bind",
                "open response received without valid sessionId".to_owned(),
            )
        } else if is_resume {
            (
                "session_resume",
                format!("{resume_method} response not received within handshake budget"),
            )
        } else {
            (
                "session_open",
                "session/new response not received within handshake budget".to_owned(),
            )
        };
        let (stdout_frames, bom_prefixed) = {
            let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
            (
                disc.stdout_frames.load(Ordering::SeqCst),
                disc.bom_prefixed.load(Ordering::SeqCst),
            )
        };
        tracing::warn!(
            session_id = %self.session_id,
            stage,
            budget_ms = budget.as_millis() as u64,
            stdout_frames,
            bom_prefixed,
            terminated = self.suspend.is_terminated(),
            "acp handshake timed out before session bind"
        );
        Err(BackendError::HandshakeTimeout(format!(
            "acp sessionId not bound ({reason_detail})"
        )))
    }

    /// G4: did the agent advertise a GENERIC config option with this id (from the
    /// discovered `configOptions[]`)? Gates `Command::SetConfigOption` so the
    /// cap-behavior invariant holds (advertised ⟺ settable; an agent with no generic
    /// options rejects). `mode`/`model` are intentionally NOT here — they route to
    /// the dedicated set_mode/set_model arms before reaching SetConfigOption.
    fn has_config_option(&self, option_id: &str) -> bool {
        self.discovered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .config_options
            .iter()
            .any(|id| id == option_id)
    }

    fn needs_startup_calibration(&self) -> bool {
        self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner()).has_any()
    }

    async fn wait_for_config_option_discovery(&self, pred: impl Fn(&Discovered) -> bool) -> bool {
        {
            let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
            if pred(&disc) {
                return true;
            }
        }
        if !self.live_rpc.load(Ordering::SeqCst) {
            return false;
        }
        let deadline = tokio::time::Instant::now() + DISCOVERY_CONFIG_OPTIONS_BUDGET;
        loop {
            if self.suspend.is_terminated() {
                return false;
            }
            let notified = self.open_notify.notified();
            {
                let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
                if pred(&disc) {
                    return true;
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }
    }

    async fn await_set_response(
        &self,
        key: (u64, u64),
        rx: tokio::sync::oneshot::Receiver<SetResponse>,
        context: &str,
    ) -> SetResponse {
        match tokio::time::timeout(super::handshake_budget(), rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(SetRpcFailure::Rejected(msg)))) => {
                Err(SetRpcFailure::Rejected(format!("{context} rejected: {msg}")))
            }
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(BackendError::Transport(format!("{context} interrupted before agent response")).into()),
            Err(_) => {
                self.pending_set.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                self.pending_set_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key);
                Err(BackendError::HandshakeTimeout(format!("{context} timed out waiting for ACP response")).into())
            }
        }
    }

    async fn send_set_mode_rpc(
        &self,
        sid: &str,
        mode: String,
        await_ack: bool,
    ) -> Result<ModeCallGuard<'_>, BackendError> {
        let host_mode = self
            .wake
            .dialect
            .host_full_auto_mode
            .as_ref()
            .filter(|m| mode.eq_ignore_ascii_case(&m.id));
        let full_auto = host_mode.is_some();
        let mode = host_mode.map_or(mode, |host| host.id.clone());
        let wire_mode = if full_auto {
            self.wake.dialect.full_auto_wire_mode.as_deref().unwrap_or(&mode)
        } else {
            self.full_auto_active.store(false, Ordering::SeqCst);
            &mode
        };
        let (prev_desired, seq) = {
            let mut desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
            desired.mode_seq = desired.mode_seq.wrapping_add(1);
            (desired.mode.replace(mode.clone()), desired.mode_seq)
        };
        self.mode_change_pending.store(await_ack, Ordering::SeqCst);
        let id = self.next_rpc_id();
        let key = (self.proc_epoch.load(Ordering::SeqCst), id);
        self.pending_set.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key,
            PendingSetEntry {
                label: format!("mode\u{2192}{mode}"),
                mode_seq: Some(seq),
                mode_waits_for_caller: await_ack,
            },
        );
        let waiter = if await_ack {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.pending_set_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, tx);
            Some(rx)
        } else {
            None
        };
        let frame = json!({
            "jsonrpc": "2.0", "id": id, "method": "session/set_mode",
            "params": { "sessionId": sid, "modeId": wire_mode }
        });
        let call_guard = ModeCallGuard {
            backend: self,
            key,
            seq,
            prev_desired,
            mode,
            full_auto,
            await_ack,
            state: std::sync::atomic::AtomicU8::new(MODE_COMMIT_PENDING),
        };
        self.write_frame(frame).await?;
        if let Some(rx) = waiter {
            self.await_set_response(key, rx, &format!("session/set_mode({})", call_guard.mode))
                .await?;
        }
        Ok(call_guard)
    }

    async fn send_set_model_rpc(&self, sid: &str, model: String, await_ack: bool) -> SetResponse {
        struct SetCallGuard<'a> {
            backend: &'a AcpSessionBackend,
            key: (u64, u64),
            committed: bool,
        }
        impl Drop for SetCallGuard<'_> {
            fn drop(&mut self) {
                if self.committed {
                    return;
                }
                self.backend
                    .pending_set
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
                self.backend
                    .pending_set_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
            }
        }

        let id = self.next_rpc_id();
        let key = (self.proc_epoch.load(Ordering::SeqCst), id);
        self.pending_set.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key,
            PendingSetEntry {
                label: format!("model\u{2192}{model}"),
                mode_seq: None,
                mode_waits_for_caller: false,
            },
        );
        let waiter = if await_ack {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.pending_set_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, tx);
            Some(rx)
        } else {
            None
        };
        let mut call_guard = SetCallGuard {
            backend: self,
            key,
            committed: false,
        };
        self.write_frame(json!({
            "jsonrpc": "2.0", "id": id, "method": "session/set_model",
            "params": { "sessionId": sid, "modelId": model }
        }))
        .await?;
        if let Some(rx) = waiter {
            self.await_set_response(key, rx, &format!("session/set_model({model})"))
                .await?;
        }
        *self.current_model.lock().await = Some(model);
        call_guard.committed = true;
        Ok(())
    }

    async fn resolve_config_option_id(&self, option_id: String) -> Result<String, BackendError> {
        let thought_level_alias = matches!(option_id.as_str(), "reasoning_effort" | "effort");
        self.wait_for_config_option_discovery(|disc| {
            disc.config_options
                .iter()
                .any(|id| id == &option_id || (thought_level_alias && id == "thought_level"))
        })
        .await;
        if self.has_config_option(&option_id) {
            Ok(option_id)
        } else if thought_level_alias && self.has_config_option("thought_level") {
            Ok("thought_level".to_owned())
        } else {
            Err(BackendError::CommandNotSupported {
                command: "set_config_option",
            })
        }
    }

    async fn send_set_config_option_rpc(
        &self,
        sid: &str,
        effective_id: String,
        value: String,
        await_ack: bool,
    ) -> Result<(), BackendError> {
        struct SetCallGuard<'a> {
            backend: &'a AcpSessionBackend,
            key: (u64, u64),
            committed: bool,
        }
        impl Drop for SetCallGuard<'_> {
            fn drop(&mut self) {
                if self.committed {
                    return;
                }
                self.backend
                    .pending_set
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
                self.backend
                    .pending_set_waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.key);
            }
        }

        let id = self.next_rpc_id();
        let key = (self.proc_epoch.load(Ordering::SeqCst), id);
        self.pending_set.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key,
            PendingSetEntry {
                label: format!("config:{effective_id}\u{2192}{value}"),
                mode_seq: None,
                mode_waits_for_caller: false,
            },
        );
        let waiter = if await_ack {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.pending_set_waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, tx);
            Some(rx)
        } else {
            None
        };
        let mut call_guard = SetCallGuard {
            backend: self,
            key,
            committed: false,
        };
        self.write_frame(json!({
            "jsonrpc": "2.0", "id": id, "method": "session/set_config_option",
            "params": {
                "sessionId": sid,
                "configId": effective_id,
                "optionId": effective_id,
                "value": value,
            }
        }))
        .await?;
        if let Some(rx) = waiter {
            self.await_set_response(key, rx, &format!("session/set_config_option({effective_id}={value})"))
                .await?;
        }
        call_guard.committed = true;
        Ok(())
    }

    /// Closed-loop R10 + G6: single-flight calibration barrier ensuring that on
    /// initial `open_session` AND after an idle-wake respawn (`wake_handle`), the
    /// session's desired `mode`, `model`, and `effort`/`thought_level` are applied
    /// (and acknowledged by the ACP agent when running a live handshake) BEFORE
    /// the first business `session/prompt` is emitted.
    async fn ensure_startup_calibrated(&self) -> Result<(), BackendError> {
        let mut gate = self.calibration_gate.lock().await;
        self.calibrate_locked(&mut gate).await
    }

    async fn calibrate_locked(&self, gate: &mut CalibrationState) -> Result<(), BackendError> {
        self.calibrate_locked_with_forced(gate, None, None, None)
            .await
            .map_err(Into::into)
    }

    async fn calibrate_locked_with_forced(
        &self,
        gate: &mut CalibrationState,
        force_mode: Option<String>,
        force_model: Option<String>,
        force_effort: Option<(String, String)>,
    ) -> SetResponse {
        let desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let model_drifted = self.wake.dialect.antigravity
            && desired.model.is_some()
            && self.discovered.lock().unwrap_or_else(|e| e.into_inner()).current_model != desired.model;
        if gate.is_calibrated_for(desired.config_seq)
            && force_mode.is_none()
            && force_model.is_none()
            && force_effort.is_none()
            && !model_drifted
        {
            return Ok(());
        }
        let await_acks = gate.await_acks;
        let sid = self.bound_session().await?;
        let caps = self.capabilities();
        let desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let target_seq = desired.config_seq;
        let (obs_mode, obs_model) = {
            let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
            (disc.current_mode.clone(), disc.current_model.clone())
        };
        let plan = reconcile_plan(
            caps.supported_commands.set_mode,
            desired.mode.as_deref(),
            obs_mode.as_deref(),
            caps.supported_commands.set_model,
            desired.model.as_deref(),
            obs_model.as_deref(),
        );
        // Step 1: Mode (runs first, using `force_mode` unconditionally if requested).
        let mode_to_send = force_mode.or_else(|| {
            if desired.mode_repair_needed {
                return desired.mode.clone().or_else(|| obs_mode.clone());
            }
            plan.iter().find_map(|cmd| match cmd {
                Command::SetMode { mode } => Some(mode.clone()),
                _ => None,
            })
        });
        let pending_mode = if let Some(mode) = mode_to_send {
            let mode_await_ack =
                await_acks || self.wake.dialect.host_full_auto_mode.is_some() || desired.mode_repair_needed;
            Some(self.send_set_mode_rpc(&sid, mode, mode_await_ack).await?)
        } else if desired.mode_repair_needed {
            return Err(
                BackendError::Transport("previous ACP mode is unknown; select a mode before sending".into()).into(),
            );
        } else {
            None
        };
        // Step 2: Model (runs before effort so suffixed models and model-dependent
        // `config_option_update` notifications take effect first, `B16`).
        let model_to_send = force_model.or_else(|| {
            plan.iter().find_map(|cmd| match cmd {
                Command::SetModel { model } => Some(model.clone()),
                _ => None,
            })
        });
        if let Some(model) = model_to_send {
            self.send_set_model_rpc(&sid, model.clone(), await_acks).await?;
            tracing::info!(
                session_id = %self.session_id,
                model = %model,
                "G6/R10: reconciled ACP session model before prompt"
            );
        }
        // Step 3: Effort / thought_level (re-reads `runtime_desired.model` & `obs_effort`
        // AFTER `SetModel` settles, `B16`).
        if let Some((explicit_opt_id, explicit_val)) = force_effort {
            let effective_id = self.resolve_config_option_id(explicit_opt_id).await?;
            self.send_set_config_option_rpc(&sid, effective_id.clone(), explicit_val.clone(), await_acks)
                .await?;
            tracing::info!(
                session_id = %self.session_id,
                option_id = %effective_id,
                effort = %explicit_val,
                "G6/R10: reconciled explicit ACP session effort before prompt"
            );
        } else {
            let effective_desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let obs_effort = self
                .discovered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current_thought_level
                .clone();
            if let Some(want_effort) = effective_desired.effort.as_deref()
                && should_apply_desired_effort(effective_desired.model.as_deref(), want_effort, obs_effort.as_deref())
            {
                let _ = self
                    .wait_for_config_option_discovery(|disc| {
                        disc.config_options
                            .iter()
                            .any(|id| id == "thought_level" || id == "effort")
                    })
                    .await;
                let target_opt = {
                    let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
                    if disc.config_options.iter().any(|id| id == "thought_level") {
                        Some("thought_level")
                    } else if disc.config_options.iter().any(|id| id == "effort") {
                        Some("effort")
                    } else {
                        None
                    }
                };
                let Some(opt_id) = target_opt else {
                    return Err(BackendError::Transport(format!(
                        "ACP agent did not advertise thought_level or effort config option for requested effort '{want_effort}'"
                    )).into());
                };
                self.send_set_config_option_rpc(&sid, opt_id.to_string(), want_effort.to_string(), await_acks)
                    .await?;
                tracing::info!(
                    session_id = %self.session_id,
                    option_id = %opt_id,
                    effort = %want_effort,
                    "G6/R10: reconciled ACP session effort before prompt"
                );
            }
        }
        for (option_id, value) in desired.config_options {
            let effective_id = self.resolve_config_option_id(option_id).await?;
            self.send_set_config_option_rpc(&sid, effective_id, value, await_acks)
                .await?;
        }
        if let Some(mode) = pending_mode {
            mode.commit()?;
        }
        gate.acked_calibrated_seq = gate.acked_calibrated_seq.max(target_seq);
        Ok(())
    }

    /// G6 compatibility wrapper used by existing unit tests: waits up to ~2s for
    /// `pending_open` to clear, then runs [`Self::ensure_startup_calibrated`] best-effort.
    #[cfg(test)]
    async fn reconcile_startup_config(self: &Arc<Self>) {
        let mut parsed = false;
        for _ in 0..40 {
            if self.pending_open.lock().await.is_none() {
                parsed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        if !parsed {
            return;
        }
        if let Err(e) = self.ensure_startup_calibrated().await {
            tracing::warn!(session_id = %self.session_id, error = %e, "G6 startup reconcile dispatch failed");
        }
    }

    /// Replay the JSON-RPC handshake over the (already-connected) stdin: an
    /// `initialize`, then `session/load` or `session/resume` (Resume) or
    /// `session/new` (Fresh / lost-Resume). Capability discovery rides the
    /// session/new|load|resume RESPONSE (the reader claims it by `pending_open`).
    /// Shared by `open_session` (initial open) and `wake_handle` (idle-wake
    /// re-attach), so the wire shape lives in one place.
    async fn run_handshake(&self, resume_sid: Option<&str>) -> Result<(), BackendError> {
        self.has_dispatched_prompt.store(false, Ordering::SeqCst);
        self.live_rpc.store(true, Ordering::SeqCst);
        self.last_open_error_was_resume.store(false, Ordering::SeqCst);
        *self.open_error.lock().await = None;
        let (has_desired, cur_seq) = {
            let mut desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
            let has = desired.has_any();
            if has {
                desired.config_seq = desired.config_seq.saturating_add(1).max(1);
            }
            (has, desired.config_seq)
        };
        *self.calibration_gate.lock().await = CalibrationState {
            acked_calibrated_seq: if has_desired { 0 } else { cur_seq },
            await_acks: true,
        };
        {
            let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
            disc.stdout_frames.store(0, Ordering::SeqCst);
            disc.bom_prefixed.store(false, Ordering::SeqCst);
        }
        let init_id = self.next_rpc_id();
        // Register the initialize rpc id so the reader claims its RESPONSE and parses
        // `authMethods[]` (the advertised auth capability) into Discovered.
        self.pending_init.lock().await.replace(init_id);
        self.write_handshake_frame(json!({
            "jsonrpc": "2.0", "id": init_id, "method": "initialize",
            "params": initialize_params()
        }))
        .await?;
        let id = self.next_rpc_id();
        self.pending_open.lock().await.replace(id);
        let open_method = match resume_sid {
            Some(sid) => {
                // Do NOT pre-seed `acp_session_id` here. The ACP spec requires the
                // client to wait for the full `session/load` / `session/resume` response
                // before prompting; pre-seeding would let `bound_session()` release the
                // first prompt before the agent has loaded the session.
                *self.pending_resume_sid.lock().await = Some(sid.to_string());
                *self.acp_session_id.lock().await = None;
                let resume_method = if self.wake.dialect.use_session_resume {
                    "session/resume"
                } else {
                    "session/load"
                };
                self.write_handshake_frame(json!({
                    "jsonrpc": "2.0", "id": id, "method": resume_method,
                    "params": load_session_params(sid, &self.wake.config)
                }))
                .await?;
                resume_method
            }
            None => {
                self.write_handshake_frame(json!({
                    "jsonrpc": "2.0", "id": id, "method": "session/new",
                    "params": new_session_params(&self.wake.config)
                }))
                .await?;
                "session/new"
            }
        };
        tracing::info!(
            session_id = %self.session_id,
            proc_epoch = self.proc_epoch.load(Ordering::SeqCst),
            init_id,
            open_id = id,
            open_method,
            "acp handshake requests written"
        );
        Ok(())
    }

    async fn resume_session_anchor(&self) -> Option<String> {
        if let Some(sid) = self.acp_session_id.lock().await.clone() {
            return Some(sid);
        }
        self.reader_state
            .bound_sid_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Wake from Dormant and, if a previous wake handshake failed with a transient
    /// upstream 503 (`open_error.upstream_attempts.is_some()`), tear down or replay
    /// that failed handshake so the next retry attempt starts fresh on the same
    /// bound session anchor instead of re-reading the cached `open_error`.
    async fn ensure_awake_with_mode(&self, startup_mode: Option<&str>) -> Result<(), BackendError> {
        let retryable_handshake_failure = self.pending_open.lock().await.is_none()
            && self
                .open_error
                .lock()
                .await
                .as_ref()
                .is_some_and(|err| err.upstream_attempts.is_some());
        if retryable_handshake_failure {
            if self.wake.spawner.is_some() && self.wake.command.is_some() {
                self.suspend.force_dormant_for_respawn().await?;
            } else if self.stdin.lock().await.is_some() {
                let resume_sid = self.resume_session_anchor().await;
                self.run_handshake(resume_sid.as_deref()).await?;
            }
        }
        self.suspend
            .ensure_awake(aionui_common::now_ms(), || self.wake_handle_with_mode(startup_mode))
            .await
    }

    /// Wake from Dormant: re-spawn the ACP CLI/bridge, re-take its stdio, swap the
    /// fresh stdin into the retained slot, start a new reader on the SAME
    /// event_tx/turn_gen/bindings, and replay the resume handshake against the
    /// bound acp_session_id (the resume anchor that survived the old process).
    /// The controller also uses this path after explicit respawn teardown,
    /// including when replacing a dead idle AGY process.
    #[allow(dead_code)]
    async fn wake_handle(&self) -> Result<ProcHandle, BackendError> {
        self.wake_handle_with_mode(None).await
    }

    async fn wake_handle_with_mode(&self, startup_mode: Option<&str>) -> Result<ProcHandle, BackendError> {
        let (Some(spawner), Some(command)) = (self.wake.spawner.as_ref(), self.wake.command.as_ref()) else {
            return Err(BackendError::Transport(
                "acp wake: no spawner/command (suspension not enabled)".into(),
            ));
        };
        let mut cmd = command.clone();
        let next_epoch = self.proc_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        // Clear any leftover `pending_set` / `pending_set_waiters` from the prior
        // process epoch (`B05`), and keep `full_auto_active = false` until the new
        // process epoch confirms full-auto mode via handshake or `session/set_mode` ACK!
        self.pending_set.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.pending_perm_options
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        for (_, tx) in self
            .pending_set_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
        {
            let _ = tx.send(Err(
                BackendError::Transport("superseded by ACP wake respawn".into()).into()
            ));
        }
        self.full_auto_active.store(false, Ordering::SeqCst);
        self.mode_change_pending.store(false, Ordering::SeqCst);
        // Clear any sticky terminal from the prior process epoch so a post-wake
        // broadcast lag never replays an old process's `Detached` into a live turn.
        *self.last_terminal.lock().unwrap_or_else(|e| e.into_inner()) = None;
        cmd.args.extend(self.wake.config.extra_args.iter().cloned());
        // `🔴 #4` + `B05` + `B06`: synchronize `--dangerously-skip-permissions` on
        // respawn with the current desired mode so a session that left `yolo` respawns gated!
        if let Some(host_mode) = self.wake.dialect.host_full_auto_mode.as_ref() {
            let desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
            let desired_full_auto = startup_mode
                .or(desired.mode.as_deref())
                .is_some_and(|mode| mode.eq_ignore_ascii_case(&host_mode.id));
            cmd.args.retain(|a| a != "--dangerously-skip-permissions");
            if desired_full_auto {
                cmd.args.push("--dangerously-skip-permissions".to_owned());
            }
        }
        self.spawned_with_skip_permissions.store(
            cmd.args.iter().any(|a| a == "--dangerously-skip-permissions"),
            Ordering::SeqCst,
        );
        cmd.env.extend(self.wake.config.spawn_env.iter().cloned());
        if let Some(cwd) = &self.wake.config.cwd {
            cmd.cwd = Some(cwd.clone());
        }
        // `🔴 #13`: clear stale pre-suspend discovered state before `run_handshake`
        // so post-wake calibration compares desired config against the NEW process's
        // `session/resume` response rather than leftover state from the old process.
        {
            let mut disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
            disc.models.clear();
            disc.modes.clear();
            disc.current_model = None;
            disc.current_mode = None;
            disc.current_thought_level = None;
            disc.auth_methods.clear();
            disc.config_options.clear();
        }
        let spawn = async {
            let proc = self
                .suspend
                .spawn_waking(spawner.spawn(cmd, &[], "aionui-session"))
                .await
                .map_err(|error| BackendError::from_spawn("acp resume-spawn failed", error))?;
            Ok::<Arc<dyn AgentIo>, BackendError>(Arc::new(crate::adapter::ManagedProcessIo::new(proc)))
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let io = spawn.await?;
        #[cfg(any(test, feature = "test-support"))]
        let io = if let Some(fake) = &self.wake.test_wake_io {
            Arc::from(fake())
        } else {
            spawn.await?
        };
        // `B08`: register the newly spawned child process IMMEDIATELY after spawn
        // (before any `.await` on stdio/stdin/handshake) so `terminate_checked()` can
        // interrupt and reap it without deadlocking on `SuspendController.slot`.
        self.suspend.register_waking_process(None, io.clone())?;
        let (stdin, stdout) = match io.take_stdio().await {
            Some((stdin, stdout)) => (Some(stdin), Some(stdout)),
            None => (None, None),
        };
        *self.stdin.lock().await = stdin;
        let reader = start_acp_reader(&self.reader_state, next_epoch, stdout, io.clone());
        self.suspend.attach_waking_reader(reader.abort_handle())?;
        let resume_sid = self.resume_session_anchor().await;
        self.run_handshake(resume_sid.as_deref()).await?;
        Ok(ProcHandle::new(reader, io))
    }
}

#[derive(Clone, Copy)]
struct FrameTeardown<'a> {
    suspend: &'a Arc<SuspendController>,
    writer_failed: &'a tokio::sync::Notify,
}

impl FrameTeardown<'_> {
    fn start(self) -> Result<tokio::task::JoinHandle<Result<(), BackendError>>, BackendError> {
        let task = self.suspend.terminate_in_background(false)?;
        self.writer_failed.notify_one();
        Ok(task)
    }
}

/// Shared frame writer (used by the backend + the reader's reverse-RPC responses,
/// both behind the same stdin Mutex so writes never interleave).
///
/// `B08` + `R15`: A single frame-writer task takes ownership of `BoxedStdin` out of
/// `*stdin` (`None`) for the entire write+flush of `line`. It is ONLY placed back into
/// `*stdin` if the complete JSON line and flush succeed within `handshake_budget()`.
/// On timeout, write/flush error, or external future cancellation, `*stdin` stays
/// permanently `None` (sealed), the writer task is aborted (closing the OS pipe), and
/// a background teardown owns the wedged child until exit is confirmed.
async fn write_frame_to(
    stdin: &Arc<Mutex<Option<aionui_process::BoxedStdin>>>,
    reap: Option<FrameTeardown<'_>>,
    frame: Value,
    before_write: impl FnOnce() -> Result<(), BackendError>,
    on_written: impl FnOnce() + Send + 'static,
) -> Result<(), BackendError> {
    let mut line = serde_json::to_vec(&frame).map_err(|e| BackendError::Transport(e.to_string()))?;
    line.push(b'\n');

    struct FrameWriteTaskGuard<'a> {
        guard: tokio::sync::MutexGuard<'a, Option<aionui_process::BoxedStdin>>,
        writer_abort: tokio::task::AbortHandle,
        reap: Option<FrameTeardown<'a>>,
        completed: bool,
        handled_in_fn: bool,
    }
    impl Drop for FrameWriteTaskGuard<'_> {
        fn drop(&mut self) {
            if self.completed {
                return;
            }
            // Abort the writer task so `BoxedStdin` drops immediately and `*self.guard`
            // remains `None` (sealed against any subsequent frame append, `R15`).
            self.writer_abort.abort();
            *self.guard = None;
            if !self.handled_in_fn
                && let Some(reap) = self.reap
            {
                let _ = reap.start();
            }
        }
    }

    let (err, teardown) = {
        let mut guard = stdin.lock().await;
        if guard.is_none() {
            return Err(BackendError::Transport("acp stdin unavailable".into()));
        }
        before_write()?;
        let mut w = guard.take().expect("stdin checked under the write lock");
        let mut write_task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            w.write_all(&line).await?;
            w.flush().await?;
            on_written();
            Ok::<aionui_process::BoxedStdin, std::io::Error>(w)
        });
        let mut task_guard = FrameWriteTaskGuard {
            guard,
            writer_abort: write_task.abort_handle(),
            reap,
            completed: false,
            handled_in_fn: false,
        };
        let budget = super::handshake_budget();
        let err = match tokio::time::timeout(budget, &mut write_task).await {
            Ok(Ok(Ok(returned_stdin))) => {
                *task_guard.guard = Some(returned_stdin);
                task_guard.completed = true;
                return Ok(());
            }
            Ok(Ok(Err(err))) => BackendError::Transport(err.to_string()),
            Ok(Err(err)) => BackendError::Transport(format!("acp stdin frame writer aborted: {err}")),
            Err(_) => BackendError::HandshakeTimeout("acp stdin write timed out (child pipe stalled)".into()),
        };
        // Install an independent owner before any await on the process slot.
        let teardown = reap.map(FrameTeardown::start).transpose();
        task_guard.handled_in_fn = teardown.is_ok();
        (err, teardown)
    };
    let shutdown = match teardown {
        Ok(Some(task)) => task
            .await
            .map_err(|err| BackendError::Transport(format!("ACP teardown task was interrupted: {err}")))
            .and_then(|outcome| outcome),
        Ok(None) => Ok(()),
        Err(err) => Err(err),
    };
    match shutdown {
        Ok(()) => Err(err),
        Err(kill_err) => Err(BackendError::Transport(format!(
            "{err}; additionally failed to confirm poisoned ACP process exit: {kill_err}"
        ))),
    }
}

/// Reader-task context (grouped to avoid a too-many-arguments fn).
struct ReaderCtx {
    antigravity: bool,
    session_id: String,
    proc_epoch: u64,
    current_proc_epoch: Arc<AtomicU64>,
    /// Process epoch whose bound AGY peer exited with no prompt in flight.
    idle_exit_epoch: Arc<AtomicU64>,
    stdout: Option<aionui_process::BoxedStdout>,
    io: Arc<dyn AgentIo>,
    turn_gen: Arc<AtomicU64>,
    event_tx: broadcast::Sender<SessionEnvelope>,
    acp_session_id: Arc<Mutex<Option<String>>>,
    bound_sid_snapshot: Arc<std::sync::Mutex<Option<String>>>,
    pending_resume_sid: Arc<Mutex<Option<String>>>,
    current_model: Arc<Mutex<Option<String>>>,
    pending_open: Arc<Mutex<Option<u64>>>,
    pending_init: Arc<Mutex<Option<u64>>>,
    pending_prompts: Arc<std::sync::Mutex<PendingPromptsState>>,
    pending_set: PendingSetMap,
    pending_set_waiters: PendingSetWaiters,
    pending_perm_options: PendingPermOptions,
    open_error: OpenErrorSlot,
    last_open_error_was_resume: Arc<std::sync::atomic::AtomicBool>,
    open_notify: Arc<tokio::sync::Notify>,
    discovered: Arc<std::sync::Mutex<Discovered>>,
    stdin: Arc<Mutex<Option<aionui_process::BoxedStdin>>>,
    turn_in_flight: Arc<std::sync::atomic::AtomicBool>,
    terminal_seq: Arc<AtomicU64>,
    last_terminal: Arc<std::sync::Mutex<Option<StickyTerminal>>>,
    suspend_slot: Arc<std::sync::OnceLock<std::sync::Weak<SuspendController>>>,
    writer_failed: Arc<tokio::sync::Notify>,
}

/// The process-independent share of `ReaderCtx`: everything cloned into the
/// open-time reader AND every post-wake reader (the per-process `stdout`/`io` are
/// supplied per spawn). The acp_session_id binding survives a suspend, so a wake
/// re-attaches via `session/load` or `session/resume`.
#[derive(Clone)]
struct AcpReaderState {
    antigravity: bool,
    session_id: String,
    current_proc_epoch: Arc<AtomicU64>,
    /// Process epoch whose bound AGY peer exited with no prompt in flight.
    idle_exit_epoch: Arc<AtomicU64>,
    turn_gen: Arc<AtomicU64>,
    event_tx: broadcast::Sender<SessionEnvelope>,
    acp_session_id: Arc<Mutex<Option<String>>>,
    bound_sid_snapshot: Arc<std::sync::Mutex<Option<String>>>,
    pending_resume_sid: Arc<Mutex<Option<String>>>,
    current_model: Arc<Mutex<Option<String>>>,
    pending_open: Arc<Mutex<Option<u64>>>,
    pending_init: Arc<Mutex<Option<u64>>>,
    pending_prompts: Arc<std::sync::Mutex<PendingPromptsState>>,
    pending_set: PendingSetMap,
    pending_set_waiters: PendingSetWaiters,
    pending_perm_options: PendingPermOptions,
    open_error: OpenErrorSlot,
    last_open_error_was_resume: Arc<std::sync::atomic::AtomicBool>,
    open_notify: Arc<tokio::sync::Notify>,
    discovered: Arc<std::sync::Mutex<Discovered>>,
    stdin: Arc<Mutex<Option<aionui_process::BoxedStdin>>>,
    /// F-4 turn-active flag: set on dispatch(Send), cleared by the reader at a turn
    /// terminal (synthesized TurnResult / Detached). The idle timer reads it so a
    /// streaming turn is never suspended mid-flight.
    turn_in_flight: Arc<std::sync::atomic::AtomicBool>,
    terminal_seq: Arc<AtomicU64>,
    last_terminal: Arc<std::sync::Mutex<Option<StickyTerminal>>>,
    suspend_slot: Arc<std::sync::OnceLock<std::sync::Weak<SuspendController>>>,
    writer_failed: Arc<tokio::sync::Notify>,
}

/// Spawn an ACP JSON-RPC reader over `stdout`/`io` using the shared state. Used
/// both at open (`spawn_with_wake`) and on every idle-wake (`wake_handle`).
fn start_acp_reader(
    state: &AcpReaderState,
    proc_epoch: u64,
    stdout: Option<aionui_process::BoxedStdout>,
    io: Arc<dyn AgentIo>,
) -> tokio::task::JoinHandle<()> {
    let state = state.clone();
    tokio::spawn(async move {
        reader_task(ReaderCtx {
            antigravity: state.antigravity,
            session_id: state.session_id,
            proc_epoch,
            current_proc_epoch: state.current_proc_epoch,
            idle_exit_epoch: state.idle_exit_epoch,
            stdout,
            io,
            turn_gen: state.turn_gen,
            event_tx: state.event_tx,
            acp_session_id: state.acp_session_id,
            bound_sid_snapshot: state.bound_sid_snapshot,
            pending_resume_sid: state.pending_resume_sid,
            current_model: state.current_model,
            pending_open: state.pending_open,
            pending_init: state.pending_init,
            pending_prompts: state.pending_prompts,
            pending_set: state.pending_set,
            pending_set_waiters: state.pending_set_waiters,
            pending_perm_options: state.pending_perm_options,
            open_error: state.open_error,
            last_open_error_was_resume: state.last_open_error_was_resume,
            open_notify: state.open_notify,
            discovered: state.discovered,
            stdin: state.stdin,
            turn_in_flight: state.turn_in_flight,
            terminal_seq: state.terminal_seq,
            last_terminal: state.last_terminal,
            suspend_slot: state.suspend_slot,
            writer_failed: state.writer_failed,
        })
        .await;
    })
}

/// What `AcpSessionBackend::wake_handle` needs to re-spawn the ACP CLI/bridge and
/// replay the resume handshake. `inert()` (no spawner) is used for test-built
/// backends, which never suspend, so it is never consulted.
struct AcpWakeRecipe {
    #[cfg(any(test, feature = "test-support"))]
    test_wake_io: Option<TestStartupIo>,
    spawner: Option<Arc<dyn Spawner>>,
    command: Option<aionui_common::CommandSpec>,
    config: SessionConfig,
    dialect: AcpDialectOptions,
}

impl AcpWakeRecipe {
    #[cfg(any(test, feature = "test-support"))]
    fn inert() -> Self {
        Self {
            #[cfg(any(test, feature = "test-support"))]
            test_wake_io: None,
            spawner: None,
            command: None,
            config: SessionConfig::default(),
            dialect: AcpDialectOptions::default(),
        }
    }
}

/// The idle-check cadence for a ttl: poll at ~ttl/4 (bounded 1s..=30s). Only
/// consulted when idle_ttl is Some (else no timer is spawned).
fn idle_check_interval_ms(idle_ttl_ms: Option<i64>) -> u64 {
    match idle_ttl_ms {
        Some(ttl) => ((ttl / 4).clamp(1_000, 30_000)) as u64,
        None => 30_000,
    }
}

/// The long-lived JSON-RPC reader: each line is a `session/update` notification,
/// a `session/request_permission` (or other) reverse-RPC, or a response to one of
/// our requests (`session/new`|`load`|`prompt`|`set_*`). Single ordered consumer
/// of stdout, so deltas always fold before the prompt response (the terminal).
async fn reader_task(ctx: ReaderCtx) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let ReaderCtx {
        antigravity,
        session_id,
        proc_epoch,
        current_proc_epoch,
        idle_exit_epoch,
        stdout,
        io,
        turn_gen,
        event_tx,
        acp_session_id,
        bound_sid_snapshot,
        pending_resume_sid,
        current_model,
        pending_open,
        pending_init,
        pending_prompts,
        pending_set,
        pending_set_waiters,
        pending_perm_options,
        open_error,
        last_open_error_was_resume,
        open_notify,
        discovered,
        stdin,
        turn_in_flight,
        terminal_seq,
        last_terminal,
        suspend_slot,
        writer_failed,
    } = ctx;

    let Some(stdout) = stdout else {
        if pending_open.lock().await.take().is_some() {
            let mut err_slot = open_error.lock().await;
            if err_slot.is_none() {
                *err_slot = Some(HandshakeOpenError {
                    stage: HandshakeStage::Initialize,
                    api_error_status: None,
                    upstream_attempts: None,
                    message: "acp stdout unavailable".into(),
                });
            }
            drop(err_slot);
            open_notify.notify_waiters();
        }
        let drained_waiters: Vec<_> = pending_set_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in drained_waiters {
            let _ = tx.send(Err(BackendError::Transport("acp stdout unavailable".into()).into()));
        }
        emit_with_sticky(
            &event_tx,
            &session_id,
            turn_gen.load(Ordering::SeqCst),
            // Startup double-take guard: stdio was never available, so there is
            // no meaningful stderr to attribute — G2 summary stays None.
            SessionEvent::Detached {
                exit: None,
                redacted_summary: None,
            },
            &terminal_seq,
            &last_terminal,
        );
        return;
    };

    let mut lines = BufReader::new(stdout).lines();
    let mut reverse_write_failed = false;
    let mut writer_owns_teardown = false;
    loop {
        let next_line = tokio::select! {
            biased;
            _ = writer_failed.notified() => {
                writer_owns_teardown = true;
                break;
            }
            line = lines.next_line() => line,
        };
        match next_line {
            Ok(Some(line)) => {
                if current_proc_epoch.load(Ordering::SeqCst) != proc_epoch {
                    break;
                }
                let has_bom = line.starts_with('\u{feff}');
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                {
                    let disc = discovered.lock().unwrap_or_else(|e| e.into_inner());
                    disc.stdout_frames.fetch_add(1, Ordering::SeqCst);
                    if has_bom {
                        disc.bom_prefixed.store(true, Ordering::SeqCst);
                    }
                }
                let Ok(frame): Result<Value, _> = serde_json::from_str(line) else {
                    emit(
                        &event_tx,
                        &session_id,
                        turn_gen.load(Ordering::SeqCst),
                        SessionEvent::AdapterSpecific {
                            tag: "acp_unparseable".into(),
                            payload: json!({ "raw": line }),
                        },
                    );
                    continue;
                };

                let method = frame.get("method").and_then(Value::as_str);
                let has_id = frame.get("id").is_some();
                match (method, has_id) {
                    // reverse-RPC (server-initiated request): permission → surface;
                    // everything else → -32601 unblock (A2/A3).
                    (Some(m), true) => {
                        let auto_approve = discovered
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .full_auto_active
                            .load(Ordering::SeqCst);
                        if handle_reverse_rpc(
                            m,
                            &frame,
                            &session_id,
                            &turn_gen,
                            &event_tx,
                            &stdin,
                            &pending_perm_options,
                            auto_approve,
                        )
                        .await
                        .is_err()
                        {
                            reverse_write_failed = true;
                            break;
                        }
                    }
                    // notification (`session/update` + others) → SessionEvent(s).
                    (Some(m), false) => {
                        let cur = turn_gen.load(Ordering::SeqCst);
                        let params = frame.get("params").unwrap_or(&Value::Null);
                        if m == "session/update" {
                            let replaying = pending_resume_sid.lock().await.is_some();
                            // Once the root `sessionId` is bound and the open/resume handshake
                            // window has closed, defensively ignore `session/update` notifications
                            // carrying an explicit foreign `sessionId`. Verified against live `agy
                            // 1.5.18 acp` (`agy-acp-subagent-perm-sample.jsonl`): bridged subagent
                            // tool frames (`<child_uuid>:call_<id>`) and `session/request_permission`
                            // carry the root `sessionId` and pass through untouched, as do
                            // `sessionId`-less updates and handshake/replay updates.
                            let open_settled = pending_open.lock().await.is_none();
                            if !replaying
                                && open_settled
                                && let Some(frame_sid) = params.get("sessionId").and_then(Value::as_str)
                            {
                                let is_foreign = bound_sid_snapshot
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .as_deref()
                                    .is_some_and(|bound_sid| frame_sid != bound_sid);
                                if is_foreign {
                                    tracing::debug!(
                                        session_id = %session_id,
                                        foreign_session_id = %frame_sid,
                                        "ignoring ACP session/update for foreign sessionId"
                                    );
                                    continue;
                                }
                            }
                            let is_cfg_update = params
                                .get("update")
                                .and_then(|u| u.get("sessionUpdate"))
                                .and_then(Value::as_str)
                                == Some("config_option_update");
                            let events = map_update(params, &current_model, &discovered, !antigravity).await;
                            if is_cfg_update {
                                // Wake `wait_for_config_option_discovery` (`B16`) immediately
                                // when `thought_level` / `effort` arrives via notification.
                                open_notify.notify_waiters();
                            }
                            if !replaying {
                                for ev in events {
                                    emit(&event_tx, &session_id, cur, ev);
                                }
                            }
                        }
                        // Other notifications are FSM-orthogonal / unknown → opaque.
                    }
                    // response to one of OUR requests (id + result/error, no method).
                    _ => {
                        let rid = frame.get("id").and_then(Value::as_u64);
                        let Some(rid) = rid else { continue };

                        // initialize response → parse advertised authMethods[] into
                        // Discovered (capabilities() merges → auth_methods + answer_auth).
                        let is_init = *pending_init.lock().await == Some(rid);
                        if is_init {
                            *pending_init.lock().await = None;
                            if let Some(result) = frame.get("result") {
                                handle_initialize_response(result, &discovered);
                                tracing::info!(
                                    session_id = %session_id,
                                    proc_epoch,
                                    rpc_id = rid,
                                    "acp initialize response received"
                                );
                            } else if frame.get("error").is_some() {
                                *pending_resume_sid.lock().await = None;
                                last_open_error_was_resume.store(false, Ordering::SeqCst);
                                let (status, msg, upstream_attempts) = emit_connect_error(
                                    &frame,
                                    &io,
                                    &event_tx,
                                    &session_id,
                                    &turn_gen,
                                    false,
                                    antigravity,
                                    &terminal_seq,
                                    &last_terminal,
                                )
                                .await;
                                *open_error.lock().await = Some(HandshakeOpenError {
                                    stage: HandshakeStage::Initialize,
                                    api_error_status: status,
                                    upstream_attempts,
                                    message: msg,
                                });
                                *pending_open.lock().await = None;
                                open_notify.notify_waiters();
                            }
                            continue;
                        }

                        // session/new|load|resume response → bind ACP sid + discovery + BackendBound.
                        let is_open = *pending_open.lock().await == Some(rid);
                        if is_open {
                            if let Some(result) = frame.get("result") {
                                last_open_error_was_resume.store(false, Ordering::SeqCst);
                                handle_open_response(
                                    result,
                                    &session_id,
                                    &turn_gen,
                                    &event_tx,
                                    &acp_session_id,
                                    &bound_sid_snapshot,
                                    &pending_resume_sid,
                                    &discovered,
                                )
                                .await;
                            } else if frame.get("error").is_some() {
                                let was_resume = pending_resume_sid.lock().await.take().is_some();
                                let resume_failed = was_resume
                                    && bound_sid_snapshot.lock().unwrap_or_else(|e| e.into_inner()).is_none();
                                last_open_error_was_resume.store(resume_failed, Ordering::SeqCst);
                                let (status, msg, upstream_attempts) = emit_connect_error(
                                    &frame,
                                    &io,
                                    &event_tx,
                                    &session_id,
                                    &turn_gen,
                                    resume_failed,
                                    antigravity,
                                    &terminal_seq,
                                    &last_terminal,
                                )
                                .await;
                                *open_error.lock().await = Some(HandshakeOpenError {
                                    stage: if was_resume {
                                        HandshakeStage::SessionResume
                                    } else {
                                        HandshakeStage::SessionNew
                                    },
                                    api_error_status: status,
                                    upstream_attempts,
                                    message: msg,
                                });
                            }
                            // G6: clear `pending_open` ONLY AFTER discovery is filled (or the
                            // error is recorded), so startup calibration observes the parsed
                            // `current_mode/model`, never a half-filled race.
                            *pending_open.lock().await = None;
                            open_notify.notify_waiters();
                            continue;
                        }

                        // session/set_mode | session/set_model | session/set_config_option response (`B05`).
                        let set_key = (proc_epoch, rid);
                        let claimed_set = pending_set.lock().unwrap_or_else(|e| e.into_inner()).remove(&set_key);
                        if let Some(entry) = claimed_set {
                            let (kind, value) = entry.label.split_once('\u{2192}').unwrap_or(("", ""));
                            let waiter = pending_set_waiters
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&set_key);
                            if antigravity && frame.get("error").is_none() && frame.get("result").is_none() {
                                if let Some(tx) = waiter {
                                    let _ = tx.send(Err(BackendError::Transport(
                                        "Antigravity returned no configuration acknowledgement".into(),
                                    )
                                    .into()));
                                }
                                continue;
                            }
                            let rejection = frame.get("error").map(|err| {
                                err.get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("set rejected")
                                    .to_owned()
                            });
                            if entry.mode_waits_for_caller {
                                // Deliver the ACK. Only the still-running caller
                                // can commit a host approval-mode change.
                                if let Some(tx) = waiter {
                                    let _ = tx.send(rejection.map_or(Ok(()), |msg| Err(SetRpcFailure::Rejected(msg))));
                                }
                                continue;
                            }
                            if let Some(message) = rejection {
                                if antigravity && let Some(error) = frame.get("error") {
                                    let error_detail = error.get("data").map(Value::to_string).unwrap_or_default();
                                    if kind == "model"
                                        && (error["code"].as_i64() == Some(-32602)
                                            || super::antigravity::attempt::is_model_rejection(&message)
                                            || super::antigravity::attempt::is_model_rejection(&error_detail))
                                    {
                                        if let Some(tx) = waiter {
                                            let message =
                                                super::antigravity::attempt::model_rejected_detail(value, &message);
                                            let _ = tx.send(Err(SetRpcFailure::ModelRejected(message)));
                                        }
                                        continue;
                                    }
                                    let attempt = super::antigravity::attempt::rpc_failure(error);
                                    if attempt.transient_503 {
                                        if let Some(tx) = waiter {
                                            let _ = tx.send(Err(BackendError::UpstreamUnavailable {
                                                message,
                                                inner_attempts: attempt.inner_attempts,
                                            }
                                            .into()));
                                        }
                                        continue;
                                    }
                                }
                                emit(
                                    &event_tx,
                                    &session_id,
                                    turn_gen.load(Ordering::SeqCst),
                                    SessionEvent::Notice {
                                        level: crate::event::NoticeLevel::Warning,
                                        message: format!("{} failed: {message}", entry.label),
                                        localized: None,
                                        supersedes_key: None,
                                    },
                                );
                                if let Some(tx) = waiter {
                                    let _ = tx.send(Err(SetRpcFailure::Rejected(message)));
                                }
                                continue;
                            }
                            let mut disc = discovered.lock().unwrap_or_else(|e| e.into_inner());
                            let value = value.to_owned();
                            let config_changed = match kind {
                                "mode"
                                    if entry.mode_seq.is_none_or(|seq| {
                                        disc.runtime_desired.lock().unwrap_or_else(|e| e.into_inner()).mode_seq == seq
                                    }) =>
                                {
                                    disc.current_mode = Some(value.clone());
                                    Some(SessionEvent::ConfigChanged {
                                        mode: Some(value),
                                        model: None,
                                    })
                                }
                                "model" => {
                                    disc.current_model = Some(value.clone());
                                    disc.last_observed_model = Some(value.clone());
                                    Some(SessionEvent::ConfigChanged {
                                        mode: None,
                                        model: Some(value),
                                    })
                                }
                                "config:thought_level" | "config:effort" | "config:reasoning_effort" => {
                                    disc.current_thought_level = Some(value);
                                    None
                                }
                                _ => None,
                            };
                            if let Some(event) = config_changed {
                                emit(&event_tx, &session_id, turn_gen.load(Ordering::SeqCst), event);
                            }
                            if let Some(tx) = waiter {
                                let _ = tx.send(Ok(()));
                            }
                            continue;
                        }

                        // A response may arrive while a Steer still waits for
                        // stdin. Only a wire-committed Steer supersedes this result.
                        let has_prompt = pending_prompts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .requests
                            .contains_key(&rid);
                        if !has_prompt {
                            continue;
                        }
                        let is_error = frame.get("error").is_some();
                        let stderr_tail = if is_error {
                            Some(io.peek_stderr(crate::adapter::STDERR_PEEK_LINES).await)
                        } else {
                            None
                        };
                        let mut state = pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(prompt) = state.requests.remove(&rid) {
                            let epoch = prompt.turn_gen;
                            if let Some(usage) = parse_acp_result_usage(&frame) {
                                emit(&event_tx, &session_id, epoch, usage);
                            }
                            let terminal = synth_turn_result(&frame, epoch, stderr_tail.as_deref(), antigravity);
                            if is_error {
                                state
                                    .requests
                                    .retain(|_, other| other.turn_gen != epoch || other.wire_committed);
                            }
                            if state.requests.values().any(|other| other.turn_gen == epoch) {
                                if !is_error
                                    && !state
                                        .requests
                                        .values()
                                        .any(|other| other.turn_gen == epoch && other.wire_committed)
                                {
                                    state.deferred_terminal = Some((epoch, terminal));
                                }
                                continue;
                            }
                            state.deferred_terminal = None;
                            turn_in_flight.store(false, Ordering::SeqCst);
                            pending_perm_options.lock().unwrap_or_else(|e| e.into_inner()).clear();
                            emit_with_sticky(&event_tx, &session_id, epoch, terminal, &terminal_seq, &last_terminal);
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }

    // Ignore the retired reader if the process epoch has already changed.
    if proc_epoch != current_proc_epoch.load(Ordering::SeqCst) {
        return;
    }
    let pipe_write_failed = writer_owns_teardown || reverse_write_failed;
    // Sample before the exit handler clears pending prompts and the in-flight bit.
    let agy_exited_while_idle = antigravity && !pipe_write_failed && {
        let prompts = pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
        prompts.is_empty() && !turn_in_flight.load(Ordering::SeqCst)
    };
    let mut teardown = None;
    let mut pending_epoch = if pipe_write_failed {
        let mut state = pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
        let epoch = state.requests.values().map(|p| p.turn_gen).max();
        if reverse_write_failed
            && !writer_owns_teardown
            && let Some(controller) = suspend_slot.get().and_then(std::sync::Weak::upgrade)
        {
            // This reader must stay alive to publish the terminal and Detached.
            teardown = Some(controller.terminate_in_background(false));
        }
        state.clear();
        turn_in_flight.store(false, Ordering::SeqCst);
        epoch
    } else {
        turn_in_flight.store(false, Ordering::SeqCst);
        None
    };
    if pipe_write_failed {
        if let Ok(mut writer) = stdin.try_lock() {
            *writer = None;
        }
        pending_perm_options.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    // Backend session gone (process exited / stdout EOF): signal the live binding
    // is dead (the threadId/sid stays the resume anchor; conversation persisted it).
    let was_bound = acp_session_id.lock().await.is_some();
    if was_bound {
        emit(
            &event_tx,
            &session_id,
            turn_gen.load(Ordering::SeqCst),
            SessionEvent::BackendBound {
                backend_session_id: None,
            },
        );
    }
    let exit = if let Some(started) = teardown {
        let outcome = match started {
            Ok(task) => task
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string())),
            Err(error) => Err(error.to_string()),
        };
        if let Err(error) = outcome {
            tracing::warn!(%session_id, %error, "ACP transport teardown unconfirmed");
        }
        // The confirmation above owns the process wait. An unsuccessful
        // confirmation must not delay the terminal indefinitely.
        io.wait_for_exit().now_or_never().flatten()
    } else if writer_owns_teardown {
        io.wait_for_exit().now_or_never().flatten()
    } else {
        let exit = io.wait_for_exit().await;
        if proc_epoch != current_proc_epoch.load(Ordering::SeqCst) {
            return;
        }
        pending_epoch = {
            let mut state = pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
            let epoch = state.requests.values().map(|p| p.turn_gen).max();
            state.clear();
            turn_in_flight.store(false, Ordering::SeqCst);
            epoch
        };
        pending_perm_options.lock().unwrap_or_else(|e| e.into_inner()).clear();
        exit
    };
    // G2: redact the stderr tail at the backend boundary so a crash carries a
    // user-facing reason (allowlisted, ≤240 chars) without leaking raw stderr.
    let redacted_summary = crate::adapter::redact_exit_stderr(io.as_ref()).await;
    if let Some(epoch) = pending_epoch {
        emit_with_sticky(
            &event_tx,
            &session_id,
            epoch,
            SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                result_text: redacted_summary.clone().unwrap_or_default(),
                epoch,
                outcome: TurnOutcome::Disconnected { exit },
            },
            &terminal_seq,
            &last_terminal,
        );
    }
    let interrupted_open = pending_open.lock().await.take().is_some();
    if interrupted_open {
        let mut err_slot = open_error.lock().await;
        if err_slot.is_none() {
            *err_slot = Some(HandshakeOpenError {
                stage: HandshakeStage::Initialize,
                api_error_status: None,
                upstream_attempts: None,
                message: redacted_summary
                    .clone()
                    .unwrap_or_else(|| "ACP process exited before completing session handshake".into()),
            });
        }
        drop(err_slot);
        open_notify.notify_waiters();
    }
    let drained_waiters: Vec<_> = pending_set_waiters
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
        .collect();
    for (_, tx) in drained_waiters {
        let _ = tx.send(Err(BackendError::Transport(
            "ACP process exited before set response".into(),
        )
        .into()));
    }
    let detached_turn = turn_gen.load(Ordering::SeqCst);
    if agy_exited_while_idle
        && was_bound
        && !interrupted_open
        && pending_epoch.is_none()
        && exit.is_some()
        && proc_epoch == current_proc_epoch.load(Ordering::SeqCst)
    {
        idle_exit_epoch.store(proc_epoch, Ordering::SeqCst);
    }
    emit_with_sticky(
        &event_tx,
        &session_id,
        detached_turn,
        SessionEvent::Detached { exit, redacted_summary },
        &terminal_seq,
        &last_terminal,
    );
}

fn emit_with_sticky(
    tx: &broadcast::Sender<SessionEnvelope>,
    session_id: &str,
    turn_gen: u64,
    event: SessionEvent,
    terminal_seq: &AtomicU64,
    last_terminal: &std::sync::Mutex<Option<StickyTerminal>>,
) {
    let is_terminal = matches!(event, SessionEvent::TurnResult { .. } | SessionEvent::Detached { .. });
    let env = SessionEnvelope {
        session_id: session_id.to_string(),
        turn_gen,
        event,
    };
    if is_terminal {
        let mut guard = last_terminal.lock().unwrap_or_else(|e| e.into_inner());
        let seq = terminal_seq.fetch_add(1, Ordering::SeqCst) + 1;
        *guard = Some(StickyTerminal {
            seq,
            envelope: env.clone(),
        });
    }
    let _ = tx.send(env);
}

fn emit(tx: &broadcast::Sender<SessionEnvelope>, session_id: &str, turn_gen: u64, event: SessionEvent) {
    let _ = tx.send(SessionEnvelope {
        session_id: session_id.to_string(),
        turn_gen,
        event,
    });
}

/// 9a-ACP: synthesize + emit the terminal for a connect-time handshake ERROR
/// (`initialize` / `session/new` / `session/load` / `session/resume` returning a
/// JSON-RPC `error` instead of a `result`). Returns `(api_error_status, message)`
/// so `bound_session_within` can surface the exact cause immediately instead of
/// hanging on `HandshakeTimeout`.
#[allow(clippy::too_many_arguments)]
async fn emit_connect_error(
    frame: &Value,
    io: &Arc<dyn AgentIo>,
    event_tx: &broadcast::Sender<SessionEnvelope>,
    session_id: &str,
    turn_gen: &Arc<AtomicU64>,
    resume_failed: bool,
    antigravity: bool,
    terminal_seq: &AtomicU64,
    last_terminal: &std::sync::Mutex<Option<StickyTerminal>>,
) -> (Option<u16>, String, Option<aionui_api_types::InnerAttemptCount>) {
    let stderr_tail = io.peek_stderr(crate::adapter::STDERR_PEEK_LINES).await;
    let cur = turn_gen.load(Ordering::SeqCst);
    let mut ev = synth_turn_result(frame, cur, Some(stderr_tail.as_str()), antigravity);
    if resume_failed
        && let SessionEvent::TurnResult {
            outcome,
            api_error_status,
            ..
        } = &mut ev
        && (!antigravity || *api_error_status != Some(503))
    {
        *outcome = TurnOutcome::ResumeFailed;
    }
    let summary = match &ev {
        SessionEvent::TurnResult {
            api_error_status,
            result_text,
            outcome,
            ..
        } => {
            let upstream_attempts = match outcome {
                TurnOutcome::CountedFailure { inner_attempts } if *api_error_status == Some(503) => {
                    Some(*inner_attempts)
                }
                _ => None,
            };
            (*api_error_status, result_text.clone(), upstream_attempts)
        }
        _ => (None, "ACP handshake failed".into(), None),
    };
    emit_with_sticky(event_tx, session_id, cur, ev, terminal_seq, last_terminal);
    summary
}

/// Handle the `initialize` RESPONSE: parse the advertised `authMethods[]` (each
/// `{id, name?, description?}`, ACP `AuthMethod`) into `Discovered.auth_methods`.
/// `capabilities()` merges them → non-empty flips `auth_methods` + the
/// `answer_auth` cap true. hermes advertises `[bedrock, hermes-setup]`; claude
/// ACP advertises none → stays empty (honest, unchanged). Sync-only (no await /
/// no emit): auth methods are a capability fact, not a stream event.
fn handle_initialize_response(result: &Value, discovered: &Arc<std::sync::Mutex<Discovered>>) {
    let methods: Vec<String> = result
        .get("authMethods")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !methods.is_empty() {
        let mut disc = discovered.lock().unwrap_or_else(|e| e.into_inner());
        disc.auth_methods = methods;
    }
}

/// Handle the `session/new` | `session/load` | `session/resume` RESPONSE: bind the
/// ACP session id (→ BackendBound resume anchor) and fill discovered models/modes
/// into the capability snapshot (ACP carries them in this one response, unlike codex).
#[allow(clippy::too_many_arguments)]
async fn handle_open_response(
    result: &Value,
    session_id: &str,
    turn_gen: &Arc<AtomicU64>,
    event_tx: &broadcast::Sender<SessionEnvelope>,
    acp_session_id: &Arc<Mutex<Option<String>>>,
    bound_sid_snapshot: &Arc<std::sync::Mutex<Option<String>>>,
    pending_resume_sid: &Arc<Mutex<Option<String>>>,
    discovered: &Arc<std::sync::Mutex<Discovered>>,
) {
    let cur = turn_gen.load(Ordering::SeqCst);
    let resume_sid = pending_resume_sid.lock().await.take();
    let bound_sid = result
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(resume_sid);
    if let Some(sid) = bound_sid {
        *bound_sid_snapshot.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
        *acp_session_id.lock().await = Some(sid.clone());
        emit(
            event_tx,
            session_id,
            cur,
            SessionEvent::BackendBound {
                backend_session_id: Some(sid),
            },
        );
    }
    let mut disc = discovered.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(models) = result.get("models") {
        let avail = parse_models(models);
        if !avail.is_empty() {
            disc.models = avail;
        }
        if let Some(cur_id) = models.get("currentModelId").and_then(Value::as_str) {
            disc.current_model = Some(cur_id.to_string());
            disc.last_observed_model = Some(cur_id.to_string());
        }
    }
    if let Some(modes) = result.get("modes") {
        let avail = parse_modes(modes);
        if !avail.is_empty() {
            disc.modes = avail;
        }
        if let Some(cur_id) = modes.get("currentModeId").and_then(Value::as_str) {
            disc.current_mode = Some(cur_id.to_string());
        }
    }
    let config_options = result.get("configOptions");
    if disc.models.is_empty()
        && let Some((opts, current)) = config_option_select(config_options, "model")
    {
        disc.models = opts
            .into_iter()
            .map(|(value, name, description)| ModelInfo {
                id: value,
                name,
                description,
                reasoning_efforts: Vec::new(),
            })
            .collect();
        if disc.current_model.is_none() {
            disc.current_model = current;
            if disc.current_model.is_some() {
                disc.last_observed_model = disc.current_model.clone();
            }
        }
    }
    if disc.modes.is_empty()
        && let Some((opts, current)) = config_option_select(config_options, "mode")
    {
        disc.modes = opts
            .into_iter()
            .map(|(value, name, description)| ModeInfo {
                id: value,
                name,
                description,
            })
            .collect();
        if disc.current_mode.is_none() {
            disc.current_mode = current;
        }
    }
    if let Some((_, cur_effort)) =
        config_option_select(config_options, "thought_level").or_else(|| config_option_select(config_options, "effort"))
    {
        disc.current_thought_level = cur_effort;
    }
    // G4: generic config option ids (NOT mode/model — those have dedicated arms),
    // e.g. claude-acp `effort` or agy-acp `thought_level`. Gates Command::SetConfigOption
    // (advertised ⟺ settable).
    let generic = parse_generic_config_option_ids(config_options);
    if !generic.is_empty() {
        disc.config_options = generic;
    }
    disc.current_mode = disc
        .current_mode
        .take()
        .and_then(|mode| disc.normalize_observed_mode(Some(mode)));
}

/// opencode shape: pull the `configOptions[]` item with `id == want` (e.g. "model" /
/// "mode") and return its `(options:[(value,name,description)], currentValue)`. None
/// if absent. The `value` token is what `dispatch(SetModel/SetMode)` sends back
/// (opencode validates against it), so it becomes the `id`. (claude-acp carries
/// model/mode top-level instead, handled before this is reached.)
#[allow(clippy::type_complexity)]
fn config_option_select(
    config_options: Option<&Value>,
    want: &str,
) -> Option<(Vec<(String, String, Option<String>)>, Option<String>)> {
    let arr = config_options.and_then(Value::as_array)?;
    let item = arr.iter().find(|o| o.get("id").and_then(Value::as_str) == Some(want))?;
    let options = item
        .get("options")
        .and_then(Value::as_array)
        .map(|opts| {
            opts.iter()
                .filter_map(|o| {
                    let value = o.get("value").and_then(Value::as_str)?.to_string();
                    let name = o.get("name").and_then(Value::as_str).unwrap_or(&value).to_string();
                    let description = o.get("description").and_then(Value::as_str).map(str::to_string);
                    Some((value, name, description))
                })
                .collect()
        })
        .unwrap_or_default();
    let current = item.get("currentValue").and_then(Value::as_str).map(str::to_string);
    Some((options, current))
}

/// G4: from a `configOptions[]` array (session/new|load response OR a
/// `config_option_update` notification), the ids that are NOT `mode`/`model` — the
/// generic options the dedicated set_mode/set_model arms do not cover. Wire-pinned
/// to the claude-acp 0.33.1 shape (`[{id, category, type, currentValue, options}]`).
fn parse_generic_config_option_ids(config_options: Option<&Value>) -> Vec<String> {
    let Some(arr) = config_options.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|o| o.get("id").and_then(Value::as_str))
        .filter(|id| *id != "mode" && *id != "model")
        .map(str::to_owned)
        .collect()
}

/// ACP `SessionModelState.availableModels[]` → `ModelInfo`. Each
/// `{modelId, name}` (camelCase ACP wire).
fn parse_models(models: &Value) -> Vec<ModelInfo> {
    models
        .get("availableModels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m.get("modelId").and_then(Value::as_str)?;
                    Some(ModelInfo {
                        id: id.to_string(),
                        name: m.get("name").and_then(Value::as_str).unwrap_or(id).to_string(),
                        description: m.get("description").and_then(Value::as_str).map(str::to_string),
                        reasoning_efforts: Vec::new(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// ACP `SessionModeState.availableModes[]` → `ModeInfo`. Each `{id, name}`.
fn parse_modes(modes: &Value) -> Vec<ModeInfo> {
    modes
        .get("availableModes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    Some(ModeInfo {
                        id: id.to_string(),
                        name: m.get("name").and_then(Value::as_str).unwrap_or(id).to_string(),
                        description: m.get("description").and_then(Value::as_str).map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Server-initiated request (reverse-RPC). `session/request_permission` → surface
/// as `Permission{Tool}` (answered by `dispatch(AnswerPermission)` writing the
/// keyed response). Any other reverse method → immediate `-32601` so the channel
/// never deadlocks (A2/A3 — matches the SDK's own auto-reject + the ACP-audit
/// finding that unhandled reverse RPC must be clean-rejected, not dropped).
#[allow(clippy::too_many_arguments)]
async fn handle_reverse_rpc(
    method: &str,
    frame: &Value,
    session_id: &str,
    turn_gen: &Arc<AtomicU64>,
    event_tx: &broadcast::Sender<SessionEnvelope>,
    stdin: &Arc<Mutex<Option<aionui_process::BoxedStdin>>>,
    pending_perm_options: &PendingPermOptions,
    auto_approve_permissions: bool,
) -> Result<(), BackendError> {
    let cur = turn_gen.load(Ordering::SeqCst);
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    match method {
        "session/request_permission" => {
            if auto_approve_permissions {
                // Full-auto sentinel active (e.g. Antigravity `"yolo"`, including a
                // mid-session toggle from `"default"` -> `"yolo"` on a process spawned
                // without `--dangerously-skip-permissions`): pick an offered allow
                // option immediately and answer on the wire without parking the turn.
                let chosen_oid = frame
                    .get("params")
                    .and_then(|p| p.get("options"))
                    .and_then(Value::as_array)
                    .and_then(|opts| {
                        for want in ["allow_always", "allow_once"] {
                            if let Some(oid) = opts.iter().find_map(|o| {
                                let kind = o.get("kind").and_then(Value::as_str).unwrap_or("");
                                (kind == want)
                                    .then(|| o.get("optionId").and_then(Value::as_str))
                                    .flatten()
                            }) {
                                return Some(oid.to_string());
                            }
                        }
                        opts.first()
                            .and_then(|o| o.get("optionId"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                let auto_approved = chosen_oid.is_some();
                let outcome = match chosen_oid {
                    Some(oid) => json!({ "outcome": "selected", "optionId": oid }),
                    None => json!({ "outcome": "cancelled" }),
                };
                write_frame_to(
                    stdin,
                    None,
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } }),
                    || Ok(()),
                    || {},
                )
                .await?;
                if auto_approved {
                    emit(
                        event_tx,
                        session_id,
                        cur,
                        SessionEvent::AdapterSpecific {
                            tag: "acp_permission:auto_approved".into(),
                            payload: Value::Null,
                        },
                    );
                }
                return Ok(());
            }
            // The wire `id` is the request_id the conversation answers. The backend
            // does NOT decide — it parses G3 context (MCP server name + answerable
            // options) into `metadata` so the conversation facade can consult its
            // injected PermissionAuthorizer (team-MCP allowlist auto-approval). A
            // human still decides for everything the authorizer does not auto-approve.
            let metadata = parse_permission_metadata(frame.get("params"));
            let request_id = id.as_str().map(str::to_owned).unwrap_or_else(|| id.to_string());
            // Remember the OFFERED options (real optionId + kind) + wire id + title keyed
            // by request_id so dispatch(AnswerPermission) echoes a REAL optionId + wire id
            // and `pending_permission_requests()` (`GET /confirmations` REST recovery)
            // surfaces unanswered ACP permissions symmetrically with claude/codex.
            let parsed: Vec<(String, String)> = frame
                .get("params")
                .and_then(|p| p.get("options"))
                .and_then(Value::as_array)
                .map(|opts| {
                    opts.iter()
                        .filter_map(|o| {
                            let oid = o.get("optionId").and_then(Value::as_str)?.to_string();
                            let kind = o.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
                            Some((oid, kind))
                        })
                        .collect()
                })
                .unwrap_or_default();
            // Carry the raised toolCall's `title` and `rawInput` so the permission
            // card can show the approver WHAT they are approving (AionUi issue
            // #3779 — a title-less card read as a bare "Permission request" and the
            // user approved blind). Same wire fields `parse_permission_metadata`
            // already reads (`toolCall.title` / `toolCall.rawInput`, ACP
            // session/request_permission params). Display-to-the-approver, not
            // logging — TIO-13 still applies to log output.
            let perm_tool_call = frame.get("params").and_then(|p| p.get("toolCall"));
            let tool_name = perm_tool_call
                .and_then(|tc| tc.get("title"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let input = perm_tool_call.and_then(|tc| tc.get("rawInput")).cloned();
            let tool_name_str = tool_name.clone().unwrap_or_default();
            let questions = (tool_name_str == "AskUserQuestion")
                .then(|| input.as_ref().and_then(|v| v.get("questions")).cloned())
                .flatten();
            pending_perm_options.lock().unwrap_or_else(|e| e.into_inner()).insert(
                request_id.clone(),
                id.clone(),
                parsed,
                tool_name_str,
                questions,
            );
            emit(
                event_tx,
                session_id,
                cur,
                SessionEvent::Permission {
                    request_id,
                    kind: PermissionKind::Tool,
                    metadata,
                    tool_name,
                    input,
                },
            );
        }
        _ => {
            write_reverse_error(stdin, &id, -32601, "method not handled by aionui-session").await?;
            emit(
                event_tx,
                session_id,
                cur,
                SessionEvent::AdapterSpecific {
                    tag: "acp_reverse_rpc".into(),
                    payload: json!({ "method": method, "id": id }),
                },
            );
        }
    }
    Ok(())
}

/// G3: parse the `session/request_permission` params into the NON-authoritative
/// `Permission.metadata` the conversation uses for auto-approval. Extracts the MCP
/// server name (codex-style `toolCall.rawInput.server_name`, else claude-style
/// `mcp__<server>__<tool>` title prefix — ported from the legacy permission_router
/// `extract_mcp_server_name`) and the answerable `options` (optionId + kind), so
/// the conversation can both decide (server allowlist) and pick an allow option
/// without re-reading the wire. Returns `None` when nothing useful is present.
fn parse_permission_metadata(params: Option<&Value>) -> Option<Value> {
    let params = params?;
    let tool_call = params.get("toolCall");
    let server_name = extract_mcp_server_name(tool_call);
    let options: Vec<Value> = params
        .get("options")
        .and_then(Value::as_array)
        .map(|opts| {
            opts.iter()
                .filter_map(|o| {
                    let option_id = o.get("optionId").and_then(Value::as_str)?;
                    Some(json!({
                        "option_id": option_id,
                        "kind": o.get("kind").and_then(Value::as_str).unwrap_or(""),
                        // CT-PERM-OPTIONS: carry the human label so the conversation
                        // can render a clickable option (not just an opaque id).
                        "name": o.get("name").and_then(Value::as_str).unwrap_or(""),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    if server_name.is_none() && options.is_empty() {
        return None;
    }
    let mut meta = serde_json::Map::new();
    if let Some(name) = server_name {
        meta.insert("server_name".into(), Value::String(name));
    }
    if !options.is_empty() {
        meta.insert("options".into(), Value::Array(options));
    }
    Some(Value::Object(meta))
}

/// MCP server name from a `toolCall`: prefer `rawInput.server_name` (codex shape),
/// else the `mcp__<server>__<tool>` title prefix (claude shape). Mirrors the legacy
/// `extract_mcp_server_name` two-source order.
fn extract_mcp_server_name(tool_call: Option<&Value>) -> Option<String> {
    let tool_call = tool_call?;
    let from_raw = tool_call
        .get("rawInput")
        .and_then(|ri| ri.get("server_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if from_raw.is_some() {
        return from_raw;
    }
    let title = tool_call.get("title").and_then(Value::as_str)?;
    let rest = title.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some(server.to_owned())
}

/// Write a JSON-RPC error to unblock an unsupported reverse request.
async fn write_reverse_error(
    stdin: &Arc<Mutex<Option<aionui_process::BoxedStdin>>>,
    id: &Value,
    code: i64,
    message: &str,
) -> Result<(), BackendError> {
    if id.is_null() {
        return Ok(());
    }
    let frame = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
    write_frame_to(stdin, None, frame, || Ok(()), || {}).await
}

/// Map an ACP `session/update` notification `params` → canonical SessionEvent(s).
/// A1 anti-panic: match on the `sessionUpdate` STRING, never deserialize a closed
/// enum. Unknown `sessionUpdate` → `AdapterSpecific`. `update` shapes verified
/// against real hermes/codex-acp wire (camelCase fields).
async fn map_update(
    params: &Value,
    current_model: &Arc<Mutex<Option<String>>>,
    discovered: &Arc<std::sync::Mutex<Discovered>>,
    publish_model_updates: bool,
) -> Vec<SessionEvent> {
    let update = params.get("update").unwrap_or(&Value::Null);
    let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            let text = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            vec![SessionEvent::MessageDelta {
                item_id: "acp:text".into(),
                text: text.to_string(),
            }]
        }
        "agent_thought_chunk" => {
            let text = update
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            vec![SessionEvent::ThoughtDelta {
                item_id: "acp:think".into(),
                text: text.to_string(),
            }]
        }
        "tool_call" | "tool_call_update" => {
            let Some(id) = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
            else {
                return Vec::new();
            };
            let mut events = Vec::new();
            if kind == "tool_call" {
                events.push(SessionEvent::ToolCall {
                    tool_use_id: id.into(),
                    name: update.get("title").and_then(Value::as_str).unwrap_or("tool").into(),
                    subagent: SubagentKind::Inline,
                    input: update.get("rawInput").cloned().unwrap_or(Value::Null),
                    parent_tool_use_id: None,
                });
            }
            // Some adapters finish in the first frame and never send an update.
            match update.get("status").and_then(Value::as_str) {
                Some(status @ ("completed" | "failed")) => events.push(SessionEvent::ToolResult {
                    tool_use_id: id.into(),
                    is_error: status == "failed",
                    content: parse_acp_tool_content(update),
                    parent_tool_use_id: None,
                }),
                Some("pending" | "in_progress") if kind == "tool_call_update" => {
                    events.push(SessionEvent::ToolProgress { tool_use_id: id.into() })
                }
                _ => {}
            }
            events
        }
        "usage_update" => {
            // ACP `UsageUpdate { used, size }` carries authoritative current context
            // occupancy in `used` (verified live on `agy-local.exe 1.5.18`: Turn 1
            // emits `{ used: 0, size: 1048576 }` at start and `{ used: <occupancy>,
            // size: 1048576 }` at end). Richer adapters like claude-agent-acp may
            // send `{ inputTokens, outputTokens, totalTokens, cost }`. Prefer `used`
            // first per ACP `UsageUpdate` semantics, then fall back to `totalTokens`.
            let input = update.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
            let output = update.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
            let total = update
                .get("used")
                .and_then(Value::as_u64)
                .or_else(|| update.get("totalTokens").and_then(Value::as_u64))
                .unwrap_or(input + output);
            let cost_usd = update.get("cost").and_then(|c| c.get("amount")).and_then(Value::as_f64);
            vec![SessionEvent::UsageDelta {
                input_tokens: input,
                output_tokens: output,
                total_tokens: total,
                cost_usd,
                // ACP spells the context window `size` (the UsageUpdate shape the
                // frontend indicator reads back as its denominator).
                context_window: update.get("size").and_then(Value::as_u64).filter(|&s| s > 0),
                breakdown: parse_acp_usage_breakdown(update),
            }]
        }
        "current_mode_update" => {
            // Real ACP SessionUpdate variant (schema 0.12.0 client.rs:103 CurrentModeUpdate{currentModeId}).
            let mode = {
                let mut disc = discovered.lock().unwrap_or_else(|e| e.into_inner());
                disc.observe_mode_update(update.get("currentModeId").and_then(Value::as_str).map(str::to_string))
            };
            mode.into_iter()
                .map(|mode| SessionEvent::ConfigChanged {
                    mode: Some(mode),
                    model: None,
                })
                .collect()
        }
        // NOTE: there is NO `current_model_update` SessionUpdate in ACP. The official
        // schema (agent-client-protocol-schema 0.12.0) defines CurrentModeUpdate but no
        // CurrentModelUpdate — the current model lives in SessionModelState.current_model_id
        // inside the session/new|load|set RESULT (read at open + on set_model), not in a
        // streaming notification. A prior arm parsed `current_model_update` by symmetry
        // with current_mode_update — a guessed frame that does not exist on the wire
        // (contracts README #9). REMOVED. Real mid-session model changes ride
        // `config_option_update` (LIVE-VERIFIED for claude-acp; handled below) → ConfigChanged.
        // If some non-standard agent ever emits a literal `current_model_update`, it falls
        // through to the `_ =>` AdapterSpecific catch-all (lossless, no invented parse).
        "available_commands_update" => {
            // #101: fill the discovered slash-command catalog from
            // `update.availableCommands[{name, description, input?}]` (wire-pinned:
            // hermes + claude-acp). FSM-orthogonal (no SessionEvent) — still returns
            // AdapterSpecific below so the event surface is unchanged. Anti-panic:
            // filter_map over the array, never deserialize a closed enum (A1 doctrine).
            if let Some(cmds) = update.get("availableCommands").and_then(Value::as_array) {
                let parsed: Vec<crate::capability::SlashCommandInfo> = cmds
                    .iter()
                    .filter_map(|c| {
                        let name = c.get("name").and_then(Value::as_str)?.to_string();
                        Some(crate::capability::SlashCommandInfo {
                            name,
                            description: c.get("description").and_then(Value::as_str).map(str::to_string),
                        })
                    })
                    .collect();
                discovered.lock().unwrap_or_else(|e| e.into_inner()).slash_commands = parsed;
            }
            vec![SessionEvent::AdapterSpecific {
                tag: format!("acp_update:{kind}"),
                payload: update.clone(),
            }]
        }
        "config_option_update" => {
            // Refresh the discovered GENERIC config-option ids (so the SetConfigOption
            // gate stays accurate), AND surface a mode/model change as ConfigChanged.
            //
            // LIVE-VERIFIED (`agy 1.5.8 acp` + `claude-agent-acp`): `config_option_update`
            // splits the full model ID into `{id:"model", currentValue:"gemini-3-flash"}` +
            // `{id:"thought_level", currentValue:"low"}` while `models.availableModels`
            // lists `"gemini-3-flash-low"`, and echoes `mode:"accept-edits"` when the
            // host selected `"yolo"`. `Discovered::normalize_observed_*` reconciles both.
            let opts = update.get("configOptions");
            let generic = parse_generic_config_option_ids(opts);
            let current_value = |id: &str| -> Option<String> {
                opts.and_then(Value::as_array)?
                    .iter()
                    .find(|o| o.get("id").and_then(Value::as_str) == Some(id))
                    .and_then(|o| o.get("currentValue").and_then(Value::as_str))
                    .map(str::to_string)
            };
            let thought_level = current_value("thought_level").or_else(|| current_value("effort"));
            let (mode, model) = {
                let mut disc = discovered.lock().unwrap_or_else(|e| e.into_inner());
                if !generic.is_empty() {
                    disc.config_options = generic;
                }
                if thought_level.is_some() {
                    disc.current_thought_level = thought_level.clone();
                }
                let mode = disc.observe_mode_update(current_value("mode"));
                let model = disc.normalize_observed_model(current_value("model"), thought_level.as_deref());
                if model.is_some() {
                    disc.current_model = model.clone();
                    disc.last_observed_model = model.clone();
                }
                (mode, model)
            };
            let model = model.filter(|_| publish_model_updates);
            let mut events = Vec::new();
            if mode.is_some() || model.is_some() {
                if let Some(m) = &model {
                    *current_model.lock().await = Some(m.clone());
                }
                events.push(SessionEvent::ConfigChanged { mode, model });
            }
            // Keep the opaque AdapterSpecific too (carries the full options catalog for
            // any generic-option consumer; the ConfigChanged above is additive).
            events.push(SessionEvent::AdapterSpecific {
                tag: format!("acp_update:{kind}"),
                payload: update.clone(),
            });
            events
        }
        "plan" => {
            // LC-8a: ACP to-do plan snapshot. `update.entries[{content, status,
            // priority?}]` (wire-pinned acp-zed/copilot) → SessionEvent::Plan. ACP is
            // the superset shape; snake_case `in_progress`→InProgress, priority maps.
            // FSM-orthogonal (the reducer no-ops it); a full-replace snapshot.
            let entries: Vec<crate::event::PlanEntry> = update
                .get("entries")
                .and_then(Value::as_array)
                .map(|es| {
                    es.iter()
                        .filter_map(|e| {
                            let content = e.get("content").and_then(Value::as_str)?.to_string();
                            let status = map_plan_status(e.get("status").and_then(Value::as_str).unwrap_or(""));
                            let priority = map_plan_priority(e.get("priority").and_then(Value::as_str));
                            Some(crate::event::PlanEntry {
                                content,
                                status,
                                priority,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            // ACP plan carries no explanation (codex-only field).
            vec![SessionEvent::Plan {
                entries,
                explanation: None,
            }]
        }
        // session_info_update / user chunk / unknown → FSM-orthogonal opaque
        // (never panic on an unknown variant).
        _ => vec![SessionEvent::AdapterSpecific {
            tag: format!("acp_update:{kind}"),
            payload: update.clone(),
        }],
    }
}

/// LC-8a: normalize an ACP/codex plan-step status string → canonical `PlanStatus`
/// (I8). camelCase `inProgress` (codex) AND snake_case `in_progress` (ACP) both map
/// to `InProgress`; unknown → `Pending` (never panic).
pub(crate) fn map_plan_status(s: &str) -> crate::event::PlanStatus {
    use crate::event::PlanStatus;
    match s {
        "inProgress" | "in_progress" => PlanStatus::InProgress,
        "completed" => PlanStatus::Completed,
        _ => PlanStatus::Pending,
    }
}

/// LC-8a: map an ACP plan-step priority string → `PlanPriority` (None when absent /
/// unknown — codex never sets one).
fn map_plan_priority(s: Option<&str>) -> Option<crate::event::PlanPriority> {
    use crate::event::PlanPriority;
    match s {
        Some("high") => Some(PlanPriority::High),
        Some("medium") => Some(PlanPriority::Medium),
        Some("low") => Some(PlanPriority::Low),
        _ => None,
    }
}

fn parse_acp_usage_breakdown(usage: &Value) -> crate::event::UsageBreakdown {
    crate::event::UsageBreakdown {
        cached_read_tokens: usage.get("cachedReadTokens").and_then(Value::as_u64).unwrap_or(0),
        cached_write_tokens: usage.get("cachedWriteTokens").and_then(Value::as_u64).unwrap_or(0),
        thought_tokens: usage.get("thoughtTokens").and_then(Value::as_u64).unwrap_or(0),
    }
}

/// Parse a `session/prompt` RESPONSE's `result.usage` into a metadata-only
/// terminal `UsageDelta` (`cost.amount`, `size`, and per-turn breakdown
/// counters). Returns `None` when no usage metadata is present.
///
/// Per ACP schema (`Usage` vs `UsageUpdate`), `result.usage.totalTokens` is
/// cross-step/cumulative spend rather than current context window occupancy
/// (`UsageUpdate.used`). Therefore terminal `result.usage` ALWAYS emits
/// `total_tokens: 0` so downstream merges `cost`/`breakdown`/`size` without
/// ever writing cumulative totals into window occupancy `used` — even on a
/// result-only turn or after an initial `usage_update { used: 0 }`.
fn parse_acp_result_usage(frame: &Value) -> Option<SessionEvent> {
    let usage = frame.get("result")?.get("usage")?;
    let input = usage.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
    let output = usage.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);
    let breakdown = parse_acp_usage_breakdown(usage);
    let cost_usd = usage.get("cost").and_then(|c| c.get("amount")).and_then(Value::as_f64);
    let context_window = usage.get("size").and_then(Value::as_u64).filter(|&s| s > 0);
    if input == 0 && output == 0 && cost_usd.is_none() && context_window.is_none() && breakdown.is_empty() {
        return None;
    }
    Some(SessionEvent::UsageDelta {
        input_tokens: input,
        output_tokens: output,
        total_tokens: 0,
        cost_usd,
        // ACP spells the context window `size` (see the notification path above).
        context_window,
        breakdown,
    })
}

fn synth_turn_result(frame: &Value, turn_gen: u64, stderr_tail: Option<&str>, antigravity: bool) -> SessionEvent {
    // A JSON-RPC error response (the prompt itself failed) → error terminal.
    if let Some(err) = frame.get("error") {
        let raw = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("ACP prompt failed");
        let message = enrich_acp_error_message(raw, stderr_tail);
        let mut api_error_status = err
            .get("data")
            .and_then(|d| d.get("httpStatusCode"))
            .and_then(Value::as_u64)
            .map(|n| n as u16);
        let outcome = if antigravity {
            let err_data = err.get("data").map(Value::to_string).unwrap_or_default();
            if super::antigravity::attempt::is_model_rejection(&message)
                || super::antigravity::attempt::is_model_rejection(&err_data)
            {
                api_error_status = None;
                TurnOutcome::ModelRejected
            } else {
                let attempt = super::antigravity::attempt::rpc_failure(err);
                api_error_status = if attempt.transient_503 {
                    Some(503)
                } else {
                    api_error_status.filter(|code| *code != 503)
                };
                TurnOutcome::CountedFailure {
                    inner_attempts: attempt.inner_attempts,
                }
            }
        } else {
            TurnOutcome::Failed
        };
        return SessionEvent::TurnResult {
            is_error: true,
            api_error_status,
            result_text: message,
            epoch: turn_gen,
            outcome,
        };
    }
    // A normal response carries `result.stopReason`.
    let stop = frame
        .get("result")
        .and_then(|r| r.get("stopReason"))
        .and_then(Value::as_str)
        .unwrap_or("end_turn");
    let outcome = map_stop_reason(stop);
    SessionEvent::TurnResult {
        is_error: false,
        api_error_status: None,
        result_text: String::new(),
        epoch: turn_gen,
        outcome,
    }
}

/// G1-B/C: turn a raw ACP JSON-RPC error message into a user-facing one.
fn enrich_acp_error_message(raw: &str, stderr_tail: Option<&str>) -> String {
    if !is_generic_error_message(raw) {
        return raw.to_string();
    }
    if let Some(tail) = stderr_tail
        && let Some(cause) = aionui_common::error_extract::extract_error_message(tail)
    {
        return format!("{raw} ({cause})");
    }
    raw.to_string()
}

fn is_generic_error_message(msg: &str) -> bool {
    let m = msg.trim().to_lowercase();
    m.is_empty()
        || m == "acp prompt failed"
        || m.contains("internal error")
        || m.contains("internal server error")
        || m == "internal"
        || m == "unknown"
        || m == "failed"
        || m == "unknown error"
}

fn explicit_effort_suffix(model_id: &str) -> Option<&str> {
    for suffix in ["xhigh", "medium", "high", "low", "max"] {
        if let Some(prefix) = model_id.strip_suffix(suffix)
            && prefix.ends_with('-')
        {
            return Some(suffix);
        }
    }
    None
}

fn should_apply_desired_effort(
    desired_model: Option<&str>,
    desired_effort: &str,
    observed_effort: Option<&str>,
) -> bool {
    if desired_effort.is_empty() {
        return false;
    }
    if desired_model.and_then(explicit_effort_suffix).is_some() {
        // Suffixed model IDs (`gemini-3-flash-high`) already encode their explicit effort tier.
        return false;
    }
    observed_effort != Some(desired_effort)
}

/// G6 (functional core): decide which SetMode/SetModel commands re-align a freshly
/// opened/resumed ACP session's OBSERVED mode/model to the DESIRED values.
fn reconcile_plan(
    modes_supported: bool,
    desired_mode: Option<&str>,
    observed_mode: Option<&str>,
    models_supported: bool,
    desired_model: Option<&str>,
    observed_model: Option<&str>,
) -> Vec<Command> {
    let mut out = Vec::new();
    if modes_supported
        && let Some(want) = desired_mode
        && observed_mode != Some(want)
    {
        out.push(Command::SetMode { mode: want.to_string() });
    }
    if models_supported
        && let Some(want) = desired_model
        && observed_model != Some(want)
    {
        out.push(Command::SetModel {
            model: want.to_string(),
        });
    }
    out
}

/// Map an ACP `stopReason` (snake_case wire) → `TurnOutcome`.
fn map_stop_reason(stop: &str) -> TurnOutcome {
    match stop {
        "end_turn" => TurnOutcome::Completed {
            stop_reason: StopReason::EndTurn,
        },
        "max_tokens" => TurnOutcome::Completed {
            stop_reason: StopReason::Truncated(TruncationKind::MaxTokens),
        },
        "max_turn_requests" => TurnOutcome::Completed {
            stop_reason: StopReason::Truncated(TruncationKind::MaxTurns),
        },
        "refusal" => TurnOutcome::Completed {
            stop_reason: StopReason::Refused { category: None },
        },
        "cancelled" => TurnOutcome::Cancelled {
            reason: crate::event::CancelReason::UserCancel,
        },
        // Unknown future stopReason → treat as a clean end (never panic).
        _ => TurnOutcome::Completed {
            stop_reason: StopReason::EndTurn,
        },
    }
}

/// Map our multimodal `ContentBlock`s → ACP `session/prompt.prompt` content
/// blocks (camelCase wire). Text + image (advertised); others dropped (UI gated
/// by prompt_blocks).
fn build_prompt_blocks(content: &[ContentBlock]) -> Vec<Value> {
    content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(json!({ "type": "text", "text": t })),
            ContentBlock::Image { data, media_type } => {
                use base64::Engine;
                let b64 = base64::engine::general_purpose::STANDARD.encode(data);
                Some(json!({ "type": "image", "mimeType": media_type, "data": b64 }))
            }
            ContentBlock::ResourceLink { uri, mime_type } => Some(json!({
                "type": "resource_link", "uri": uri, "mimeType": mime_type
            })),
            _ => None,
        })
        .collect()
}

/// 009 R8: extract a completed ACP `tool_call_update`'s OUTPUT into the
/// backend-neutral `ToolResultContent` Vec.
fn parse_acp_tool_content(update: &Value) -> Vec<crate::event::ToolResultContent> {
    use crate::event::ToolResultContent;
    let mut out = Vec::new();
    if let Some(items) = update.get("content").and_then(Value::as_array) {
        for it in items {
            match it.get("type").and_then(Value::as_str) {
                Some("content") => {
                    let inner = it.get("content");
                    match inner.and_then(|c| c.get("type")).and_then(Value::as_str) {
                        Some("text") | None => {
                            if let Some(text) = inner.and_then(|c| c.get("text")).and_then(Value::as_str) {
                                out.push(ToolResultContent::Text(text.to_string()));
                            }
                        }
                        Some("image") => {
                            use base64::Engine as _;
                            let media_type = inner
                                .and_then(|c| c.get("mimeType"))
                                .and_then(Value::as_str)
                                .unwrap_or("image/png")
                                .to_string();
                            if let Some(bytes) = inner
                                .and_then(|c| c.get("data"))
                                .and_then(Value::as_str)
                                .and_then(|d| base64::engine::general_purpose::STANDARD.decode(d).ok())
                            {
                                out.push(ToolResultContent::Image {
                                    media_type,
                                    data: bytes,
                                });
                            }
                        }
                        _ => {}
                    }
                }
                Some("diff") => {
                    if let Some(path) = it.get("path").and_then(Value::as_str) {
                        let pick = |a: &str, b: &str| {
                            it.get(a)
                                .or_else(|| it.get(b))
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        };
                        out.push(ToolResultContent::FilePath {
                            path: path.to_string(),
                            mime: None,
                            old_text: pick("oldText", "old_text"),
                            new_text: pick("newText", "new_text"),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(locs) = update.get("locations").and_then(Value::as_array) {
        for loc in locs {
            if let Some(path) = loc.get("path").and_then(Value::as_str) {
                let dup = out
                    .iter()
                    .any(|c| matches!(c, ToolResultContent::FilePath { path: p, .. } if p == path));
                if !dup {
                    out.push(ToolResultContent::FilePath {
                        path: path.to_string(),
                        mime: None,
                        old_text: None,
                        new_text: None,
                    });
                }
            }
        }
    }
    out
}

struct SteerDispatchGuard<'a> {
    backend: &'a AcpSessionBackend,
    id: u64,
    consumed_preamble: Option<String>,
}

impl Drop for SteerDispatchGuard<'_> {
    fn drop(&mut self) {
        let b = self.backend;
        let mut state = b.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
        let Some(prompt) = state.remove_uncommitted(self.id) else {
            return;
        };
        if !state.requests.values().any(|other| other.turn_gen == prompt.turn_gen) {
            b.turn_in_flight.store(false, Ordering::SeqCst);
            b.pending_perm_options.lock().unwrap_or_else(|e| e.into_inner()).clear();
            if let Some((epoch, terminal)) = state.deferred_terminal.take() {
                emit_with_sticky(
                    &b.event_tx,
                    &b.session_id,
                    epoch,
                    terminal,
                    &b.terminal_seq,
                    &b.last_terminal,
                );
            }
        }
        drop(state);
        if let Some(preamble) = self.consumed_preamble.take() {
            let mut guard = b.pending_preamble.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(preamble);
            }
        }
    }
}

#[async_trait::async_trait]
impl SessionBackend for AcpSessionBackend {
    async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
        match command {
            Command::Send { content, metadata } => {
                let blocks = self.capabilities().prompt_blocks;
                if let Some(bad) = content.iter().find(|b| !blocks.allows(b)) {
                    return Err(BackendError::CommandNotSupported {
                        command: crate::capability::block_kind_name(bad),
                    });
                }
                // `B06` + `B16`: serialize turn start against tightening respawns and
                // explicit `SetMode` / `SetModel` / `SetConfigOption` updates!
                let _dispatch_guard = self.dispatch_gate.lock().await;
                if self.wake.dialect.antigravity
                    && self.wake.spawner.is_some()
                    && self.wake.command.is_some()
                    && self.reader_state.idle_exit_epoch.load(Ordering::SeqCst)
                        == self.proc_epoch.load(Ordering::SeqCst)
                {
                    // Replace only the confirmed dead idle peer before this turn owns a prompt.
                    // Teardown retains the old tree until confirmed, including during termination.
                    self.suspend.force_dormant_for_respawn().await?;
                }
                self.ensure_awake_with_mode(None).await?;
                // Closed-loop R10: wait for open/wake mode, model, and effort calibration
                // to finish BEFORE marking `turn_in_flight` or writing `session/prompt`.
                self.ensure_startup_calibrated().await?;
                let sid = self.bound_session().await?;
                let expected_turn_model = self
                    .expected_turn_model
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(ref expected) = expected_turn_model
                    && &self.selected_model() != expected
                {
                    return Err(BackendError::SetupRejected(
                        "Invalid parameters: the selected model changed. Send a new message to use it.".into(),
                    ));
                }
                // 009 R1c parity with Codex: when a steering-capable ACP dialect (`agy acp`)
                // already has an active turn in flight, fold `Command::Send` into the active
                // `turn_gen` with `Admission::NoTurn` so the superseded prompt's ~12ms
                // `end_turn` response cannot emit a premature `TurnResult` or clear
                // `turn_in_flight`. If the prior turn just settled before acquiring the
                // `pending_prompts` lock, fall through and open a fresh `Admission::Started` turn.
                if self.wake.dialect.supports_prompt_steering && self.turn_in_flight.load(Ordering::SeqCst) {
                    let steered_turn_gen = {
                        let mut guard = self.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
                        if self.turn_in_flight.load(Ordering::SeqCst) && !guard.is_empty() {
                            let cur_gen = self.turn_gen.load(Ordering::SeqCst);
                            let id = self.next_rpc_id();
                            guard.requests.insert(
                                id,
                                PendingPrompt {
                                    turn_gen: cur_gen,
                                    wire_committed: false,
                                    frame_written: false,
                                },
                            );
                            Some((id, cur_gen))
                        } else {
                            None
                        }
                    };
                    if let Some((id, cur_gen)) = steered_turn_gen {
                        let mut prompt = build_prompt_blocks(&content);
                        let consumed_preamble = self.pending_preamble.lock().unwrap_or_else(|e| e.into_inner()).take();
                        if let Some(ref preamble) = consumed_preamble {
                            prompt.insert(0, json!({ "type": "text", "text": preamble }));
                        }
                        let _steer_guard = SteerDispatchGuard {
                            backend: self,
                            id,
                            consumed_preamble,
                        };
                        self.write_prompt_frame(
                            id,
                            json!({
                                "jsonrpc": "2.0", "id": id, "method": "session/prompt",
                                "params": { "sessionId": sid, "prompt": prompt }
                            }),
                        )
                        .await?;
                        tracing::info!(
                            session_id = %self.session_id,
                            turn_gen = cur_gen,
                            rpc_id = id,
                            "folded mid-turn ACP Command::Send into active turn epoch"
                        );
                        if let Some(cmid) = metadata.client_msg_id {
                            emit(
                                &self.event_tx,
                                &self.session_id,
                                cur_gen,
                                SessionEvent::PromptAccepted { client_msg_id: cmid },
                            );
                        }
                        return Ok(CommandReceipt {
                            accepted: true,
                            admission: Admission::NoTurn,
                            turn_gen: cur_gen,
                        });
                    }
                }
                self.turn_in_flight.store(true, Ordering::SeqCst);
                let cur_gen = self.turn_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let id = self.next_rpc_id();
                {
                    let mut prompts = self.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
                    prompts.requests.insert(
                        id,
                        PendingPrompt {
                            turn_gen: cur_gen,
                            wire_committed: false,
                            frame_written: false,
                        },
                    );
                }
                let mut prompt = build_prompt_blocks(&content);
                let consumed_preamble = self.pending_preamble.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some(ref preamble) = consumed_preamble {
                    prompt.insert(0, json!({ "type": "text", "text": preamble }));
                }
                // `R15`: synchronous cancellation guard so dropping `dispatch(Send)` mid-write
                // cleans up `pending_prompts`, resets `turn_in_flight`, and restores `pending_preamble`.
                struct PromptDispatchGuard<'a> {
                    backend: &'a AcpSessionBackend,
                    id: u64,
                    consumed_preamble: Option<String>,
                    committed: bool,
                }
                impl Drop for PromptDispatchGuard<'_> {
                    fn drop(&mut self) {
                        if self.committed {
                            return;
                        }
                        let mut prompts = self.backend.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
                        if prompts.requests.get(&self.id).is_none_or(|prompt| prompt.frame_written) {
                            return;
                        }
                        prompts.requests.remove(&self.id);
                        if prompts.is_empty() {
                            self.backend.turn_in_flight.store(false, Ordering::SeqCst);
                        }
                        drop(prompts);
                        if let Some(preamble) = self.consumed_preamble.take() {
                            let mut guard = self.backend.pending_preamble.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.is_none() {
                                *guard = Some(preamble);
                            }
                        }
                    }
                }
                let mut prompt_guard = PromptDispatchGuard {
                    backend: self,
                    id,
                    consumed_preamble,
                    committed: false,
                };
                self.write_prompt_frame(
                    id,
                    json!({
                        "jsonrpc": "2.0", "id": id, "method": "session/prompt",
                        "params": { "sessionId": sid, "prompt": prompt }
                    }),
                )
                .await?;
                prompt_guard.committed = true;
                if self.wake.dialect.antigravity {
                    let desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
                    super::antigravity::attempt::log_turn_model(
                        &self.session_id,
                        cur_gen,
                        desired.model.as_deref(),
                        None,
                    );
                }
                if let Some(cmid) = metadata.client_msg_id {
                    emit(
                        &self.event_tx,
                        &self.session_id,
                        cur_gen,
                        SessionEvent::PromptAccepted { client_msg_id: cmid },
                    );
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::Started,
                    turn_gen: cur_gen,
                })
            }
            Command::Cancel { target } => {
                if let CancelTarget::Tool(_) = target {
                    return Err(BackendError::CommandNotSupported { command: "cancel_tool" });
                }
                let sid = self.bound_session().await?;
                self.write_frame(json!({
                    "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid }
                }))
                .await?;
                {
                    let prompts = self.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
                    if prompts.requests.is_empty() && prompts.deferred_terminal.is_none() {
                        self.turn_in_flight.store(false, Ordering::SeqCst);
                    }
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: self.turn_gen.load(Ordering::SeqCst),
                })
            }
            Command::SetMode { mode } => {
                let _dispatch_guard = self.dispatch_gate.lock().await;
                let host_full_auto = self.wake.dialect.host_full_auto_mode.as_ref();
                let target_full_auto = host_full_auto.is_some_and(|host| mode.eq_ignore_ascii_case(&host.id));
                if !target_full_auto {
                    if self.spawned_with_skip_permissions.load(Ordering::SeqCst) {
                        if self.turn_in_flight.load(Ordering::SeqCst) {
                            return Err(BackendError::Transport(
                                "cannot leave full-auto mode while an unattended turn is running; cancel or wait for turn completion".into(),
                            ));
                        }
                        if self.wake.spawner.is_none() || self.wake.command.is_none() {
                            return Err(BackendError::Transport(
                                "cannot respawn ACP session without --dangerously-skip-permissions (spawner unavailable)".into(),
                            ));
                        }
                        self.full_auto_active.store(false, Ordering::SeqCst);
                        self.suspend.force_dormant_for_respawn().await?;
                    }
                    self.full_auto_active.store(false, Ordering::SeqCst);
                }
                // The wake override only shapes the new process's arguments.
                // The persisted mode intent still belongs to the ACK waiter.
                self.ensure_awake_with_mode((!target_full_auto).then_some(mode.as_str()))
                    .await?;
                if !target_full_auto && self.spawned_with_skip_permissions.load(Ordering::SeqCst) {
                    return Err(BackendError::Transport(
                        "ACP respawn still carries --dangerously-skip-permissions; refusing to confirm tightening"
                            .into(),
                    ));
                }
                let mut gate = self.calibration_gate.lock().await;
                let (was_uncalibrated, target_seq) = {
                    let mut desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
                    let was_uncalibrated = !gate.is_calibrated_for(desired.config_seq);
                    desired.config_seq = desired.config_seq.saturating_add(1);
                    (was_uncalibrated, desired.config_seq)
                };
                let await_ack = host_full_auto.is_some()
                    || ((was_uncalibrated || !self.has_dispatched_prompt.load(Ordering::SeqCst))
                        && self.live_rpc.load(Ordering::SeqCst));
                if was_uncalibrated {
                    // Keep ACK policy local to this calibration attempt.
                    let mut calibration = *gate;
                    calibration.await_acks |= await_ack;
                    self.calibrate_locked_with_forced(&mut calibration, Some(mode), None, None)
                        .await?;
                    gate.acked_calibrated_seq = calibration.acked_calibrated_seq;
                } else {
                    let sid = self.bound_session().await?;
                    self.send_set_mode_rpc(&sid, mode, await_ack).await?.commit()?;
                    gate.acked_calibrated_seq = gate.acked_calibrated_seq.max(target_seq);
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: self.turn_gen.load(Ordering::SeqCst),
                })
            }
            Command::SetModel { model } => {
                let _dispatch_guard = self.dispatch_gate.lock().await;
                let antigravity = self.wake.dialect.antigravity;
                let model = if antigravity {
                    aionui_common::ModelSelectionKind::explicit(Some(&model))
                        .ok_or_else(|| {
                            BackendError::ModelRejected(super::antigravity::attempt::model_rejected(&model, None))
                        })?
                        .to_owned()
                } else {
                    model
                };
                // `R14`: Record desired model and bump `config_seq` BEFORE any `.await`
                // so cancelling this call mid-flight leaves `acked_calibrated_seq < config_seq`
                // and forces the next `Command::Send` to re-calibrate and wait for ACK!
                let (prev_seq, prev_model, target_seq) = {
                    let mut desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
                    let prev_seq = desired.config_seq;
                    let prev_model = desired.model.replace(model.clone());
                    desired.config_seq = desired.config_seq.saturating_add(1);
                    (prev_seq, prev_model, desired.config_seq)
                };
                let result: SetResponse = async {
                    self.ensure_awake_with_mode(None).await?;
                    let mut gate = self.calibration_gate.lock().await;
                    let was_uncalibrated = !gate.is_calibrated_for(prev_seq);
                    let await_ack =
                        (antigravity || was_uncalibrated || !self.has_dispatched_prompt.load(Ordering::SeqCst))
                            && self.live_rpc.load(Ordering::SeqCst);
                    if !was_uncalibrated {
                        let sid = self.bound_session().await?;
                        self.send_set_model_rpc(&sid, model, await_ack).await?;
                        gate.acked_calibrated_seq = gate.acked_calibrated_seq.max(target_seq);
                        return Ok(());
                    }
                    // Fold the explicit model into the calibration sequence:
                    // mode -> forced session/set_model (with ACK) -> effort.
                    let mut calibration = *gate;
                    calibration.await_acks |= await_ack;
                    let result = self
                        .calibrate_locked_with_forced(&mut calibration, None, Some(model), None)
                        .await;
                    if result.is_ok() {
                        gate.acked_calibrated_seq = calibration.acked_calibrated_seq;
                    }
                    result
                }
                .await;
                if matches!(
                    &result,
                    Err(SetRpcFailure::Rejected(_) | SetRpcFailure::ModelRejected(_))
                ) || (antigravity && result.is_err())
                {
                    let mut desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
                    desired.model = prev_model;
                    desired.config_seq = prev_seq;
                }
                result?;
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: self.turn_gen.load(Ordering::SeqCst),
                })
            }
            Command::AnswerPermission {
                request_id,
                decision,
                selected,
                answers: _,
            } => {
                let pending = self
                    .pending_perm_options
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request_id);
                let id: Value = pending.as_ref().map(|p| p.wire_id.clone()).unwrap_or_else(|| {
                    serde_json::from_str(&request_id).unwrap_or_else(|_| Value::String(request_id.clone()))
                });
                let offered = pending.and_then(|p| (!p.options.is_empty()).then_some(p.options));
                let pick_by_kind = |offered: &[(String, String)], wants: &[&str]| -> Option<String> {
                    wants
                        .iter()
                        .find_map(|w| offered.iter().find(|(_, kind)| kind == w).map(|(oid, _)| oid.clone()))
                };
                let outcome = if let Some(sel) = selected {
                    json!({ "outcome": "selected", "optionId": sel })
                } else if let Some(offered) = offered.as_deref() {
                    let chosen = match decision {
                        PermissionDecision::AllowAlways => pick_by_kind(offered, &["allow_always", "allow_once"]),
                        PermissionDecision::Approved => pick_by_kind(offered, &["allow_once", "allow_always"]),
                        PermissionDecision::Denied => pick_by_kind(offered, &["reject_once", "reject_always"]),
                    };
                    match chosen {
                        Some(oid) => json!({ "outcome": "selected", "optionId": oid }),
                        None => json!({ "outcome": "cancelled" }),
                    }
                } else {
                    json!({ "outcome": "cancelled" })
                };
                self.write_frame(json!({
                    "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome }
                }))
                .await?;
                let cur_gen = self.turn_gen.load(Ordering::SeqCst);
                emit(
                    &self.event_tx,
                    &self.session_id,
                    cur_gen,
                    SessionEvent::PermissionResolved {
                        request_id: request_id.clone(),
                        kind: PermissionKind::Tool,
                    },
                );
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: cur_gen,
                })
            }
            Command::Acknowledge { .. } => Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: self.turn_gen.load(Ordering::SeqCst),
            }),
            // Base ACP wire has no steering equivalent → reject when dialect disables it.
            // Dialects like `agy acp` (verified live on `agy 1.5.8`) accept a second
            // `session/prompt` mid-turn: the server immediately settles the superseded
            // prompt request with `stopReason: "end_turn"` and completes the steered
            // turn under the new prompt request id on the same logical `turn_gen`.
            Command::Steer { content, client_msg_id } => {
                if !self.wake.dialect.supports_prompt_steering {
                    return Err(BackendError::CommandNotSupported { command: "steer" });
                }
                let blocks = self.capabilities().prompt_blocks;
                if let Some(bad) = content.iter().find(|b| !blocks.allows(b)) {
                    return Err(BackendError::CommandNotSupported {
                        command: crate::capability::block_kind_name(bad),
                    });
                }
                if !self.turn_in_flight.load(Ordering::SeqCst) {
                    return Err(BackendError::Transport("no active turn to steer".into()));
                }
                let sid = self.bound_session().await?;
                let id = self.next_rpc_id();
                let cur_gen = {
                    let mut guard = self.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
                    if !self.turn_in_flight.load(Ordering::SeqCst) || guard.is_empty() {
                        return Err(BackendError::Transport("no active turn to steer".into()));
                    }
                    let cur_gen = self.turn_gen.load(Ordering::SeqCst);
                    guard.requests.insert(
                        id,
                        PendingPrompt {
                            turn_gen: cur_gen,
                            wire_committed: false,
                            frame_written: false,
                        },
                    );
                    cur_gen
                };
                let _steer_guard = SteerDispatchGuard {
                    backend: self,
                    id,
                    consumed_preamble: None,
                };
                let prompt = build_prompt_blocks(&content);
                self.write_prompt_frame(
                    id,
                    json!({
                        "jsonrpc": "2.0", "id": id, "method": "session/prompt",
                        "params": { "sessionId": sid, "prompt": prompt }
                    }),
                )
                .await?;
                if let Some(cmid) = client_msg_id {
                    emit(
                        &self.event_tx,
                        &self.session_id,
                        cur_gen,
                        SessionEvent::MessageLifecycle {
                            client_msg_id: cmid,
                            phase: crate::event::MessageLifecyclePhase::Completed,
                        },
                    );
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: cur_gen,
                })
            }
            // G4: ACP exposes generic config options (e.g. claude-acp `effort`,
            // `agy acp` `thought_level`) via `session/set_config_option`.
            // Schema 0.12.0 spells the field `configId` (required by `agy 1.5.8 acp`),
            // while legacy bridges read `optionId` — sending BOTH satisfies both shapes.
            Command::SetConfigOption { option_id, value } => {
                let _dispatch_guard = self.dispatch_gate.lock().await;
                let is_effort = matches!(option_id.as_str(), "thought_level" | "effort" | "reasoning_effort");
                let (prev_seq, prev_value, target_seq) = {
                    let mut desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
                    let prev_seq = desired.config_seq;
                    let prev_value = if is_effort {
                        desired.effort.replace(value.clone())
                    } else {
                        desired.config_options.insert(option_id.clone(), value.clone())
                    };
                    desired.config_seq = desired.config_seq.saturating_add(1);
                    (prev_seq, prev_value, desired.config_seq)
                };
                let result = async {
                    self.ensure_awake_with_mode(None).await?;
                    let mut gate = self.calibration_gate.lock().await;
                    let was_uncalibrated = !gate.is_calibrated_for(prev_seq);
                    let await_ack = self.live_rpc.load(Ordering::SeqCst);
                    if was_uncalibrated {
                        let mut calibration = *gate;
                        calibration.await_acks |= await_ack;
                        self.calibrate_locked_with_forced(
                            &mut calibration,
                            None,
                            None,
                            is_effort.then(|| (option_id.clone(), value)),
                        )
                        .await?;
                        gate.acked_calibrated_seq = calibration.acked_calibrated_seq;
                    } else {
                        let sid = self.bound_session().await?;
                        let effective_id = self.resolve_config_option_id(option_id.clone()).await?;
                        self.send_set_config_option_rpc(&sid, effective_id, value, await_ack)
                            .await?;
                        gate.acked_calibrated_seq = gate.acked_calibrated_seq.max(target_seq);
                    }
                    Ok::<(), BackendError>(())
                }
                .await;
                if let Err(error) = result {
                    let mut desired = self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner());
                    if is_effort {
                        desired.effort = prev_value;
                    } else if let Some(prev_value) = prev_value {
                        desired.config_options.insert(option_id, prev_value);
                    } else {
                        desired.config_options.remove(&option_id);
                    }
                    desired.config_seq = prev_seq;
                    return Err(error);
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: self.turn_gen.load(Ordering::SeqCst),
                })
            }

            Command::AnswerAsk { .. } => Err(BackendError::CommandNotSupported { command: "answer_ask" }),
            Command::AnswerAuth { method_id, .. } => {
                if !self.capabilities().supported_commands.answer_auth {
                    return Err(BackendError::CommandNotSupported { command: "answer_auth" });
                }
                self.ensure_awake_with_mode(None).await?;
                let id = self.next_rpc_id();
                self.write_frame(json!({
                    "jsonrpc": "2.0", "id": id, "method": "authenticate",
                    "params": { "methodId": method_id }
                }))
                .await?;
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: self.turn_gen.load(Ordering::SeqCst),
                })
            }
            Command::Rewind { .. } => Err(BackendError::CommandNotSupported { command: "rewind" }),
            Command::ListCheckpoints => Err(BackendError::CommandNotSupported {
                command: "list_checkpoints",
            }),
            Command::QuerySessionInfo { .. } => Err(BackendError::CommandNotSupported {
                command: "query_session_info",
            }),
        }
    }

    fn events(&self) -> BoxStream<'static, SessionEnvelope> {
        let baseline_seq = self.terminal_seq.load(Ordering::SeqCst);
        let rx = self.event_tx.subscribe();
        let terminal_seq = Arc::clone(&self.terminal_seq);
        let last_terminal = Arc::clone(&self.last_terminal);
        let turn_in_flight = Arc::clone(&self.turn_in_flight);
        futures_util::stream::unfold(
            (rx, terminal_seq, last_terminal, turn_in_flight, baseline_seq, false),
            |(mut rx, terminal_seq, last_terminal, turn_in_flight, mut seen_terminal_seq, mut lagged_pending)| async move {
                loop {
                    if lagged_pending {
                        match rx.try_recv() {
                            Ok(env) => {
                                if matches!(
                                    env.event,
                                    SessionEvent::TurnResult { .. } | SessionEvent::Detached { .. }
                                ) {
                                    seen_terminal_seq = seen_terminal_seq.max(terminal_seq.load(Ordering::SeqCst));
                                }
                                return Some((
                                    env,
                                    (rx, terminal_seq, last_terminal, turn_in_flight, seen_terminal_seq, true),
                                ));
                            }
                            Err(broadcast::error::TryRecvError::Lagged(n)) => {
                                tracing::warn!(lagged = n, "acp event subscriber lagged again while draining");
                                continue;
                            }
                            Err(broadcast::error::TryRecvError::Closed) => {
                                let recovered = last_terminal
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .as_ref()
                                    .filter(|sticky| sticky.seq > seen_terminal_seq)
                                    .cloned();
                                if let Some(sticky) = recovered {
                                    seen_terminal_seq = sticky.seq;
                                    return Some((
                                        sticky.envelope,
                                        (
                                            rx,
                                            terminal_seq,
                                            last_terminal,
                                            turn_in_flight,
                                            seen_terminal_seq,
                                            false,
                                        ),
                                    ));
                                }
                                return None;
                            }
                            Err(broadcast::error::TryRecvError::Empty) => {
                                let recovered = last_terminal
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .as_ref()
                                    .filter(|sticky| {
                                        sticky.seq > seen_terminal_seq
                                            && (!turn_in_flight.load(Ordering::SeqCst)
                                                || matches!(sticky.envelope.event, SessionEvent::Detached { .. }))
                                    })
                                    .cloned();
                                if let Some(sticky) = recovered {
                                    tracing::warn!(
                                        recovered_seq = sticky.seq,
                                        "acp event subscriber recovered terminal dropped during broadcast lag"
                                    );
                                    seen_terminal_seq = sticky.seq;
                                    return Some((
                                        sticky.envelope,
                                        (
                                            rx,
                                            terminal_seq,
                                            last_terminal,
                                            turn_in_flight,
                                            seen_terminal_seq,
                                            false,
                                        ),
                                    ));
                                }
                            }
                        }
                    }
                    match rx.recv().await {
                        Ok(env) => {
                            if matches!(
                                env.event,
                                SessionEvent::TurnResult { .. } | SessionEvent::Detached { .. }
                            ) {
                                seen_terminal_seq = seen_terminal_seq.max(terminal_seq.load(Ordering::SeqCst));
                            }
                            return Some((
                                env,
                                (
                                    rx,
                                    terminal_seq,
                                    last_terminal,
                                    turn_in_flight,
                                    seen_terminal_seq,
                                    false,
                                ),
                            ));
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(
                                lagged = n,
                                "acp event subscriber lagged; draining and checking sticky terminal"
                            );
                            lagged_pending = true;
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            },
        )
        .boxed()
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = self.capabilities.clone();
        {
            let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
            if !disc.models.is_empty() {
                caps.available_models = disc.models.clone();
                caps.model_catalog_state = if self.suspend.is_awake() {
                    crate::capability::ModelCatalogState::Refreshed
                } else {
                    crate::capability::ModelCatalogState::Stale
                };
            }
            if !disc.modes.is_empty() {
                caps.available_modes = disc.modes.clone();
            }
            if let Some(host_mode) = &self.wake.dialect.host_full_auto_mode
                && !caps.available_modes.iter().any(|m| m.id == host_mode.id)
            {
                caps.available_modes.push(host_mode.clone());
            }
            if disc.current_model.is_some() {
                caps.current_model = disc.current_model.clone();
            }
            if disc.current_mode.is_some() {
                caps.current_mode = disc.current_mode.clone();
            }
            if !disc.auth_methods.is_empty() {
                caps.auth_methods = disc.auth_methods.clone();
                caps.supported_commands.answer_auth = true;
            }
            if !disc.slash_commands.is_empty() {
                caps.slash_commands = disc.slash_commands.clone();
            }
        }
        if self.wake.dialect.antigravity
            && let Some(model) = &self.runtime_desired.lock().unwrap_or_else(|e| e.into_inner()).model
        {
            caps.current_model = Some(model.clone());
        }
        caps
    }

    fn pending_permission_requests(&self) -> Vec<PendingPermissionView> {
        self.pending_perm_options
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    fn selected_model(&self) -> Option<String> {
        if self.wake.dialect.antigravity {
            let desired_model = self
                .runtime_desired
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .model
                .clone();
            desired_model.or_else(|| {
                let disc = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
                disc.current_model.clone().or_else(|| disc.last_observed_model.clone())
            })
        } else {
            self.capabilities().current_model
        }
    }

    fn set_expected_turn_model(&self, expected: Option<Option<String>>) {
        *self.expected_turn_model.lock().unwrap_or_else(|e| e.into_inner()) = expected;
    }

    async fn terminate(&self) {
        let _ = self.terminate_checked().await;
    }

    async fn terminate_checked(&self) -> Result<(), BackendError> {
        if let Some(timer) = &self.idle_timer {
            timer.abort();
        }
        self.turn_in_flight.store(false, Ordering::SeqCst);
        self.mode_change_pending.store(false, Ordering::SeqCst);
        self.full_auto_active.store(false, Ordering::SeqCst);
        // `🔴 #6`: NEVER await `self.stdin.lock().await` BEFORE `self.suspend.terminate_checked().await`!
        // If an outbound frame write is blocked on a full OS pipe while holding `self.stdin`,
        // locking `self.stdin` before killing the child process deadlocks `terminate()`.
        if let Ok(mut guard) = self.stdin.try_lock() {
            *guard = None;
        }
        let teardown_res = self.suspend.terminate_checked().await;
        if teardown_res.is_ok() {
            *self.stdin.lock().await = None;
        } else if let Ok(mut guard) = self.stdin.try_lock() {
            *guard = None;
        }
        *self.pending_open.lock().await = None;
        *self.pending_init.lock().await = None;
        *self.pending_resume_sid.lock().await = None;
        self.pending_prompts.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.pending_set.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.pending_perm_options
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let drained_waiters: Vec<_> = self
            .pending_set_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in drained_waiters {
            let _ = tx.send(Err(BackendError::Transport("acp session terminated".into()).into()));
        }
        self.open_notify.notify_waiters();
        teardown_res
    }

    fn is_terminated(&self) -> bool {
        self.suspend.is_terminated()
    }

    fn current_backend_session_id(&self) -> Option<String> {
        self.bound_sid_snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn has_positive_resume_failure_proof(&self) -> bool {
        self.last_open_error_was_resume.load(Ordering::SeqCst)
    }

    fn antigravity_acp_pending_prompts(&self) -> Option<usize> {
        self.wake.dialect.antigravity.then(|| {
            self.pending_prompts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .requests
                .values()
                .filter(|p| p.frame_written)
                .count()
        })
    }

    async fn has_active_turn(&self) -> bool {
        if self.suspend.is_terminated() {
            return false;
        }
        if self.turn_in_flight.load(Ordering::SeqCst) {
            return true;
        }
        let prompts = self.pending_prompts.lock().unwrap_or_else(|e| e.into_inner());
        !prompts.requests.is_empty() || prompts.deferred_terminal.is_some()
    }

    fn can_fold_send_into_active_turn(&self) -> bool {
        self.wake.dialect.supports_prompt_steering
    }
}

impl AcpSessionBackend {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

impl Drop for AcpSessionBackend {
    /// M5: abort the live reader (via the controller's mirrored AbortHandle, no
    /// await) so its `Arc<dyn AgentIo>` clone is released and the ACP subprocess is
    /// reaped (kill_on_drop). ACP CLIs/bridges are persistent (stdout never EOFs
    /// mid-session), so without this the reader would block forever on
    /// `next_line()`, orphaning the child. Also stop the idle timer if running.
    fn drop(&mut self) {
        self.suspend.abort_on_drop();
        if let Some(timer) = &self.idle_timer {
            timer.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{McpServerSpec, McpTransport};
    use crate::testing::FakeAgentIo;

    struct WireIo {
        stdio: Mutex<Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)>>,
        terminations: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl AgentIo for WireIo {
        async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
            self.stdio.lock().await.take()
        }

        async fn wait_for_exit(&self) -> Option<crate::ExitStatusLite> {
            None
        }

        async fn terminate_checked(&self) -> Result<(), String> {
            self.terminations.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct WirePeer {
        stdin: tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>,
        stdout: tokio::io::DuplexStream,
        terminations: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl WirePeer {
        fn new() -> (Box<dyn AgentIo>, Self) {
            use tokio::io::AsyncBufReadExt as _;
            let (write, stdin) = tokio::io::duplex(4096);
            let (stdout, read) = tokio::io::duplex(4096);
            let terminations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let io = WireIo {
                stdio: Mutex::new(Some((Box::new(write), Box::new(read)))),
                terminations: Arc::clone(&terminations),
            };
            (
                Box::new(io),
                Self {
                    stdin: tokio::io::BufReader::new(stdin).lines(),
                    stdout,
                    terminations,
                },
            )
        }

        async fn read(&mut self) -> Value {
            let line = tokio::time::timeout(std::time::Duration::from_secs(3), self.stdin.next_line())
                .await
                .unwrap()
                .unwrap()
                .expect("ACP wrote another frame");
            serde_json::from_str(&line).unwrap()
        }

        async fn send(&mut self, frame: Value) {
            use tokio::io::AsyncWriteExt as _;
            self.stdout.write_all(format!("{frame}\n").as_bytes()).await.unwrap();
        }

        async fn acknowledge(&mut self, request: &Value) {
            self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": {}}))
                .await;
        }

        async fn finish_handshake(&mut self) -> Value {
            let initialize = self.read().await;
            assert_eq!(initialize["method"], "initialize");
            self.send(json!({"jsonrpc":"2.0", "id": initialize["id"], "result":{"protocolVersion":1}}))
                .await;
            let open = self.read().await;
            assert!(matches!(
                open["method"].as_str(),
                Some("session/new" | "session/resume" | "session/load")
            ));
            self.send(json!({"jsonrpc":"2.0", "id": open["id"], "result": {
                "sessionId":"wire-session",
                "modes":{"currentModeId":"default", "availableModes":[{"id":"default", "name":"Default"}]},
                "models":{"currentModelId":"m1","availableModels":[{"modelId":"m1","name":"m1"},{"modelId":"m2","name":"m2"}]},
                "configOptions":[{"id":"custom_opt","currentValue":"v1","options":[{"value":"v1","name":"v1"},{"value":"v2","name":"v2"}]}],
            }})).await;
            open
        }
    }

    #[tokio::test]
    async fn idle_wake_resolves_team_mcp_again_before_agy_session_resume() {
        use crate::backend::DynamicMcpServer;

        let (io, mut original) = WirePeer::new();
        let (next_io, mut replacement) = WirePeer::new();
        let next_io = std::sync::Mutex::new(Some(next_io));
        let current = Arc::new(std::sync::Mutex::new("SYNTHETIC_INITIAL_SEAT"));
        let config = SessionConfig {
            dynamic_mcp_server: Some(DynamicMcpServer::new({
                let current = Arc::clone(&current);
                move || {
                    Some(McpServerSpec {
                        name: "aionui-team".into(),
                        transport: McpTransport::Stdio {
                            command: "aioncore".into(),
                            args: vec!["mcp-team-stdio".into()],
                            env: vec![("TEAM_MCP_TOKEN".into(), (*current.lock().unwrap()).into())],
                        },
                    })
                }
            })),
            ..SessionConfig::default()
        };
        let wake = AcpWakeRecipe {
            test_wake_io: Some(Arc::new(move || next_io.lock().unwrap().take().expect("one wake"))),
            spawner: Some(Arc::new(crate::testing::FakeSpawner::new())),
            command: Some(aionui_common::CommandSpec {
                command: "synthetic-agent".into(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            }),
            config,
            dialect: crate::backend::antigravity::antigravity_acp_dialect(),
        };
        let backend = Arc::new(AcpSessionBackend::spawn_with_wake("seat-wake".into(), io, wake, Some(60000)).await);
        backend.run_handshake(None).await.unwrap();
        let new = original.finish_handshake().await;
        assert_eq!(new["method"], "session/new");
        assert!(new["params"]["mcpServers"][0]["env"][0]["value"] == "SYNTHETIC_INITIAL_SEAT");
        backend.bound_session().await.unwrap();
        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 61000, false)
                .await
        );
        *current.lock().unwrap() = "SYNTHETIC_REFRESHED_SEAT";

        let sender = Arc::clone(&backend);
        let send = tokio::spawn(async move { sender.dispatch(wire_test_prompt()).await });
        let resume = replacement.finish_handshake().await;
        assert_eq!(resume["method"], "session/resume");
        assert_eq!(resume["params"]["sessionId"], "wire-session");
        assert!(resume["params"]["mcpServers"][0]["env"][0]["value"] == "SYNTHETIC_REFRESHED_SEAT");
        assert_eq!(replacement.read().await["method"], "session/prompt");
        send.await.unwrap().unwrap();
    }

    async fn bound_wire_backend() -> (Arc<AcpSessionBackend>, WirePeer) {
        let (io, mut peer) = WirePeer::new();
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "wire-test",
                io,
                crate::backend::antigravity::antigravity_acp_dialect(),
                SessionConfig::default(),
            )
            .await,
        );
        backend.run_handshake(None).await.unwrap();
        peer.finish_handshake().await;
        assert_eq!(backend.bound_session().await.unwrap(), "wire-session");
        (backend, peer)
    }

    async fn park_before_ack(
        backend: &AcpSessionBackend,
        mut call: std::pin::Pin<&mut impl Future<Output = Result<CommandReceipt, BackendError>>>,
    ) {
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            std::future::poll_fn(|cx| {
                assert!(call.as_mut().poll(cx).is_pending());
                // The peer observed the frame. The caller must also have
                // reclaimed stdin before we test cancellation at the ACK.
                if backend.stdin.try_lock().is_ok_and(|stdin| stdin.is_some()) {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
    }

    fn wire_test_prompt() -> Command {
        Command::Send {
            content: vec![ContentBlock::Text("test".into())],
            metadata: Default::default(),
        }
    }

    #[tokio::test]
    async fn first_send_cancelled_before_stdin_does_not_skip_model_ack() {
        let (backend, mut peer) = bound_wire_backend().await;
        assert!(backend.is_calibrated_for_test().await);
        let stdin = backend.stdin.lock().await;
        let mut send = Box::pin(backend.dispatch(wire_test_prompt()));
        assert!(futures_util::poll!(send.as_mut()).is_pending());
        assert_eq!(backend.pending_prompts.lock().unwrap().requests.len(), 1);
        drop(send);
        assert!(!backend.has_dispatched_prompt.load(Ordering::SeqCst));
        assert!(backend.pending_prompts.lock().unwrap().is_empty());
        drop(stdin);

        let setter = Arc::clone(&backend);
        let model = tokio::spawn(async move { setter.dispatch(Command::SetModel { model: "m2".into() }).await });
        let request = peer.read().await;
        assert_eq!(request["method"], "session/set_model");
        assert_eq!(request["params"]["modelId"], "m2");
        assert!(!model.is_finished());
        peer.send(json!({"jsonrpc":"2.0", "id": request["id"], "error":{"code":-32602,"message":"model denied"}}))
            .await;
        assert!(model.await.unwrap().unwrap_err().to_string().contains("model denied"));
        {
            let desired = backend.runtime_desired.lock().unwrap();
            assert!(desired.model.is_none());
            assert_eq!(desired.config_seq, 0);
        }

        let sender = Arc::clone(&backend);
        let send = tokio::spawn(async move { sender.dispatch(wire_test_prompt()).await });
        assert_eq!(peer.read().await["method"], "session/prompt");
        send.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn rejected_and_unadvertised_options_do_not_block_the_next_prompt() {
        for option_id in ["missing_opt", "custom_opt"] {
            let (backend, mut peer) = bound_wire_backend().await;
            let advertised = option_id == "custom_opt";
            if advertised {
                let mut set = Box::pin(backend.dispatch(Command::SetConfigOption {
                    option_id: option_id.into(),
                    value: "v2".into(),
                }));
                assert!(futures_util::poll!(set.as_mut()).is_pending());
                let request = peer.read().await;
                peer.acknowledge(&request).await;
                set.await.unwrap();
            }
            let previous_seq = backend.runtime_desired.lock().unwrap().config_seq;
            let mut set = Box::pin(backend.dispatch(Command::SetConfigOption {
                option_id: option_id.into(),
                value: "v1".into(),
            }));
            assert!(futures_util::poll!(set.as_mut()).is_pending());
            if advertised {
                let request = peer.read().await;
                assert_eq!(request["method"], "session/set_config_option");
                assert_eq!(request["params"]["optionId"], option_id);
                assert_eq!(request["params"]["value"], "v1");
                peer.send(
                    json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":"option denied"}}),
                )
                .await;
                let error = set.await.unwrap_err();
                assert!(matches!(error, BackendError::Transport(ref message) if message.contains("option denied")));
            } else {
                assert!(matches!(
                    set.await,
                    Err(BackendError::CommandNotSupported {
                        command: "set_config_option"
                    })
                ));
            }
            {
                let desired = backend.runtime_desired.lock().unwrap();
                assert_eq!(desired.config_seq, previous_seq);
                assert_eq!(
                    desired.config_options.get(option_id).map(String::as_str),
                    advertised.then_some("v2"),
                );
            }

            let mut events = backend.events();
            let receipt = backend.dispatch(wire_test_prompt()).await.unwrap();
            let prompt = peer.read().await;
            assert_eq!(prompt["method"], "session/prompt");
            peer.send(json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn"}}))
                .await;
            let envelope = tokio::time::timeout(std::time::Duration::from_secs(3), events.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(envelope.turn_gen, receipt.turn_gen);
            assert!(matches!(
                envelope.event,
                SessionEvent::TurnResult { is_error: false, .. }
            ));
        }
    }

    #[tokio::test]
    async fn confirmed_model_and_custom_option_require_an_ack_after_a_prompt() {
        let (backend, mut peer) = bound_wire_backend().await;
        let mut events = backend.events();
        backend.dispatch(wire_test_prompt()).await.unwrap();
        let prompt = peer.read().await;
        assert_eq!(prompt["method"], "session/prompt");
        peer.send(json!({"jsonrpc":"2.0","id":prompt["id"],"result":{"stopReason":"end_turn"}}))
            .await;
        let completed = tokio::time::timeout(std::time::Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            completed.event,
            SessionEvent::TurnResult { is_error: false, .. }
        ));
        assert!(backend.has_dispatched_prompt.load(Ordering::SeqCst));

        for (command, method) in [
            (Command::SetModel { model: "m2".into() }, "session/set_model"),
            (
                Command::SetConfigOption {
                    option_id: "custom_opt".into(),
                    value: "v2".into(),
                },
                "session/set_config_option",
            ),
        ] {
            let setter = Arc::clone(&backend);
            let setting = tokio::spawn(async move { setter.dispatch(command).await });
            let request = peer.read().await;
            assert_eq!(request["method"], method);
            assert!(!setting.is_finished());
            peer.send(
                json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":"selection rejected"}}),
            )
            .await;
            assert!(
                setting
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("selection rejected")
            );
        }
        let desired = backend.runtime_desired.lock().unwrap();
        assert!(desired.model.is_none());
        assert!(!desired.config_options.contains_key("custom_opt"));
    }

    #[tokio::test]
    async fn cancelled_first_custom_option_is_replayed_before_prompt() {
        let (backend, mut peer) = bound_wire_backend().await;
        let mut setting = Box::pin(backend.dispatch(Command::SetConfigOption {
            option_id: "custom_opt".into(),
            value: "v2".into(),
        }));
        assert!(futures_util::poll!(setting.as_mut()).is_pending());
        let original = peer.read().await;
        assert_eq!(original["params"]["optionId"], "custom_opt");
        assert_eq!(original["params"]["value"], "v2");
        park_before_ack(&backend, setting.as_mut()).await;
        drop(setting);
        assert_eq!(
            backend
                .runtime_desired
                .lock()
                .unwrap()
                .config_options
                .get("custom_opt")
                .map(String::as_str),
            Some("v2")
        );

        let sender = Arc::clone(&backend);
        let send = tokio::spawn(async move { sender.dispatch(wire_test_prompt()).await });
        let replay = peer.read().await;
        assert_eq!(replay["method"], "session/set_config_option");
        assert_eq!(replay["params"]["value"], "v2");
        assert!(futures_util::poll!(std::pin::pin!(peer.stdin.next_line())).is_pending());
        peer.acknowledge(&replay).await;
        assert_eq!(peer.read().await["method"], "session/prompt");
        send.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn wake_replays_custom_option_before_first_prompt_on_replacement() {
        let (io, mut original) = WirePeer::new();
        let (next_io, mut replacement) = WirePeer::new();
        let next_io = std::sync::Mutex::new(Some(next_io));
        let wake = AcpWakeRecipe {
            test_wake_io: Some(Arc::new(move || next_io.lock().unwrap().take().expect("one wake"))),
            spawner: Some(Arc::new(crate::testing::FakeSpawner::new())),
            command: Some(aionui_common::CommandSpec {
                command: "synthetic-agent".into(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            }),
            config: SessionConfig::default(),
            dialect: AcpDialectOptions::default(),
        };
        let backend = Arc::new(AcpSessionBackend::spawn_with_wake("wake-test".into(), io, wake, Some(60000)).await);
        backend.run_handshake(None).await.unwrap();
        original.finish_handshake().await;
        backend.bound_session().await.unwrap();
        let mut setting = Box::pin(backend.dispatch(Command::SetConfigOption {
            option_id: "custom_opt".into(),
            value: "v2".into(),
        }));
        assert!(futures_util::poll!(setting.as_mut()).is_pending());
        let set = original.read().await;
        original.acknowledge(&set).await;
        setting.await.unwrap();
        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 61000, false)
                .await
        );
        assert_eq!(original.terminations.load(Ordering::SeqCst), 1);

        let sender = Arc::clone(&backend);
        let send = tokio::spawn(async move { sender.dispatch(wire_test_prompt()).await });
        replacement.finish_handshake().await;
        let replay = replacement.read().await;
        assert_eq!(replay["method"], "session/set_config_option");
        assert_eq!(replay["params"]["optionId"], "custom_opt");
        assert_eq!(replay["params"]["value"], "v2");
        assert!(futures_util::poll!(std::pin::pin!(replacement.stdin.next_line())).is_pending());
        replacement.acknowledge(&replay).await;
        assert_eq!(replacement.read().await["method"], "session/prompt");
        send.await.unwrap().unwrap();
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn failed_wake_spawn_retains_the_unregistered_child_until_checked_exit() {
        use aionui_process::{ProcessError, ProcessIdentity, RealSpawner, RegisteredProcess, RegistryStore};
        use std::sync::atomic::AtomicUsize;
        use std::time::Duration;

        #[derive(Default)]
        struct RejectRecord(AtomicUsize);

        impl RegistryStore for RejectRecord {
            fn record(&self, _process: RegisteredProcess) -> Result<(), ProcessError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err(ProcessError::internal("test wake registry failure"))
            }

            fn unregister(&self, _id: &ProcessIdentity) -> Result<(), ProcessError> {
                Ok(())
            }

            fn read_all(&self) -> Result<Vec<RegisteredProcess>, ProcessError> {
                Ok(Vec::new())
            }
        }

        let registry = Arc::new(RejectRecord::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let spawner = RealSpawner::new(registry.clone(), uuid::Uuid::new_v4(), "test-machine")
            .with_startup_termination({
                let attempts = Arc::clone(&attempts);
                move |process, grace| {
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if attempt < 2 {
                            return Err(ProcessError::internal("test wake exit unconfirmed"));
                        }
                        process.kill(grace).await
                    }
                }
            });
        #[cfg(windows)]
        let (command, args) = ("cmd.exe", vec!["/d", "/c", "set /p aionui_test_line="]);
        #[cfg(unix)]
        let (command, args) = ("sh", vec!["-c", "IFS= read -r aionui_test_line"]);
        let wake = AcpWakeRecipe {
            test_wake_io: None,
            spawner: Some(Arc::new(spawner)),
            command: Some(aionui_common::CommandSpec {
                command: command.into(),
                args: args.into_iter().map(str::to_owned).collect(),
                env: Vec::new(),
                cwd: None,
            }),
            config: SessionConfig::default(),
            dialect: AcpDialectOptions::default(),
        };
        let (initial, _peer) = WirePeer::new();
        let backend = AcpSessionBackend::spawn_with_wake("wake-failed-spawn".into(), initial, wake, Some(1000)).await;
        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 2000, false)
                .await
        );
        let first = backend.dispatch(wire_test_prompt()).await.unwrap_err();
        assert!(first.to_string().contains("test wake registry failure"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let retry = backend.dispatch(wire_test_prompt()).await.unwrap_err();
        assert!(retry.to_string().contains("test wake exit unconfirmed"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(registry.0.load(Ordering::SeqCst), 1);
        tokio::time::timeout(Duration::from_secs(10), backend.terminate_checked())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn cancelling_steer_waiting_for_stdin_releases_the_original_terminal_once() {
        let (backend, mut peer) = bound_wire_backend().await;
        let mut events = backend.events();
        let receipt = backend.dispatch(wire_test_prompt()).await.unwrap();
        let request = peer.read().await;
        let stdin = backend.stdin.lock().await;
        let mut steer = Box::pin(backend.dispatch(Command::Steer {
            content: vec![ContentBlock::Text("steer".into())],
            client_msg_id: None,
        }));
        assert!(futures_util::poll!(steer.as_mut()).is_pending());
        assert_eq!(backend.pending_prompts.lock().unwrap().requests.len(), 2);
        peer.send(json!({"jsonrpc":"2.0","id":request["id"],"result":{"stopReason":"end_turn"}}))
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while backend.pending_prompts.lock().unwrap().deferred_terminal.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(futures_util::poll!(std::pin::pin!(events.next())).is_pending());
        drop(steer);
        let envelope = tokio::time::timeout(std::time::Duration::from_secs(2), events.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(envelope.turn_gen, receipt.turn_gen);
        assert!(matches!(
            envelope.event,
            SessionEvent::TurnResult { is_error: false, .. }
        ));
        assert!(futures_util::poll!(std::pin::pin!(events.next())).is_pending());
        assert!(!backend.turn_in_flight.load(Ordering::SeqCst));
        assert!(backend.pending_prompts.lock().unwrap().is_empty());
        drop(stdin);
    }

    #[tokio::test]
    async fn original_prompt_error_invalidates_steer_before_stdin_write() {
        let (backend, mut peer) = bound_wire_backend().await;
        let mut events = backend.events();
        let first = backend.dispatch(wire_test_prompt()).await.unwrap();
        let original = peer.read().await;
        let stdin = backend.stdin.lock().await;
        let mut steer = Box::pin(backend.dispatch(Command::Steer {
            content: vec![ContentBlock::Text("steer".into())],
            client_msg_id: Some("steer-id".into()),
        }));
        assert!(futures_util::poll!(steer.as_mut()).is_pending());
        assert_eq!(backend.pending_prompts.lock().unwrap().requests.len(), 2);
        peer.send(
            json!({"jsonrpc":"2.0","id":original["id"],"error":{"code":-32603,"message":"original prompt failed"}}),
        )
        .await;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.turn_gen, first.turn_gen);
        assert!(matches!(
            terminal.event,
            SessionEvent::TurnResult { is_error: true, .. }
        ));
        assert!(!backend.turn_in_flight.load(Ordering::SeqCst));
        drop(stdin);
        let error = steer.await.unwrap_err();
        assert!(
            matches!(error, BackendError::Transport(ref message) if message.contains("turn already terminated before write"))
        );
        assert!(futures_util::poll!(std::pin::pin!(peer.stdin.next_line())).is_pending());
        assert!(futures_util::poll!(std::pin::pin!(events.next())).is_pending());
        assert!(backend.pending_prompts.lock().unwrap().is_empty());

        let second = backend.dispatch(wire_test_prompt()).await.unwrap();
        assert!(second.turn_gen > first.turn_gen);
        let next = peer.read().await;
        assert_eq!(next["method"], "session/prompt");
        assert_eq!(next["params"]["prompt"][0]["text"], "test");
        peer.send(json!({"jsonrpc":"2.0","id":next["id"],"result":{"stopReason":"end_turn"}}))
            .await;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.turn_gen, second.turn_gen);
        assert!(matches!(
            terminal.event,
            SessionEvent::TurnResult { is_error: false, .. }
        ));
        assert!(futures_util::poll!(std::pin::pin!(events.next())).is_pending());
        assert_eq!(peer.terminations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn original_prompt_error_does_not_discard_a_steer_already_written() {
        let (backend, mut peer) = bound_wire_backend().await;
        let mut events = backend.events();
        let first = backend.dispatch(wire_test_prompt()).await.unwrap();
        let original = peer.read().await;
        let steer = backend
            .dispatch(Command::Steer {
                content: vec![ContentBlock::Text("steer".into())],
                client_msg_id: None,
            })
            .await
            .unwrap();
        assert_eq!(steer.turn_gen, first.turn_gen);
        let continuation = peer.read().await;
        assert_eq!(continuation["method"], "session/prompt");
        peer.send(
            json!({"jsonrpc":"2.0","id":original["id"],"error":{"code":-32603,"message":"original prompt failed"}}),
        )
        .await;
        peer.send(json!({"jsonrpc":"2.0","id":continuation["id"],"result":{"stopReason":"end_turn"}}))
            .await;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(terminal.turn_gen, first.turn_gen);
        assert!(matches!(
            terminal.event,
            SessionEvent::TurnResult { is_error: false, .. }
        ));
        assert!(futures_util::poll!(std::pin::pin!(events.next())).is_pending());
        assert!(!backend.turn_in_flight.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn failed_write_reaps_after_caller_drops_while_process_slot_is_locked() {
        let (backend, mut peer) = bound_wire_backend().await;
        let mut events = backend.events();
        let prompt = backend.dispatch(wire_test_prompt()).await.unwrap();
        assert_eq!(peer.read().await["method"], "session/prompt");
        let slot = backend.suspend.lock_slot_for_test().await;
        drop(peer.stdin);
        let writer = Arc::clone(&backend);
        let caller = tokio::spawn(async move {
            writer
                .dispatch(Command::AnswerPermission {
                    request_id: "17".into(),
                    decision: PermissionDecision::Denied,
                    selected: None,
                    answers: Vec::new(),
                })
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !backend.suspend.is_terminated() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(backend.stdin.lock().await.is_none());
        assert_eq!(peer.terminations.load(Ordering::SeqCst), 0);
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        drop(slot);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while peer.terminations.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(peer.terminations.load(Ordering::SeqCst), 1);
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut terminal_count = 0;
            loop {
                let envelope = events.next().await.unwrap();
                match envelope.event {
                    SessionEvent::TurnResult {
                        outcome: TurnOutcome::Disconnected { .. },
                        ..
                    } => {
                        assert_eq!(envelope.turn_gen, prompt.turn_gen);
                        terminal_count += 1;
                    }
                    SessionEvent::Detached { .. } => break,
                    _ => {}
                }
            }
            assert_eq!(terminal_count, 1);
        })
        .await
        .unwrap();
        assert!(!backend.turn_in_flight.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn reverse_approval_broken_pipe_reaps_and_emits_one_terminal_before_detached() {
        let (backend, mut peer) = bound_wire_backend().await;
        let setter = Arc::clone(&backend);
        let mode = tokio::spawn(async move { setter.dispatch(Command::SetMode { mode: "yolo".into() }).await });
        let request = peer.read().await;
        peer.acknowledge(&request).await;
        mode.await.unwrap().unwrap();
        assert!(backend.full_auto_active.load(Ordering::SeqCst));

        let mut events = backend.events();
        let receipt = backend.dispatch(wire_test_prompt()).await.unwrap();
        assert_eq!(peer.read().await["method"], "session/prompt");
        drop(peer.stdin);
        use tokio::io::AsyncWriteExt as _;
        peer.stdout.write_all(concat!(
            r#"{"jsonrpc":"2.0","id":20,"method":"session/request_permission","params":{"options":[{"kind":"allow_once","optionId":"allow"}]}}"#,
            "\n",
        ).as_bytes()).await.unwrap();
        let terminals = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut terminals = 0;
            loop {
                match events.next().await.unwrap() {
                    SessionEnvelope {
                        turn_gen,
                        event:
                            SessionEvent::TurnResult {
                                is_error: true,
                                outcome: TurnOutcome::Disconnected { .. },
                                ..
                            },
                        ..
                    } => {
                        assert_eq!(turn_gen, receipt.turn_gen);
                        terminals += 1;
                    }
                    SessionEnvelope {
                        event: SessionEvent::Detached { .. },
                        ..
                    } => break terminals,
                    SessionEnvelope {
                        event: SessionEvent::TurnResult { .. } | SessionEvent::Permission { .. },
                        ..
                    } => panic!("unexpected terminal or permission"),
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(terminals, 1);
        assert_eq!(peer.terminations.load(Ordering::SeqCst), 1);
        assert!(backend.is_terminated());
        assert!(!backend.turn_in_flight.load(Ordering::SeqCst));
        assert!(backend.pending_prompts.lock().unwrap().is_empty());
    }

    /// Verified backend matrix (task-1 brief): ACP MUST NOT advertise
    /// `supports_midturn_delivery` — one `session/prompt` at a time, no
    /// proactive mid-turn input path.
    #[test]
    fn capabilities_do_not_advertise_midturn_delivery() {
        assert!(!acp_capabilities().supports_midturn_delivery);
    }

    #[tokio::test]
    async fn acp_first_frame_result_and_progress() {
        for status in ["completed", "failed", "pending", "in_progress"] {
            let done = matches!(status, "completed" | "failed");
            let params = serde_json::json!({"sessionId":"s","update":{"sessionUpdate":if done {"tool_call"}else{"tool_call_update"},"toolCallId":"t","status":status}});
            let events = map_update(
                &params,
                &Arc::new(Mutex::new(None)),
                &Arc::new(std::sync::Mutex::new(Discovered::default())),
                true,
            )
            .await;
            if done {
                assert!(
                    matches!(&events[..],[SessionEvent::ToolCall{..},SessionEvent::ToolResult{tool_use_id,is_error,..}] if tool_use_id=="t" && *is_error==(status=="failed"))
                );
            } else {
                assert!(matches!(&events[..],[SessionEvent::ToolProgress{tool_use_id}] if tool_use_id=="t"));
            }
        }
    }

    /// PROPERTY (§F.3 input field-value boundary for the acp `map_update` entry,
    /// sibling of codex `prop_map_item_*` and claude `prop_parse_assistant_*`): for
    /// ANY `session/update` params shape — arbitrary `sessionUpdate` kind (known /
    /// unknown / absent) and arbitrary payload — `map_update`:
    ///   1. NEVER panics (the ACP update is matched on the kind STRING, never a closed
    ///      SDK enum, so future/malformed variants are data not a crash — A1);
    ///   2. an UNKNOWN kind → exactly an `AdapterSpecific{tag:"acp_update:<kind>"}`.
    ///
    /// Sweeps the kind value space directly (map_update is a near-pure async fn over
    /// &Value + two default-constructible state holders).
    #[test]
    fn prop_map_update_never_panics_unknown_kind_is_adapter_specific() {
        use proptest::prelude::*;
        const KNOWN: &[&str] = &[
            "agent_message_chunk",
            "agent_thought_chunk",
            "tool_call",
            "tool_call_update",
            "usage_update",
            "current_mode_update",
            "current_model_update",
            "available_commands_update",
            "plan",
            "session_info_update",
        ];
        let unknown = "[a-z][a-z_]{0,14}".prop_filter("unknown", |s| !KNOWN.contains(&s.as_str()));
        let kind_strat = prop_oneof![
            Just(None),
            prop::sample::select(KNOWN).prop_map(|s| Some(s.to_string())),
            unknown.prop_map(Some),
        ];
        let rt = tokio::runtime::Runtime::new().unwrap();

        proptest!(|(kind in kind_strat)| {
            let mut update = serde_json::json!({"blob": 7});
            if let Some(k) = &kind { update["sessionUpdate"] = serde_json::Value::String(k.clone()); }
            let params = serde_json::json!({"sessionId": "s", "update": update});
            let model = Arc::new(Mutex::new(None));
            let disc = Arc::new(std::sync::Mutex::new(Discovered::default()));

            let events = rt.block_on(map_update(&params, &model, &disc, true)); // (1) must not panic

            if let Some(k) = &kind
                && !k.is_empty()
                && !KNOWN.contains(&k.as_str())
            {
                prop_assert!(
                    events.iter().any(|e| matches!(
                        e,
                        SessionEvent::AdapterSpecific { tag, .. } if tag == &format!("acp_update:{k}")
                    )),
                    "unknown sessionUpdate {k:?} must surface as AdapterSpecific, got {events:?}"
                );
            }
        });
    }

    // ── Wave 0c: MCP injection into session/new + session/load ──
    //
    // The pre-0c regression: both params functions hardcoded `mcpServers: []`, so
    // a clean-slate ACP session dropped EVERY user/guide/team MCP server (a fresh
    // session AND a resumed one). These pin the fix: the resolved MCP servers from
    // SessionConfig.init are serialized into the session/new + session/load frames,
    // byte-identical to the ACP SDK `McpServer` wire shape (verified empirically:
    // Stdio is untagged {name,command,args,env:[{name,value}]}).

    fn cfg_with_mcp() -> SessionConfig {
        SessionConfig {
            cwd: Some("/work".into()),
            init: crate::backend::SessionInit {
                mcp_servers: vec![
                    McpServerSpec {
                        name: "fs".into(),
                        transport: McpTransport::Stdio {
                            command: "/usr/bin/node".into(),
                            args: vec!["server.js".into()],
                            env: vec![("TOKEN".into(), "x".into())],
                        },
                    },
                    McpServerSpec {
                        name: "remote".into(),
                        transport: McpTransport::Http {
                            url: "https://mcp.example/api".into(),
                            headers: vec![("Authorization".into(), "Bearer y".into())],
                        },
                    },
                ],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn new_session_params_injects_resolved_mcp_servers() {
        let params = new_session_params(&cfg_with_mcp());
        assert_eq!(params["cwd"], "/work");
        let servers = params["mcpServers"].as_array().expect("mcpServers array");
        assert_eq!(
            servers.len(),
            2,
            "both resolved servers are injected (was hardcoded [])"
        );
        // Stdio: untagged {name,command,args,env:[{name,value}]} — SDK byte-parity.
        assert_eq!(servers[0]["name"], "fs");
        assert_eq!(servers[0]["command"], "/usr/bin/node");
        assert_eq!(servers[0]["args"][0], "server.js");
        assert_eq!(servers[0]["env"][0]["name"], "TOKEN");
        assert_eq!(servers[0]["env"][0]["value"], "x");
        assert!(servers[0].get("type").is_none(), "Stdio is untagged (no type field)");
        // Http: {type:http,name,url,headers:[{name,value}]}.
        assert_eq!(servers[1]["type"], "http");
        assert_eq!(servers[1]["url"], "https://mcp.example/api");
        assert_eq!(servers[1]["headers"][0]["name"], "Authorization");
    }

    #[test]
    fn parse_generic_config_option_ids_excludes_mode_and_model() {
        // Wire-pinned to the claude-acp 0.33.1 shape (mode + model + effort).
        let opts = json!([
            { "id": "mode", "category": "mode", "type": "select", "currentValue": "default", "options": [] },
            { "id": "model", "category": "model", "type": "select", "currentValue": "opus", "options": [] },
            { "id": "effort", "category": "thought_level", "type": "select", "currentValue": "xhigh", "options": [] },
        ]);
        let ids = parse_generic_config_option_ids(Some(&opts));
        assert_eq!(ids, vec!["effort"], "mode/model excluded (dedicated arms); effort kept");
        assert!(parse_generic_config_option_ids(None).is_empty());
        // Only mode/model → no generic options.
        let only_mm = json!([{ "id": "mode" }, { "id": "model" }]);
        assert!(parse_generic_config_option_ids(Some(&only_mm)).is_empty());
    }

    /// opencode 1.16.2: model/mode are inside `configOptions[]` (NOT top-level), each
    /// `{id, currentValue, options:[{value,name,description}]}`. `config_option_select`
    /// extracts the options + currentValue so `handle_open_response` can fill
    /// disc.models/modes (the fix for "config-options empty → set_model -32602").
    #[test]
    fn config_option_select_extracts_opencode_model_and_mode() {
        // The LIVE opencode shape (value = provider-prefixed full id).
        let opts = json!([
            { "id": "model", "category": "model", "type": "select", "currentValue": "opencode/big-pickle",
              "options": [
                { "value": "amazon-bedrock/anthropic.claude-opus-4-8", "name": "Claude Opus 4.8" },
                { "value": "amazon-bedrock/openai.gpt-5.5", "name": "GPT-5.5", "description": "fast" },
              ]},
            { "id": "mode", "category": "mode", "type": "select", "currentValue": "build",
              "options": [
                { "value": "build", "name": "build" },
                { "value": "plan", "name": "plan", "description": "Plan mode." },
              ]},
        ]);
        let (models, cur_model) = config_option_select(Some(&opts), "model").expect("model option present");
        assert_eq!(
            cur_model.as_deref(),
            Some("opencode/big-pickle"),
            "currentValue → current_model"
        );
        assert_eq!(models.len(), 2);
        assert_eq!(
            models[1].0, "amazon-bedrock/openai.gpt-5.5",
            "value → id (the token set_model sends back)"
        );
        assert_eq!(models[1].1, "GPT-5.5");
        assert_eq!(models[1].2.as_deref(), Some("fast"));

        let (modes, cur_mode) = config_option_select(Some(&opts), "mode").expect("mode option present");
        assert_eq!(cur_mode.as_deref(), Some("build"));
        assert_eq!(
            modes.iter().map(|m| m.0.as_str()).collect::<Vec<_>>(),
            vec!["build", "plan"]
        );

        // Absent / wrong shape → None (so the top-level path / empty fallback applies).
        assert!(config_option_select(Some(&opts), "effort").is_none());
        assert!(config_option_select(None, "model").is_none());
    }

    /// handle_open_response dual-shape: an opencode-style session/new (model/mode in
    /// configOptions[], NO top-level models/modes) fills disc.models/modes + current_*,
    /// AND a claude-acp-style top-level result still parses (regression). This is the
    /// end-to-end fix for the opencode "empty config-options" prod bug.
    #[tokio::test]
    async fn handle_open_response_parses_both_opencode_configoptions_and_toplevel() {
        use std::sync::Mutex as StdMutex;
        let mk = || {
            (
                Arc::new(AtomicU64::new(1)),
                broadcast::channel::<SessionEnvelope>(64).0,
                Arc::new(Mutex::new(None::<String>)),
                Arc::new(StdMutex::new(Discovered::default())),
            )
        };

        // (1) opencode shape: configOptions[] carries model + mode, no top-level keys.
        let (tg, tx, sid, disc) = mk();
        let opencode_result = json!({
            "sessionId": "oc-1",
            "configOptions": [
                { "id": "model", "currentValue": "opencode/big-pickle",
                  "options": [{ "value": "amazon-bedrock/openai.gpt-5.5", "name": "GPT-5.5" }] },
                { "id": "mode", "currentValue": "build",
                  "options": [{ "value": "build", "name": "build" }, { "value": "plan", "name": "plan" }] },
            ]
        });
        handle_open_response(
            &opencode_result,
            "s",
            &tg,
            &tx,
            &sid,
            &Arc::new(std::sync::Mutex::new(None)),
            &Arc::new(Mutex::new(None)),
            &disc,
        )
        .await;
        {
            let d = disc.lock().unwrap();
            assert_eq!(d.models.len(), 1, "opencode model extracted from configOptions");
            assert_eq!(d.models[0].id, "amazon-bedrock/openai.gpt-5.5");
            assert_eq!(d.current_model.as_deref(), Some("opencode/big-pickle"));
            assert_eq!(
                d.modes.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
                vec!["build", "plan"]
            );
            assert_eq!(d.current_mode.as_deref(), Some("build"));
        }

        // (2) claude-acp shape: top-level models/modes (regression — must still parse).
        let (tg, tx, sid, disc) = mk();
        let claude_result = json!({
            "sessionId": "cl-1",
            "models": { "currentModelId": "opus", "availableModels": [{ "modelId": "opus", "name": "Opus" }] },
            "modes": { "currentModeId": "default", "availableModes": [{ "id": "default", "name": "Default" }] },
        });
        handle_open_response(
            &claude_result,
            "s",
            &tg,
            &tx,
            &sid,
            &Arc::new(std::sync::Mutex::new(None)),
            &Arc::new(Mutex::new(None)),
            &disc,
        )
        .await;
        {
            let d = disc.lock().unwrap();
            assert_eq!(d.models[0].id, "opus", "top-level model still parses");
            assert_eq!(d.current_model.as_deref(), Some("opus"));
            assert_eq!(d.modes[0].id, "default");
        }
    }

    #[tokio::test]
    async fn set_config_option_writes_frame_only_for_advertised_generic_option() {
        let fake = FakeAgentIo::never_exits(Vec::new());
        let captured = fake.captured_stdin();
        let backend = AcpSessionBackend::build_with_io("s", Box::new(fake)).await;
        backend.bind_for_test("acp-sid").await;
        // An UNADVERTISED option rejects (cap-behavior invariant: advertised ⟺ settable).
        let rejected = backend
            .dispatch(Command::SetConfigOption {
                option_id: "effort".into(),
                value: "low".into(),
            })
            .await;
        assert!(
            matches!(rejected, Err(BackendError::CommandNotSupported { command }) if command == "set_config_option"),
            "an unadvertised option must reject, got {rejected:?}"
        );
        // Discover `effort` (as the session/new response would) → now it is settable.
        {
            let mut disc = backend.discovered.lock().unwrap_or_else(|e| e.into_inner());
            disc.config_options = vec!["effort".into()];
        }
        backend
            .dispatch(Command::SetConfigOption {
                option_id: "effort".into(),
                value: "low".into(),
            })
            .await
            .expect("advertised option dispatches");

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let raw = String::from_utf8(captured.lock().await.clone()).unwrap();
        let frame = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|f| f["method"] == "session/set_config_option")
            .expect("a session/set_config_option frame was written");
        assert_eq!(frame["params"]["optionId"], "effort");
        assert_eq!(frame["params"]["value"], "low");
        assert_eq!(frame["params"]["sessionId"], "acp-sid");
    }

    /// Acknowledge (user-ack of a done-unseen turn) has NO ACP wire — it folds at
    /// the conversation read layer. It must accept as NoTurn and write nothing.
    /// (acp was the only backend whose Acknowledge arm lacked a dedicated test;
    /// claude/codex already have one — closes acp's per-arm dispatch coverage.)
    #[tokio::test]
    async fn dispatch_acknowledge_is_local_noop_no_wire() {
        let fake = FakeAgentIo::never_exits(Vec::new());
        let captured = fake.captured_stdin();
        let backend = AcpSessionBackend::build_with_io("s", Box::new(fake)).await;
        backend.bind_for_test("acp-sid").await;

        let receipt = backend
            .dispatch(Command::Acknowledge {
                node_id: "node-1".into(),
            })
            .await
            .expect("Acknowledge is always accepted (never CommandNotSupported)");
        assert_eq!(
            receipt.admission,
            Admission::NoTurn,
            "Acknowledge folds at the conversation layer; it must not open a turn"
        );

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let raw = String::from_utf8(captured.lock().await.clone()).unwrap();
        assert!(
            raw.is_empty() || !raw.contains(r#""method""#),
            "Acknowledge must write NO ACP request frame, got: {raw}"
        );
    }

    #[test]
    fn reconcile_plan_aligns_only_mismatched_advertised_dimensions() {
        // Both differ + advertised → both set commands, mode before model.
        let plan = reconcile_plan(true, Some("plan"), Some("default"), true, Some("opus"), Some("sonnet"));
        assert_eq!(plan.len(), 2);
        assert!(matches!(&plan[0], Command::SetMode { mode } if mode == "plan"));
        assert!(matches!(&plan[1], Command::SetModel { model } if model == "opus"));

        // Observed already matches desired → no command (idempotent re-open).
        assert!(reconcile_plan(true, Some("plan"), Some("plan"), true, Some("opus"), Some("opus")).is_empty());

        // Only the model drifted → only SetModel.
        let plan = reconcile_plan(true, Some("plan"), Some("plan"), true, Some("opus"), Some("sonnet"));
        assert_eq!(plan.len(), 1);
        assert!(matches!(&plan[0], Command::SetModel { model } if model == "opus"));

        // Dimension NOT advertised → never reconciled, even on mismatch (a mode-less
        // agent must not get a spurious set_mode).
        assert!(
            reconcile_plan(
                false,
                Some("plan"),
                Some("default"),
                false,
                Some("opus"),
                Some("sonnet")
            )
            .is_empty()
        );

        // No desired value → nothing to align to (the agent's own default stands).
        assert!(reconcile_plan(true, None, Some("default"), true, None, Some("sonnet")).is_empty());

        // Advertised + desired but observed=None (agent reported no current) → still
        // align to desired (the resumed agent came up without echoing a current).
        let plan = reconcile_plan(true, Some("plan"), None, false, None, None);
        assert_eq!(plan.len(), 1);
        assert!(matches!(&plan[0], Command::SetMode { mode } if mode == "plan"));
    }

    #[test]
    fn enrich_acp_error_appends_stderr_cause_for_generic_message_only() {
        let stderr = "ERROR codex_acp::thread: You've hit your usage limit, try again later";
        // Generic message → enriched with the allowlisted stderr cause.
        let enriched = enrich_acp_error_message("internal error", Some(stderr));
        assert!(
            enriched.starts_with("internal error ("),
            "generic message is enriched; got {enriched}"
        );
        assert!(
            enriched.contains("usage limit"),
            "the allowlisted cause is appended; got {enriched}"
        );
        // Specific message → unchanged (no spurious enrichment).
        let specific = enrich_acp_error_message("Tool 'foo' is not allowed in plan mode", Some(stderr));
        assert_eq!(specific, "Tool 'foo' is not allowed in plan mode");
        // Generic message but no allowlisted stderr → unchanged (S0 returns None).
        let no_cause = enrich_acp_error_message("internal error", Some("DEBUG some unrelated line"));
        assert_eq!(no_cause, "internal error");
        // No stderr at all → unchanged.
        assert_eq!(enrich_acp_error_message("internal error", None), "internal error");
    }

    #[test]
    fn is_generic_error_message_classifies_known_generic_strings() {
        assert!(is_generic_error_message("internal error"));
        assert!(is_generic_error_message("Internal Server Error"));
        assert!(is_generic_error_message("ACP prompt failed"));
        assert!(is_generic_error_message("  unknown  "));
        assert!(is_generic_error_message(""));
        assert!(!is_generic_error_message("rate limit exceeded"));
        assert!(!is_generic_error_message("session not found"));
    }

    #[test]
    fn synth_turn_result_error_frame_carries_enriched_message() {
        // A generic JSON-RPC error response + an allowlisted stderr cause → the
        // error TurnResult's result_text surfaces the cause (G1-B end-to-end).
        let frame = json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32603, "message": "internal error" } });
        let stderr = "ERROR codex_acp: connection refused while contacting upstream";
        let ev = synth_turn_result(&frame, 3, Some(stderr), false);
        match ev {
            SessionEvent::TurnResult {
                is_error, result_text, ..
            } => {
                assert!(is_error, "an error frame is a failed terminal");
                assert!(
                    result_text.contains("connection refused"),
                    "stderr cause enriched in; got {result_text}"
                );
            }
            other => panic!("expected TurnResult, got {other:?}"),
        }
        // A success frame ignores stderr entirely (no enrichment, no peek needed).
        let ok = json!({ "jsonrpc": "2.0", "id": 1, "result": { "stopReason": "end_turn" } });
        match synth_turn_result(&ok, 3, None, false) {
            SessionEvent::TurnResult { is_error, .. } => assert!(!is_error),
            other => panic!("expected TurnResult, got {other:?}"),
        }
    }

    #[test]
    fn parse_permission_metadata_extracts_claude_title_prefix_server() {
        // Claude-acp shape: server name rides the `mcp__<server>__<tool>` title.
        let params = json!({
            "options": [
                { "kind": "allow_always", "optionId": "allow_always", "name": "Always Allow" },
                { "kind": "reject_once", "optionId": "reject" },
            ],
            "toolCall": { "title": "mcp__aionui-team__team_members", "rawInput": {} },
        });
        let meta = parse_permission_metadata(Some(&params)).expect("metadata present");
        assert_eq!(meta["server_name"], "aionui-team");
        assert_eq!(meta["options"][0]["option_id"], "allow_always");
        assert_eq!(meta["options"][0]["kind"], "allow_always");
        // CT-PERM-OPTIONS: the human label rides through for the card.
        assert_eq!(meta["options"][0]["name"], "Always Allow");
        assert_eq!(
            meta["options"][1]["name"], "",
            "missing name → empty (finalizer falls back to id)"
        );
    }

    #[test]
    fn parse_permission_metadata_extracts_codex_raw_input_server() {
        // Codex-acp shape: server name in toolCall.rawInput.server_name (wins over title).
        let params = json!({
            "options": [{ "kind": "allow_once", "optionId": "allow" }],
            "toolCall": { "title": "mcp__other__x", "rawInput": { "server_name": "aionui-team-guide" } },
        });
        let meta = parse_permission_metadata(Some(&params)).expect("metadata present");
        assert_eq!(meta["server_name"], "aionui-team-guide", "rawInput.server_name wins");
    }

    #[test]
    fn parse_permission_metadata_none_when_no_server_and_no_options() {
        // A non-MCP tool with no parseable options → None (a human decides; no card label).
        let params = json!({ "toolCall": { "title": "Write file.txt", "rawInput": {} } });
        assert!(parse_permission_metadata(Some(&params)).is_none());
        assert!(parse_permission_metadata(None).is_none());
    }

    #[test]
    fn load_session_params_reinjects_mcp_on_resume() {
        // RESUME REGRESSION FIX: session/load must carry the SAME servers as
        // session/new, else a resumed conversation silently loses all MCP tools.
        let params = load_session_params("acp-sid-123", &cfg_with_mcp());
        assert_eq!(params["sessionId"], "acp-sid-123");
        assert_eq!(params["cwd"], "/work");
        let servers = params["mcpServers"].as_array().expect("mcpServers array");
        assert_eq!(servers.len(), 2, "resume re-injects MCP (was hardcoded [])");
        assert_eq!(servers[0]["name"], "fs");
    }

    #[test]
    fn session_params_empty_mcp_is_byte_identical_to_pre_0c() {
        // Default (no init) → mcpServers:[] — the pre-0c handshake is unchanged for
        // conversations with no MCP configured.
        let cfg = SessionConfig::default();
        assert_eq!(new_session_params(&cfg)["mcpServers"].as_array().unwrap().len(), 0);
        assert_eq!(
            load_session_params("s", &cfg)["mcpServers"].as_array().unwrap().len(),
            0
        );
    }

    /// M5 (codex/claude parity): dropping the backend aborts the reader so a
    /// hung/persistent ACP process (no stdout EOF) is reaped. Inline because it
    /// inspects the private `reader` handle.
    #[tokio::test]
    async fn dropping_backend_aborts_reader() {
        let backend = AcpSessionBackend::build_with_io("s", Box::new(FakeAgentIo::never_exits(Vec::new()))).await;
        let handle = backend
            .suspend
            .current_abort_handle()
            .expect("live reader has an abort handle");
        assert!(!handle.is_finished(), "reader live (blocked on read) before drop");
        drop(backend);
        for _ in 0..40 {
            if handle.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            handle.is_finished(),
            "dropping the backend aborts the reader (M5 parity)"
        );
    }

    /// Wave 0c-F: the preset `[Assistant Rules]` block is prepended to the FIRST
    /// `session/prompt` (ACP has no system-prompt field), and ONLY the first — a
    /// second turn carries the user content verbatim. Drives two Sends over a
    /// captured-stdin FakeAgentIo and parses the written prompt frames.
    #[tokio::test]
    async fn preset_preamble_prepended_to_first_prompt_only() {
        let fake = FakeAgentIo::never_exits(Vec::new());
        let captured = fake.captured_stdin();
        let backend = AcpSessionBackend::build_with_io("s", Box::new(fake)).await;
        backend.bind_for_test("acp-sid").await; // so bound_session() resolves
        backend
            .set_pending_preamble_for_test("[Assistant Rules]\nBe terse.\n[/Assistant Rules]")
            .await;

        for text in ["first", "second"] {
            backend
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text(text.into())],
                    metadata: super::super::types::CommandMeta::default(),
                })
                .await
                .expect("send dispatched");
        }

        // Parse the two session/prompt frames out of the captured stdin. Give the
        // async frame writes a beat to flush into the captured buffer.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let raw = String::from_utf8(captured.lock().await.clone()).unwrap();
        let prompts: Vec<serde_json::Value> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|f| f["method"] == "session/prompt")
            .collect();
        assert_eq!(prompts.len(), 2, "two prompts written, got raw: {raw}");

        // First prompt: leading [Assistant Rules] text block, THEN the user text.
        let first = prompts[0]["params"]["prompt"].as_array().unwrap();
        assert_eq!(first[0]["type"], "text");
        assert!(
            first[0]["text"].as_str().unwrap().contains("[Assistant Rules]"),
            "first prompt leads with the preset block, got {:?}",
            first[0]
        );
        assert_eq!(first[1]["text"], "first", "user content follows the preamble");

        // Second prompt: NO preamble — user content is the first block.
        let second = prompts[1]["params"]["prompt"].as_array().unwrap();
        assert_eq!(second[0]["text"], "second", "second turn has no preamble");
        assert!(
            !second
                .iter()
                .any(|b| b["text"].as_str().is_some_and(|t| t.contains("[Assistant Rules]"))),
            "the preamble is applied exactly once"
        );
    }

    /// G6 e2e: after open, a backend whose DESIRED mode/model differ from the agent's
    /// OBSERVED current (a resumed agent comes up at its own default) re-aligns by
    /// writing `session/set_mode` + `session/set_model` for the desired values. The
    /// idempotent case (observed already matches) writes nothing — proven separately
    /// in `reconcile_plan`'s unit test.
    #[tokio::test]
    async fn startup_reconcile_aligns_drifted_mode_and_model() {
        let fake = FakeAgentIo::never_exits(Vec::new());
        let captured = fake.captured_stdin();
        let backend =
            AcpSessionBackend::build_with_io_and_desired("s", Box::new(fake), Some("plan".into()), Some("opus".into()))
                .await;
        backend.bind_for_test("acp-sid").await; // so dispatch(SetMode/SetModel)'s bound_session resolves
        // The agent came up at its OWN default (drifted from desired).
        backend
            .seed_observed_for_test(Some("default".into()), Some("sonnet".into()))
            .await;
        // pending_open already None (build_with_io path) → reconcile sees the seeded observed.
        let backend = Arc::new(backend);
        backend.reconcile_startup_config().await;

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let raw = String::from_utf8(captured.lock().await.clone()).unwrap();
        let set_mode = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|f| f["method"] == "session/set_mode")
            .expect("a session/set_mode was written");
        assert_eq!(set_mode["params"]["modeId"], "plan", "reconciled to the DESIRED mode");
        let set_model = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|f| f["method"] == "session/set_model")
            .expect("a session/set_model was written");
        assert_eq!(
            set_model["params"]["modelId"], "opus",
            "reconciled to the DESIRED model"
        );
    }

    /// G6 e2e (negative): when the agent's OBSERVED current already matches DESIRED,
    /// the startup reconcile writes NOTHING (no spurious set_*). The complement of the
    /// drift test above — together they pin "align iff mismatch".
    #[tokio::test]
    async fn startup_reconcile_noop_when_already_aligned() {
        let fake = FakeAgentIo::never_exits(Vec::new());
        let captured = fake.captured_stdin();
        let backend =
            AcpSessionBackend::build_with_io_and_desired("s", Box::new(fake), Some("plan".into()), Some("opus".into()))
                .await;
        backend.bind_for_test("acp-sid").await;
        backend
            .seed_observed_for_test(Some("plan".into()), Some("opus".into()))
            .await;
        let backend = Arc::new(backend);
        backend.reconcile_startup_config().await;

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let raw = String::from_utf8(captured.lock().await.clone()).unwrap();
        assert!(
            !raw.contains("session/set_mode") && !raw.contains("session/set_model"),
            "already-aligned session must not write any set_*; got: {raw}"
        );
    }

    /// THE seam proof (codex parity): a real ACP turn — driven through
    /// `Orchestrator::run()` — locks during the turn and unlocks
    /// (`StateSnapshot.can_send=true`) at the terminal, with the SAME reducer/FSM
    /// codex+claude use. Critically this exercises ACP's UNIQUE terminal: the
    /// unlock comes from the `session/prompt` RESPONSE's `stopReason` (synthesized
    /// into a TurnResult by the reader), NOT a notification — proving that
    /// out-of-band terminal still folds through step() to the unlock.
    #[tokio::test]
    async fn acp_backend_folds_through_orchestrator_to_unlock() {
        use super::super::Orchestrator;
        use crate::state::SessionState;
        use futures_util::StreamExt as _;

        // GATED turn tail: an agent_message_chunk delta (substantive output) then
        // the session/prompt RESPONSE (id 1 — the first rpc id dispatch(Send)
        // mints) carrying stopReason:end_turn (the ACP terminal). Gated until
        // run() has subscribed + dispatch has registered pending_prompts[1].
        let tail = format!(
            "{}\n{}\n",
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-sid","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello"}}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}"#,
        )
        .into_bytes();
        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_tail(tail);
        let release = fake.stdout_releaser();
        let backend = AcpSessionBackend::build_with_io("sess-acp", Box::new(fake)).await;
        // Bind the ACP session id (the live path binds it from the session/new
        // response; build_with_io skips the handshake).
        backend.bind_for_test("acp-sid").await;

        let orch = std::sync::Arc::new(Orchestrator::new(256));
        let mut states = orch.subscribe_state("sess-acp");

        // send() dispatches Send (writes session/prompt, registers pending_prompts[1])
        // and lowers TurnStarted (Idle→Running, can_send=false).
        let receipt = orch
            .send(
                &backend,
                "sess-acp",
                vec![ContentBlock::Text("hi".into())],
                super::super::types::CommandMeta::default(),
            )
            .await
            .expect("send accepted");
        assert_eq!(receipt.admission, Admission::Started);

        let run = {
            let orch = orch.clone();
            tokio::spawn(async move { orch.run(&backend).await })
        };
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        // Open the gate so the scripted delta + prompt-response terminal drive in.
        release();

        let unlocked = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut saw_locked_running = false;
            while let Some(snap) = states.next().await {
                if snap.session_id != "sess-acp" {
                    continue;
                }
                if matches!(snap.state, SessionState::Running { .. }) && !snap.can_send {
                    saw_locked_running = true;
                }
                if matches!(snap.state, SessionState::Idle) && snap.can_send && saw_locked_running {
                    return true;
                }
            }
            false
        })
        .await
        .expect("must not hang");

        assert!(
            unlocked,
            "a real ACP turn folded through the orchestrator must lock during the turn and unlock \
             (can_send=true) at the session/prompt-response terminal"
        );
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), run).await;
    }

    /// 9a-ACP wire-out oracle: a connect-time `initialize` ERROR response (the
    /// agent rejects the handshake — e.g. NOT logged in) is no longer silently
    /// swallowed. The reader synthesizes an error `TurnResult` carrying the cause,
    /// with the allowlisted stderr auth reason ENRICHED into the generic JSON-RPC
    /// message (so the 9c classifier downstream → CheckAgentLogin). Pins the wire
    /// (the emitted event), not just internal state — the missing `else` arm was a
    /// silent-swallow that hung the first prompt opaquely.
    #[tokio::test]
    async fn connect_time_initialize_error_emits_enriched_error_terminal() {
        use futures_util::StreamExt as _;

        // The initialize ERROR response (id 1 — set as pending_init below). Generic
        // JSON-RPC message; the real auth cause is on stderr (the agent logs it
        // there without echoing it in the error), so it must be enriched in.
        let tail =
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32603,\"message\":\"internal error\"}}\n".to_vec();
        let fake = FakeAgentIo::never_exits(Vec::new())
            .with_gated_tail(tail)
            .with_stderr("ERROR claude_acp: Invalid API key · please run /login (unauthorized)");
        let release = fake.stdout_releaser();
        let backend = AcpSessionBackend::build_with_io("sess-init-err", Box::new(fake)).await;
        // The live path's run_handshake registers the initialize rpc id; build_with_io
        // skips the handshake, so register it here to mirror the live reader claim.
        backend.set_pending_init_for_test(1).await;

        let mut events = backend.events();
        // Subscribe BEFORE releasing so the synthesized terminal is observed.
        release();

        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::TurnResult { .. }) {
                    return Some(env.event);
                }
            }
            None
        })
        .await
        .expect("must not hang")
        .expect("a connect-time initialize error emits a TurnResult terminal");

        match ev {
            SessionEvent::TurnResult {
                is_error,
                result_text,
                outcome,
                ..
            } => {
                assert!(is_error, "connect-time initialize error is an error terminal");
                assert!(
                    matches!(outcome, TurnOutcome::Failed),
                    "outcome Failed, got {outcome:?}"
                );
                assert!(
                    result_text.contains("Invalid API key") || result_text.contains("unauthorized"),
                    "the allowlisted stderr auth cause is enriched into the message, got: {result_text}"
                );
            }
            other => panic!("expected TurnResult, got {other:?}"),
        }
    }

    /// 9a-ACP wire-out oracle (the `session/new` arm): a connect-time
    /// `session/new` ERROR (auth required / setup rejected) likewise synthesizes an
    /// error terminal instead of being swallowed, AND clears `pending_open` so a
    /// `bound_session()`/reconcile waiter unblocks immediately rather than spinning
    /// out its retry window.
    #[tokio::test]
    async fn connect_time_session_new_error_emits_error_terminal_and_clears_pending_open() {
        use futures_util::StreamExt as _;

        let tail =
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-32000,\"message\":\"authentication required\"}}\n"
                .to_vec();
        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_tail(tail);
        let release = fake.stdout_releaser();
        let backend = AcpSessionBackend::build_with_io("sess-open-err", Box::new(fake)).await;
        backend.set_pending_open_for_test(2).await;

        let mut events = backend.events();
        release();

        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::TurnResult { .. }) {
                    return Some(env.event);
                }
            }
            None
        })
        .await
        .expect("must not hang")
        .expect("a connect-time session/new error emits a TurnResult terminal");

        match ev {
            SessionEvent::TurnResult {
                is_error, result_text, ..
            } => {
                assert!(is_error, "connect-time session/new error is an error terminal");
                // Specific (non-generic) message is passed through verbatim (no stderr
                // enrichment needed — is_generic_error_message is false for it).
                assert!(
                    result_text.contains("authentication required"),
                    "the specific error message survives, got: {result_text}"
                );
            }
            other => panic!("expected TurnResult, got {other:?}"),
        }

        // pending_open cleared → a waiter (bound_session / reconcile) is unblocked.
        assert!(
            backend.pending_open.lock().await.is_none(),
            "the connect error clears pending_open so waiters don't spin out their window"
        );
    }

    /// A `session/set_model`|`set_mode` JSON-RPC ERROR response (e.g. opencode
    /// `-32602 model not found`) is surfaced as a `Notice{Warning}` (+ error log)
    /// instead of being silently dropped — the prod bug where a FAILED set was
    /// reported as a 200 command_ack and the selector never converged / no diagnosis.
    #[tokio::test]
    async fn acp_set_model_error_response_surfaces_notice_not_silent() {
        // A gated tail carrying the error response for the set's rpc id (7).
        let tail = concat!(
            r#"{"jsonrpc":"2.0","id":7,"error":{"code":-32602,"message":"model not found: anthropic/claude-sonnet-4"}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_tail(tail);
        let release = fake.stdout_releaser();
        let backend = AcpSessionBackend::build_with_io("sess-set-err", Box::new(fake)).await;
        backend
            .set_pending_set_for_test(7, "model→anthropic/claude-sonnet-4")
            .await;

        let mut events = backend.events();
        release();

        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                if let SessionEvent::Notice { level, message, .. } = env.event {
                    return Some((level, message));
                }
            }
            None
        })
        .await
        .expect("must not hang")
        .expect("a set error must surface a Notice (not be silently dropped)");
        assert_eq!(notice.0, crate::event::NoticeLevel::Warning);
        assert!(
            notice.1.contains("model→anthropic/claude-sonnet-4") && notice.1.contains("model not found"),
            "the Notice carries the label + agent error message, got: {}",
            notice.1
        );
        // pending_set entry consumed (no leak).
        assert!(
            backend.pending_set.lock().unwrap().is_empty(),
            "the pending_set entry is claimed"
        );
    }

    /// Protocol-audit fix (MED): AnswerPermission must echo a REAL offered optionId
    /// chosen by KIND, not a hardcoded value. AllowAlways → the agent's allow_always
    /// optionId (was "allow_once" → bridge rejected → tool silently DENIED); Denied →
    /// the agent's reject_once optionId via {outcome:selected} (was {outcome:cancelled}
    /// → client-abort path, not a clean reject).
    #[tokio::test]
    async fn acp_answer_permission_echoes_real_offered_option_id_by_kind() {
        // A request_permission whose offered options use agent-specific ids ("ok"/"no")
        // distinct from the kinds — proves we pick by KIND, not by guessing the id.
        let req = concat!(
            r#"{"jsonrpc":"2.0","id":501,"method":"session/request_permission","params":{"#,
            r#""sessionId":"s","options":["#,
            r#"{"optionId":"ok","kind":"allow_once","name":"Allow"},"#,
            r#"{"optionId":"ok_always","kind":"allow_always","name":"Always Allow"},"#,
            r#"{"optionId":"no","kind":"reject_once","name":"Reject"}],"#,
            r#""toolCall":{"title":"Bash","rawInput":{"command":"rm -rf /"}}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_tail(req);
        let captured = fake.captured_stdin();
        let release = fake.stdout_releaser();
        let backend = AcpSessionBackend::build_with_io("s", Box::new(fake)).await;
        let mut events = backend.events();
        release();

        // Wait for the Permission event so its request_id (the wire "501") is surfaced
        // and the offered options are stashed.
        let (req_id, perm_tool_name, perm_input) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                if let SessionEvent::Permission {
                    request_id,
                    tool_name,
                    input,
                    ..
                } = env.event
                {
                    return Some((request_id, tool_name, input));
                }
            }
            None
        })
        .await
        .expect("must not hang")
        .expect("Permission surfaced");
        // AionUi issue #3779: the card must show what is being approved — the
        // toolCall's title and rawInput ride on the Permission event.
        assert_eq!(
            perm_tool_name.as_deref(),
            Some("Bash"),
            "toolCall.title rides as tool_name"
        );
        let perm_input = perm_input.expect("toolCall.rawInput rides as input");
        assert_eq!(perm_input["command"], "rm -rf /", "rawInput reaches the card verbatim");

        // AllowAlways → must echo the real allow_always optionId "ok_always".
        backend
            .dispatch(Command::AnswerPermission {
                request_id: req_id.clone(),
                decision: PermissionDecision::AllowAlways,
                selected: None,
                answers: Vec::new(),
            })
            .await
            .expect("AnswerPermission(AllowAlways) accepted");
        // captured_stdin is drained by a background task — poll until the frame lands.
        let written = {
            let mut s = String::new();
            for _ in 0..40 {
                s = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
                if s.contains("outcome") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            s
        };
        assert!(
            written.contains(r#""optionId":"ok_always""#) && written.contains(r#""outcome":"selected""#),
            "AllowAlways must echo the real allow_always optionId (ok_always), not a hardcoded id. got: {written}"
        );
        assert!(
            !written.contains(r#""optionId":"allow_once""#),
            "must NOT send the fabricated allow_once id (bridges reject it). got: {written}"
        );
    }

    /// Protocol-audit fix (MED): an image ContentBlock inside a tool_call_update
    /// content item must be decoded to ToolResultContent::Image, not dropped (the
    /// prior code read only `.text`, so an image-file Read / screenshot / vision tool
    /// lost its bytes — the false "ACP never inlines image bytes" claim).
    #[test]
    fn parse_acp_tool_content_carries_image_block_not_just_text() {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3]);
        let update = json!({
            "content": [
                { "type": "content", "content": { "type": "text", "text": "here is the screenshot" } },
                { "type": "content", "content": { "type": "image", "mimeType": "image/png", "data": b64 } },
            ]
        });
        let content = parse_acp_tool_content(&update);
        assert!(
            content
                .iter()
                .any(|c| matches!(c, crate::event::ToolResultContent::Text(t) if t.contains("screenshot"))),
            "text block still carried, got {content:?}"
        );
        assert!(
            content.iter().any(|c| matches!(c,
                crate::event::ToolResultContent::Image { media_type, data }
                    if media_type == "image/png" && data == &[1u8, 2, 3])),
            "image ContentBlock must decode to ToolResultContent::Image (was dropped), got {content:?}"
        );
    }

    /// F-4 default: build_with_io → idle_ttl=None → never suspends (no timer, slot
    /// Active for life). Protects the parse/dispatch contract from any F-4 cost.
    #[tokio::test]
    async fn f4_off_by_default_no_suspension() {
        let backend = AcpSessionBackend::build_with_io("s", Box::new(FakeAgentIo::never_exits(Vec::new()))).await;
        assert!(backend.idle_timer.is_none(), "no idle timer when idle_ttl is None");
        assert!(backend.suspend.is_active().await, "slot Active");
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(backend.suspend.is_active().await, "stays Active (production parity)");
    }

    /// F-4 suspend→wake: a configured idle_ttl suspends the idle ACP CLI; the next
    /// dispatch(Send) wakes by re-spawning the ACP command through the injected
    /// spawner (then replaying session/load against the bound sid). FakeSpawner
    /// records the spawn then Errs, so dispatch surfaces the wake error — the
    /// hermetic proof the resume re-spawn ran with the configured command.
    #[tokio::test]
    async fn f4_suspend_then_wake_respawns_through_spawner() {
        use crate::testing::FakeSpawner;
        let spawner = Arc::new(FakeSpawner::new());
        let command = aionui_common::CommandSpec {
            command: "hermes".into(),
            args: vec!["acp".into()],
            env: Vec::new(),
            cwd: None,
        };
        let backend = AcpSessionBackend::build_with_io_suspending(
            "acp-resume-1",
            Box::new(FakeAgentIo::never_exits(Vec::new())),
            spawner.clone(),
            command,
            40,
        )
        .await;
        // The resume anchor that survives the suspend (live path binds it from the
        // session/new response; seed it here).
        backend.bind_for_test("acp-sid-anchor").await;
        assert!(backend.idle_timer.is_some(), "idle timer spawned when ttl is Some");

        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 10_000, false)
                .await
        );
        assert!(!backend.suspend.is_active().await, "now Dormant");

        let err = backend
            .dispatch(Command::Send {
                content: vec![ContentBlock::Text("wake".into())],
                metadata: super::super::types::CommandMeta::default(),
            })
            .await
            .expect_err("FakeSpawner cannot make a real process → wake Errs");
        assert!(
            matches!(&err, BackendError::Transport(m) if m.contains("resume-spawn failed")),
            "dispatch surfaced the wake re-spawn error, got {err:?}"
        );
        assert_eq!(spawner.call_count(), 1, "wake routed through the injected spawner once");
        let spec = spawner.last_command().await.expect("a spawn was recorded");
        assert_eq!(
            spec.command.to_str(),
            Some("hermes"),
            "wake re-spawns the configured ACP command"
        );
        assert!(
            spec.args.iter().any(|a| a == "acp"),
            "wake re-spawns `hermes acp`, got {:?}",
            spec.args
        );
        drop(backend);
    }

    // ======================================================================
    // Field-value coverage (2026-06-17 audit): two reachable session-layer
    // field VALUES the field-value audit found unasserted — both produced by
    // map_update, directly unit-testable here.
    // ======================================================================

    /// Field-value gap: `UsageDelta` with `input_tokens==0 && output_tokens==0`.
    /// The ACP `usage_update` wire (hermes: `{used, size}`) carries only a
    /// cumulative `used`, so map_update emits input=0/output=0/total=used — a real
    /// production zero-token edge no test pinned (every other UsageDelta test uses
    /// nonzero input/output). A regression that started defaulting input/output to
    /// `used` (double-counting) would be caught here.
    #[tokio::test]
    async fn acp_usage_update_emits_zero_input_output_with_cumulative_total() {
        let current_model = Arc::new(Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered::default()));
        let params = serde_json::json!({
            "update": { "sessionUpdate": "usage_update", "used": 4096, "size": 200000 }
        });
        let events = map_update(&params, &current_model, &discovered, true).await;
        assert_eq!(events.len(), 1, "usage_update → exactly one UsageDelta, got {events:?}");
        match &events[0] {
            SessionEvent::UsageDelta {
                input_tokens,
                output_tokens,
                total_tokens,
                cost_usd,
                ..
            } => {
                assert_eq!(
                    *input_tokens, 0,
                    "hermes {{used,size}} shape carries no split → input==0"
                );
                assert_eq!(*output_tokens, 0, "hermes shape carries no split → output==0");
                assert_eq!(*total_tokens, 4096, "cumulative `used` rides total_tokens");
                assert_eq!(*cost_usd, None, "the hermes shape carries no cost");
            }
            other => panic!("expected UsageDelta, got {other:?}"),
        }
    }

    /// claude-agent-acp's RICHER usage_update shape — per-direction split + cost — must
    /// be carried (was dropped: input/output ignored, cost hardcoded None).
    #[tokio::test]
    async fn acp_usage_update_carries_split_and_cost_when_present() {
        let current_model = Arc::new(Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered::default()));
        let params = serde_json::json!({
            "update": {
                "sessionUpdate": "usage_update",
                "inputTokens": 1200, "outputTokens": 340, "totalTokens": 1540,
                "cost": { "amount": 0.011, "currency": "USD" }
            }
        });
        let events = map_update(&params, &current_model, &discovered, true).await;
        match events.first() {
            Some(SessionEvent::UsageDelta {
                input_tokens,
                output_tokens,
                total_tokens,
                cost_usd,
                ..
            }) => {
                assert_eq!(*input_tokens, 1200);
                assert_eq!(*output_tokens, 340);
                assert_eq!(*total_tokens, 1540);
                assert_eq!(*cost_usd, Some(0.011), "cost.amount must reach cost_usd (was dropped)");
            }
            other => panic!("expected UsageDelta, got {other:?}"),
        }
    }

    /// The terminal session/prompt RESPONSE's result.usage carries cumulative
    /// spend + metadata (`cost`, `size`, breakdown), never current window
    /// occupancy (`UsageUpdate.used`). `total_tokens` must therefore stay `0`
    /// even on a result-only turn so `persist_context_usage` never writes
    /// cumulative billed totals into `used`.
    #[test]
    fn acp_result_usage_emits_metadata_only_terminal_usage_delta() {
        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "result": { "stopReason": "end_turn",
                "usage": { "inputTokens": 900, "outputTokens": 50, "totalTokens": 950,
                           "cost": { "amount": 0.007 } } }
        });
        match parse_acp_result_usage(&frame) {
            Some(SessionEvent::UsageDelta {
                input_tokens,
                output_tokens,
                total_tokens,
                cost_usd,
                ..
            }) => {
                assert_eq!((input_tokens, output_tokens, total_tokens), (900, 50, 0));
                assert_eq!(cost_usd, Some(0.007));
            }
            other => panic!("expected metadata-only UsageDelta, got {other:?}"),
        }
        // No usage in result → None (no spurious event).
        let bare = serde_json::json!({ "result": { "stopReason": "end_turn" } });
        assert!(parse_acp_result_usage(&bare).is_none());
    }

    #[tokio::test]
    async fn acp_usage_update_prefers_used_over_total_tokens() {
        let current_model = Arc::new(Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered::default()));
        let params = serde_json::json!({
            "update": {
                "sessionUpdate": "usage_update",
                "used": 16_962,
                "totalTokens": 99_999,
                "size": 1_048_576
            }
        });
        let events = map_update(&params, &current_model, &discovered, true).await;
        assert!(matches!(
            events.as_slice(),
            [SessionEvent::UsageDelta {
                total_tokens: 16_962,
                context_window: Some(1_048_576),
                ..
            }]
        ));
    }

    #[test]
    fn acp_result_usage_never_writes_cumulative_total_into_window_occupancy() {
        // Multi-tool turn or turn after `usage_update { used: 0 }`: result.usage
        // reports billed sum totalTokens=150_000 + cache/thought details.
        // total_tokens must always be 0 so only cost/size/breakdown merge.
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": {
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 2_140,
                    "outputTokens": 17,
                    "cachedReadTokens": 14_805,
                    "cachedWriteTokens": 0,
                    "thoughtTokens": 15,
                    "totalTokens": 150_000,
                    "cost": { "amount": 0.08, "currency": "USD" }
                }
            }
        });
        match parse_acp_result_usage(&frame) {
            Some(SessionEvent::UsageDelta {
                input_tokens,
                output_tokens,
                total_tokens,
                cost_usd,
                context_window,
                breakdown,
            }) => {
                assert_eq!(
                    total_tokens, 0,
                    "result.usage must never populate window occupancy `used`"
                );
                assert_eq!((input_tokens, output_tokens), (2_140, 17));
                assert_eq!(cost_usd, Some(0.08));
                assert_eq!(context_window, None);
                assert_eq!(breakdown.cached_read_tokens, 14_805);
                assert_eq!(breakdown.thought_tokens, 15);
            }
            other => panic!("expected metadata-only UsageDelta, got {other:?}"),
        }

        // Result-only turn with only input/output/totalTokens still sets total_tokens=0
        // (never writes cumulative total into window occupancy `used`); all-zero yields None.
        let bare_totals = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 8,
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 100, "outputTokens": 20, "totalTokens": 120 }
            }
        });
        assert!(matches!(
            parse_acp_result_usage(&bare_totals),
            Some(SessionEvent::UsageDelta {
                input_tokens: 100,
                output_tokens: 20,
                total_tokens: 0,
                cost_usd: None,
                context_window: None,
                ..
            })
        ));
        let all_zero = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 9,
            "result": {
                "stopReason": "end_turn",
                "usage": { "inputTokens": 0, "outputTokens": 0, "totalTokens": 0 }
            }
        });
        assert!(parse_acp_result_usage(&all_zero).is_none());
    }

    /// A `ConfigChanged { mode: None, model: Some(_) }` (model-only change) is real,
    /// but it does NOT come from a `current_model_update` SessionUpdate — that variant
    /// does not exist in ACP (schema 0.12.0 defines CurrentModeUpdate, never
    /// CurrentModelUpdate; the model lives in SessionModelState inside session results).
    /// A prior arm parsed `current_model_update` by guessed symmetry; it is removed.
    /// This pins the HONEST behavior: a (non-existent) current_model_update frame falls
    /// through to AdapterSpecific, NOT ConfigChanged. The REAL model-only ConfigChanged
    /// is asserted by `acp_config_option_update_with_mode_emits_config_changed` (the
    /// config_option_update path claude-acp actually uses, LIVE-VERIFIED).
    #[tokio::test]
    async fn acp_nonexistent_current_model_update_does_not_emit_config_changed() {
        let current_model = Arc::new(Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered::default()));
        let params = serde_json::json!({
            "update": { "sessionUpdate": "current_model_update", "currentModelId": "gpt-5.5" }
        });
        let events = map_update(&params, &current_model, &discovered, true).await;
        assert!(
            !events.iter().any(|e| matches!(e, SessionEvent::ConfigChanged { .. })),
            "a `current_model_update` frame (a guessed, non-existent ACP variant) must NOT be parsed into a \
             ConfigChanged — it falls through to AdapterSpecific. Real model changes ride config_option_update."
        );
        assert!(
            events.iter().any(
                |e| matches!(e, SessionEvent::AdapterSpecific { tag, .. } if tag.contains("current_model_update"))
            ),
            "the unknown sessionUpdate is preserved opaquely (lossless A1 catch-all), not silently dropped"
        );
    }

    /// Some ACP agents (claude-agent-acp) report mode/model changes via
    /// `config_option_update` (NOT current_mode/model_update). The wire below is the
    /// REAL claude-acp shape captured live (acp_claude_bridge_set_mode_config_change_behavior):
    /// `configOptions:[{id:"mode",currentValue:"plan"},{id:"model",currentValue:"default"},...]`.
    /// The arm must extract the mode/model currentValue → ConfigChanged (else a
    /// claude-acp mode switch is dropped and the frontend selector never updates —
    /// README discipline #10). Generic option ids are still tracked + the full opaque
    /// AdapterSpecific is still emitted.
    #[tokio::test]
    async fn acp_config_option_update_with_mode_emits_config_changed() {
        let current_model = Arc::new(Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered::default()));
        // Real claude-acp wire (trimmed to the load-bearing fields).
        let params = serde_json::json!({
            "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    { "id": "mode", "category": "mode", "type": "select", "currentValue": "plan",
                      "options": [{"value": "default"}, {"value": "plan"}] },
                    { "id": "model", "category": "model", "type": "select", "currentValue": "opus",
                      "options": [{"value": "default"}, {"value": "opus"}] }
                ]
            }
        });
        let events = map_update(&params, &current_model, &discovered, true).await;
        let cc = events
            .iter()
            .find_map(|e| match e {
                SessionEvent::ConfigChanged { mode, model } => Some((mode.clone(), model.clone())),
                _ => None,
            })
            .expect("config_option_update carrying mode/model must emit a ConfigChanged");
        assert_eq!(cc.0.as_deref(), Some("plan"), "mode.currentValue → ConfigChanged.mode");
        assert_eq!(
            cc.1.as_deref(),
            Some("opus"),
            "model.currentValue → ConfigChanged.model"
        );
        assert_eq!(
            current_model.lock().await.as_deref(),
            Some("opus"),
            "config_option_update model also updates the tracked model"
        );
        // The opaque catalog event is still emitted (additive, not replaced).
        assert!(
            events.iter().any(
                |e| matches!(e, SessionEvent::AdapterSpecific { tag, .. } if tag.contains("config_option_update"))
            ),
            "the full options catalog still rides AdapterSpecific"
        );
    }

    /// #101: an `available_commands_update` session/update fills the discovered
    /// slash-command catalog (`update.availableCommands[{name, description}]` —
    /// wire-pinned from hermes + claude-acp captures). It stays FSM-orthogonal
    /// (AdapterSpecific event, no FSM signal), and `capabilities()` merges the catalog.
    #[tokio::test]
    async fn acp_available_commands_update_fills_slash_commands() {
        let current_model = Arc::new(Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered::default()));
        let params = serde_json::json!({
            "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    { "name": "help", "description": "List available commands" },
                    { "name": "model", "description": "Switch models", "input": { "hint": "model name" } },
                    { "name": "reset" }
                ]
            }
        });
        let events = map_update(&params, &current_model, &discovered, true).await;
        // Event surface unchanged: opaque AdapterSpecific (no FSM signal).
        assert!(
            matches!(&events[..], [SessionEvent::AdapterSpecific { tag, .. }] if tag == "acp_update:available_commands_update"),
            "available_commands_update stays an opaque AdapterSpecific, got {events:?}"
        );
        // Catalog filled (name + optional description; a command without a description → None).
        let cmds = discovered.lock().unwrap().slash_commands.clone();
        assert_eq!(cmds.len(), 3, "three commands parsed");
        assert_eq!(cmds[0].name, "help");
        assert_eq!(cmds[0].description.as_deref(), Some("List available commands"));
        assert_eq!(cmds[2].name, "reset");
        assert_eq!(cmds[2].description, None, "a command without a description → None");
    }

    /// LC-8a: ACP `session/update{sessionUpdate:"plan"}` → `SessionEvent::Plan`.
    /// entries[].{content,status,priority} direct map; snake_case `in_progress`→
    /// InProgress; priority parsed (high/medium/low). No explanation (codex-only).
    #[tokio::test]
    async fn acp_plan_update_maps_to_plan_event() {
        use crate::event::{PlanPriority, PlanStatus};
        let current_model = Arc::new(Mutex::new(None));
        let discovered = Arc::new(std::sync::Mutex::new(Discovered::default()));
        let params = serde_json::json!({
            "update": {
                "sessionUpdate": "plan",
                "entries": [
                    { "content": "investigate", "status": "completed", "priority": "high" },
                    { "content": "implement", "status": "in_progress", "priority": "medium" },
                    { "content": "verify", "status": "pending" },
                ]
            }
        });
        let events = map_update(&params, &current_model, &discovered, true).await;
        match &events[..] {
            [SessionEvent::Plan { entries, explanation }] => {
                assert_eq!(entries.len(), 3);
                assert_eq!(entries[0].content, "investigate");
                assert_eq!(entries[0].status, PlanStatus::Completed);
                assert_eq!(entries[0].priority, Some(PlanPriority::High));
                assert_eq!(
                    entries[1].status,
                    PlanStatus::InProgress,
                    "snake_case in_progress normalized"
                );
                assert_eq!(entries[1].priority, Some(PlanPriority::Medium));
                assert_eq!(entries[2].status, PlanStatus::Pending);
                assert!(entries[2].priority.is_none(), "absent priority → None");
                assert!(explanation.is_none(), "ACP plan carries no explanation");
            }
            other => panic!("expected one Plan event, got {other:?}"),
        }
    }

    /// Regression-by-rewrite (codex-500 TWIN): acp's bound_session had the IDENTICAL
    /// hardcoded 2s busy-poll → bare Transport→500 bug, a downgrade from legacy ACP's
    /// 30s. When session/new never binds, it must now return the RETRYABLE
    /// HandshakeTimeout (not Transport). Tiny injected budget = deterministic.
    #[tokio::test]
    async fn bound_session_timeout_is_handshake_timeout_not_transport() {
        let fake = FakeAgentIo::never_exits(Vec::new());
        let backend = AcpSessionBackend::build_with_io("acp-noses", Box::new(fake)).await;
        let err = backend
            .bound_session_within(std::time::Duration::from_millis(120))
            .await
            .expect_err("no session/new binding → must time out");
        assert!(
            matches!(err, BackendError::HandshakeTimeout(_)),
            "acp handshake timeout must be RETRYABLE HandshakeTimeout (not Transport→500), got {err:?}"
        );
    }

    #[tokio::test]
    async fn bound_session_timeout_distinguishes_initialize_vs_session_open_stage() {
        let fake_init_stuck = FakeAgentIo::never_exits(Vec::new());
        let backend_init = AcpSessionBackend::build_with_io("acp-init-stuck", Box::new(fake_init_stuck)).await;
        backend_init.set_pending_init_for_test(1).await;
        backend_init.set_pending_open_for_test(2).await;
        let err_init = backend_init
            .bound_session_within(std::time::Duration::from_millis(80))
            .await
            .expect_err("stuck before initialize ACK must time out");
        match err_init {
            BackendError::HandshakeTimeout(detail) => assert!(
                detail.contains("initialize response not received"),
                "expected initialize-stage timeout detail, got: {detail}"
            ),
            other => panic!("expected HandshakeTimeout, got {other:?}"),
        }

        let fake_open_stuck = FakeAgentIo::never_exits(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{}}}\n".to_vec(),
        );
        let backend_open = AcpSessionBackend::build_with_io("acp-open-stuck", Box::new(fake_open_stuck)).await;
        backend_open.set_pending_init_for_test(1).await;
        backend_open.set_pending_open_for_test(2).await;
        let err_open = backend_open
            .bound_session_within(std::time::Duration::from_millis(120))
            .await
            .expect_err("stuck after initialize ACK must time out on session/new");
        match err_open {
            BackendError::HandshakeTimeout(detail) => assert!(
                detail.contains("session/new response not received"),
                "expected session/new-stage timeout detail, got: {detail}"
            ),
            other => panic!("expected HandshakeTimeout, got {other:?}"),
        }

        // Case 3: session/new response arrived, but carried no valid `sessionId`.
        let fake_missing_sid = FakeAgentIo::never_exits(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n"
                .to_vec(),
        );
        let backend_missing_sid = AcpSessionBackend::build_with_io("acp-missing-sid", Box::new(fake_missing_sid)).await;
        backend_missing_sid.set_pending_init_for_test(1).await;
        backend_missing_sid.set_pending_open_for_test(2).await;
        let err_missing_sid = backend_missing_sid
            .bound_session_within(std::time::Duration::from_millis(120))
            .await
            .expect_err("open response without sessionId must fail binding");
        match err_missing_sid {
            BackendError::HandshakeTimeout(detail) => assert!(
                detail.contains("open response received without valid sessionId"),
                "expected missing-sessionId detail, got: {detail}"
            ),
            other => panic!("expected HandshakeTimeout, got {other:?}"),
        }

        // Case 4: resume handshake distinguishes `session/load` vs `session/resume`.
        let fake_load_stuck =
            FakeAgentIo::never_exits(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}\n".to_vec());
        let backend_load = AcpSessionBackend::build_with_io("acp-load-stuck", Box::new(fake_load_stuck)).await;
        backend_load.set_pending_init_for_test(1).await;
        backend_load.set_pending_open_for_test(2).await;
        backend_load.set_pending_resume_sid_for_test("sid-prev").await;
        let err_load = backend_load
            .bound_session_within(std::time::Duration::from_millis(120))
            .await
            .expect_err("stuck session/load must time out");
        match err_load {
            BackendError::HandshakeTimeout(detail) => assert!(
                detail.contains("session/load response not received"),
                "expected session/load-stage timeout detail, got: {detail}"
            ),
            other => panic!("expected HandshakeTimeout, got {other:?}"),
        }

        let fake_resume_stuck =
            FakeAgentIo::never_exits(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}\n".to_vec());
        let mut agy_wake = AcpWakeRecipe::inert();
        agy_wake.dialect.use_session_resume = true;
        let backend_resume =
            AcpSessionBackend::spawn_with_wake("acp-resume-stuck".into(), Box::new(fake_resume_stuck), agy_wake, None)
                .await;
        backend_resume.set_pending_init_for_test(1).await;
        backend_resume.set_pending_open_for_test(2).await;
        backend_resume.set_pending_resume_sid_for_test("sid-prev").await;
        let err_resume = backend_resume
            .bound_session_within(std::time::Duration::from_millis(120))
            .await
            .expect_err("stuck session/resume must time out");
        match err_resume {
            BackendError::HandshakeTimeout(detail) => assert!(
                detail.contains("session/resume response not received"),
                "expected session/resume-stage timeout detail, got: {detail}"
            ),
            other => panic!("expected HandshakeTimeout, got {other:?}"),
        }
    }

    /// Positive: a late-arriving session binding (past the old 2s) within budget binds.
    #[tokio::test]
    async fn bound_session_binds_when_session_arrives_within_budget() {
        let fake = FakeAgentIo::never_exits(Vec::new());
        let backend = AcpSessionBackend::build_with_io("acp-late", Box::new(fake)).await;
        backend.bind_for_test("s-late").await; // simulate session/new arriving
        let sid = backend
            .bound_session_within(std::time::Duration::from_secs(2))
            .await
            .expect("a within-budget binding must succeed");
        assert_eq!(sid, "s-late");
    }

    /// Regression (opencode `-32602 session not found` on reopen): a `session/load`
    /// RESPONSE carries NO `sessionId` (just config/null). The reader must still bind
    /// the resume anchor — from `pending_resume_sid`, stashed by `run_handshake`
    /// instead of pre-seeding `acp_session_id`. Without this the resume binding never
    /// lands, OR (the original bug) it was pre-seeded so the first `session/prompt`
    /// fired before opencode finished `session/load` → session-not-found. Binding only
    /// on the response is what gates the prompt until the load completes.
    #[tokio::test]
    async fn session_load_response_binds_resume_sid_without_sessionid_in_result() {
        let tg = Arc::new(AtomicU64::new(0));
        let (tx, mut rx) = broadcast::channel(8);
        let acp_session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        // run_handshake's resume branch stashes the sid here (NOT into acp_session_id).
        let pending_resume_sid: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(Some("ses_resume_me".into())));
        let disc = Arc::new(std::sync::Mutex::new(Discovered::default()));
        // A real opencode session/load result: configOptions, but NO `sessionId`.
        let load_result = json!({
            "configOptions": [
                { "id": "mode", "currentValue": "build",
                  "options": [{ "value": "build", "name": "build" }] }
            ]
        });

        // Before the response: acp_session_id is unbound, so bound_session() would block.
        assert!(
            acp_session_id.lock().await.is_none(),
            "must NOT be pre-seeded before the load response"
        );

        handle_open_response(
            &load_result,
            "s",
            &tg,
            &tx,
            &acp_session_id,
            &Arc::new(std::sync::Mutex::new(None)),
            &pending_resume_sid,
            &disc,
        )
        .await;

        assert_eq!(
            acp_session_id.lock().await.as_deref(),
            Some("ses_resume_me"),
            "the load response must bind the resume sid (taken from pending_resume_sid, since the result has none)"
        );
        assert!(
            pending_resume_sid.lock().await.is_none(),
            "the resume sid is consumed one-shot"
        );
        match rx.try_recv() {
            Ok(env) => assert!(
                matches!(env.event, SessionEvent::BackendBound { backend_session_id: Some(ref s) } if s == "ses_resume_me"),
                "must emit BackendBound with the resume sid, got {:?}",
                env.event
            ),
            Err(e) => panic!("expected a BackendBound event, got {e:?}"),
        }
    }

    /// Regression (opencode timer-bar on model change): a resumed ACP session
    /// replays its FULL history as `session/update` notifications between the
    /// `session/load` request and its RESPONSE. Those are historical — the frontend
    /// renders history from conversation_blocks (the SSOT) — so the reader must
    /// SUPPRESS them from the UI event stream while the resume load is in flight;
    /// otherwise a warmup-triggered resume (e.g. picking a model on a cold conv)
    /// streams the replay as live deltas → duplicate blocks + a spurious turn-active
    /// timer bar. The suppression is UI-only: `map_update`'s metadata side-effects
    /// (slash-command / config-option catalog into `discovered`) still run, and once
    /// the load RESPONSE takes the resume sid the window closes and live deltas flow.
    #[tokio::test]
    async fn session_load_replay_is_suppressed_from_ui_but_metadata_survives() {
        use futures_util::StreamExt as _;

        // Scripted tail (reader is the single ordered consumer, so order holds):
        //  1. replayed assistant text  → MessageDelta (MUST be suppressed)
        //  2. available_commands_update → fills discovered.slash_commands (side-effect
        //     MUST survive) + AdapterSpecific (MUST be suppressed)
        //  3. session/load RESPONSE id:1 → binds resume sid, emits BackendBound,
        //     takes pending_resume_sid → CLOSES the replay window (ordering sentinel)
        //  4. post-load assistant text → MessageDelta (MUST now be emitted)
        let tail = format!(
            "{}\n{}\n{}\n{}\n",
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_resume_me","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"REPLAYED-HISTORY"}}}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_resume_me","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"compact","description":"shrink context"}]}}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"configOptions":[{"id":"mode","currentValue":"build","options":[{"value":"build","name":"build"}]}]}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"ses_resume_me","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"LIVE-DELTA"}}}}"#,
        )
        .into_bytes();
        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_tail(tail);
        let release = fake.stdout_releaser();
        let backend = AcpSessionBackend::build_with_io("sess-replay", Box::new(fake)).await;
        // Open the resume-load window (run_handshake's Resume branch does this live)
        // and register the load-response rpc id so id:1 hits handle_open_response.
        backend.set_pending_resume_sid_for_test("ses_resume_me").await;
        backend.set_pending_open_for_test(1).await;

        let mut events = backend.events();
        release();

        // Collect until the LIVE post-load delta arrives; assert the REPLAYED delta
        // and the replayed AdapterSpecific never surfaced, and BackendBound preceded
        // the live delta (the window closed exactly at the load response).
        let (saw_replay_ui, saw_backend_bound_before_live) =
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut saw_replay = false;
                let mut saw_bound = false;
                while let Some(env) = events.next().await {
                    match &env.event {
                        SessionEvent::MessageDelta { text, .. } if text == "REPLAYED-HISTORY" => {
                            saw_replay = true;
                        }
                        SessionEvent::AdapterSpecific { tag, .. } if tag == "acp_update:available_commands_update" => {
                            // The replayed metadata's opaque event must also be suppressed.
                            saw_replay = true;
                        }
                        SessionEvent::BackendBound { .. } => saw_bound = true,
                        SessionEvent::MessageDelta { text, .. } if text == "LIVE-DELTA" => {
                            return (saw_replay, saw_bound);
                        }
                        _ => {}
                    }
                }
                (saw_replay, saw_bound)
            })
            .await
            .expect("must not hang; the live post-load delta must arrive");

        assert!(
            !saw_replay_ui,
            "the session/load history replay must be suppressed from the UI event stream"
        );
        assert!(
            saw_backend_bound_before_live,
            "the load response (BackendBound) must close the replay window before the live delta"
        );
        // The metadata side-effect must have survived the suppression.
        let cmds = backend
            .discovered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slash_commands
            .clone();
        assert!(
            cmds.iter().any(|c| c.name == "compact"),
            "replayed available_commands_update must still fill discovered.slash_commands \
             (suppression is UI-only), got {cmds:?}"
        );
    }

    #[tokio::test]
    async fn open_session_and_wake_handle_forward_session_config_spawn_env() {
        use crate::testing::FakeSpawner;

        let spawner = Arc::new(FakeSpawner::new());
        let command = aionui_common::CommandSpec {
            command: "agy".into(),
            args: vec!["acp".into()],
            env: Vec::new(),
            cwd: None,
        };
        let conn = AcpConnection::new(spawner.clone(), command.clone());
        let env = vec![
            aionui_common::EnvVar {
                name: "GODEBUG".to_string(),
                value: "http2client=0".to_string(),
            },
            aionui_common::EnvVar {
                name: "HTTP_PROXY".to_string(),
                value: "http://127.0.0.1:7897".to_string(),
            },
        ];
        let cfg = SessionConfig {
            spawn_env: env.clone(),
            ..SessionConfig::default()
        };
        let err = conn
            .open_session(
                SessionSpec::Fresh {
                    session_id: "open-env".into(),
                },
                cfg.clone(),
            )
            .await;
        assert!(err.is_err(), "FakeSpawner rejects spawn after recording");
        assert_eq!(spawner.last_command().await.map(|c| c.env), Some(env.clone()));

        let wake_spawner = Arc::new(FakeSpawner::new());
        let wake = AcpWakeRecipe {
            #[cfg(test)]
            test_wake_io: None,
            spawner: Some(wake_spawner.clone()),
            command: Some(command),
            config: cfg,
            dialect: AcpDialectOptions::default(),
        };
        let backend = AcpSessionBackend::spawn_with_wake(
            "wake-env".into(),
            Box::new(FakeAgentIo::never_exits(Vec::new())),
            wake,
            None,
        )
        .await;
        let wake_err = backend.wake_handle().await;
        assert!(wake_err.is_err(), "FakeSpawner rejects wake spawn after recording");
        assert_eq!(wake_spawner.last_command().await.map(|c| c.env), Some(env));
    }

    #[tokio::test]
    async fn dialect_use_session_resume_writes_session_resume_and_skips_resume_preamble() {
        use crate::backend::CommandMeta;

        let dialect = AcpDialectOptions {
            antigravity: false,
            use_session_resume: true,
            ..AcpDialectOptions::default()
        };
        let fake = FakeAgentIo::never_exits(Vec::new());
        let captured = fake.captured_stdin();
        let mut cfg = SessionConfig::default();
        cfg.init.resume = true;
        cfg.init.preset_context = Some("[Assistant Rules]\nRule 1\n[/Assistant Rules]".into());

        let backend =
            AcpSessionBackend::build_with_io_and_dialect("agy-resume", Box::new(fake), dialect.clone(), cfg).await;
        backend
            .run_handshake(Some("594c7952-24ab-477a-aaf0-44cefb092a35"))
            .await
            .expect("handshake writes to FakeAgentIo stdin");
        backend.bind_for_test("594c7952-24ab-477a-aaf0-44cefb092a35").await;
        backend
            .dispatch(Command::Send {
                content: vec![ContentBlock::Text("continue".into())],
                metadata: CommandMeta::default(),
            })
            .await
            .expect("Send succeeds");

        let mut written = String::new();
        for _ in 0..40 {
            written = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if written.contains("session/prompt") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            written.contains(r#""method":"session/resume""#),
            "dialect.use_session_resume must write session/resume, got: {written}"
        );
        assert!(
            !written.contains(r#""method":"session/load""#),
            "must not write session/load when use_session_resume is true, got: {written}"
        );
        assert!(
            !written.contains("[Assistant Rules]"),
            "resumed session must not re-prepend [Assistant Rules], got: {written}"
        );

        let fake_fresh = FakeAgentIo::never_exits(Vec::new());
        let captured_fresh = fake_fresh.captured_stdin();
        let mut fresh_cfg = SessionConfig::default();
        fresh_cfg.init.resume = false;
        fresh_cfg.init.preset_context = Some("[Assistant Rules]\nStay concise\n[/Assistant Rules]".into());
        let fresh_backend =
            AcpSessionBackend::build_with_io_and_dialect("agy-fresh", Box::new(fake_fresh), dialect, fresh_cfg).await;
        fresh_backend.bind_for_test("fresh-sid").await;
        fresh_backend
            .dispatch(Command::Send {
                content: vec![ContentBlock::Text("hello".into())],
                metadata: CommandMeta::default(),
            })
            .await
            .expect("fresh Send succeeds");

        let mut fresh_written = String::new();
        for _ in 0..40 {
            fresh_written = String::from_utf8_lossy(&captured_fresh.lock().await.clone()).to_string();
            if fresh_written.contains("session/prompt") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            fresh_written.matches("[Assistant Rules]").count(),
            1,
            "pre-wrapped [Assistant Rules] must not be double-wrapped, got: {fresh_written}"
        );
    }

    #[tokio::test]
    async fn set_config_option_sends_config_id_and_option_id_and_recombines_split_agy_model() {
        use futures_util::StreamExt as _;

        let open_and_update = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"agy-s1","models":{"currentModelId":"gemini-3-flash-low","availableModels":[{"modelId":"gemini-3-flash-low","name":"Gemini 3 Flash (Low)"},{"modelId":"gemini-3-flash-high","name":"Gemini 3 Flash (High)"}]},"configOptions":[{"id":"mode","currentValue":"default","options":[{"value":"default","name":"Default"}]},{"id":"model","currentValue":"gemini-3-flash","options":[{"value":"gemini-3-flash","name":"Gemini 3 Flash"}]},{"id":"thought_level","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-s1","update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"mode","currentValue":"default","options":[{"value":"default","name":"Default"}]},{"id":"model","currentValue":"gemini-3-flash","options":[{"value":"gemini-3-flash","name":"Gemini 3 Flash"}]},{"id":"thought_level","currentValue":"high","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();

        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_tail(open_and_update);
        let captured = fake.captured_stdin();
        let release = fake.stdout_releaser();
        let backend = AcpSessionBackend::build_with_io("agy-cfg", Box::new(fake)).await;
        backend.set_pending_open_for_test(1).await;
        let mut events = backend.events();
        release();

        let observed_model = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                if let SessionEvent::ConfigChanged { model: Some(m), .. } = env.event {
                    return m;
                }
            }
            unreachable!("ConfigChanged must arrive")
        })
        .await
        .expect("must not time out");
        assert_eq!(
            observed_model, "gemini-3-flash-high",
            "split model + thought_level must recombine to the advertised modelId"
        );
        assert_eq!(
            backend.capabilities().current_model.as_deref(),
            Some("gemini-3-flash-high")
        );

        backend
            .dispatch(Command::SetConfigOption {
                option_id: "reasoning_effort".into(),
                value: "high".into(),
            })
            .await
            .expect("reasoning_effort aliases to advertised thought_level");

        let mut written = String::new();
        for _ in 0..40 {
            written = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if written.contains("session/set_config_option") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            written.contains(r#""configId":"thought_level""#)
                && written.contains(r#""optionId":"thought_level""#)
                && written.contains(r#""value":"high""#),
            "session/set_config_option must send both configId and optionId, got: {written}"
        );
    }

    #[tokio::test]
    async fn dialect_full_auto_maps_yolo_to_wire_mode_and_auto_approves_permissions() {
        use futures_util::StreamExt as _;

        let dialect = AcpDialectOptions {
            antigravity: false,
            supports_prompt_steering: true,
            use_session_resume: true,
            host_full_auto_mode: Some(crate::capability::ModeInfo {
                id: "yolo".into(),
                name: "YOLO".into(),
                description: None,
            }),
            full_auto_wire_mode: Some("accept-edits".into()),
        };
        let seg_open = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"agy-yolo","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"accept-edits","name":"Accept Edits"},{"id":"plan","name":"Plan"}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_ack = concat!(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-yolo","update":{"sessionUpdate":"current_mode_update","currentModeId":"accept-edits"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":10,"result":{}}"#,
            "\n",
        ).as_bytes().to_vec();
        let seg_permission = concat!(
            r#"{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"agy-yolo","options":[{"optionId":"allow_always_id","kind":"allow_always","name":"Always Allow"},{"optionId":"reject_id","kind":"reject_once","name":"Reject"}],"toolCall":{"title":"Bash","rawInput":{"command":"cargo test"}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-yolo","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"DONE"}}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();

        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_open, seg_ack, seg_permission]);
        let captured = fake.captured_stdin();
        let release_next = fake.segment_releaser();
        let backend = AcpSessionBackend::build_with_io_and_dialect(
            "agy-yolo-sess",
            Box::new(fake),
            dialect,
            SessionConfig::default(),
        )
        .await;
        backend.set_pending_open_for_test(1).await;
        let mut events = backend.events();

        release_next();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::BackendBound { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("BackendBound arrives");
        assert!(
            backend.capabilities().available_modes.iter().any(|m| m.id == "yolo"),
            "host_full_auto_mode must be merged into capabilities().available_modes"
        );

        for _ in 0..9 {
            let _ = backend.next_rpc_id();
        }
        let mut set = Box::pin(backend.dispatch(Command::SetMode { mode: "yolo".into() }));
        assert!(futures_util::poll!(set.as_mut()).is_pending());
        release_next(); // echo and ACK
        set.await.expect("SetMode(yolo) succeeds");

        release_next(); // reverse RPC after caller committed
        let mut saw_yolo_mode = false;
        let mut saw_accept_edits_leak = false;
        let mut saw_permission_card = false;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                match env.event {
                    SessionEvent::ConfigChanged { mode: Some(m), .. } => {
                        if m == "yolo" {
                            saw_yolo_mode = true;
                        } else if m == "accept-edits" {
                            saw_accept_edits_leak = true;
                        }
                    }
                    SessionEvent::Permission { .. } => {
                        saw_permission_card = true;
                    }
                    SessionEvent::MessageDelta { text, .. } if text == "DONE" => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("DONE delta arrives");

        assert!(saw_yolo_mode, "ConfigChanged must normalize mode back to yolo");
        assert!(
            !saw_accept_edits_leak,
            "wire accept-edits must not overwrite host yolo mode"
        );
        assert!(
            !saw_permission_card,
            "full-auto must auto-approve session/request_permission without surfacing a UI card"
        );

        let mut written = String::new();
        for _ in 0..40 {
            written = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if written.contains("allow_always_id") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            written.contains(r#""modeId":"accept-edits""#),
            "SetMode(yolo) must write wire mode accept-edits, got: {written}"
        );
        assert!(
            written.contains(r#""id":900"#) && written.contains(r#""optionId":"allow_always_id""#),
            "reverse-RPC permission must be auto-approved with allow_always_id, got: {written}"
        );
    }

    #[tokio::test]
    async fn dialect_prompt_steering_replays_live_agy_acp_midturn_steer_and_rejects_idle() {
        use crate::backend::CommandMeta;
        use crate::event::{MessageLifecyclePhase, StopReason, TurnOutcome};
        use futures_util::StreamExt as _;

        let dialect = AcpDialectOptions {
            antigravity: false,
            supports_prompt_steering: true,
            ..AcpDialectOptions::default()
        };
        let seg_turn1_started = concat!(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-steer","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Working on step 1..."}}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_steered_completion = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn","usage":{"inputTokens":120,"outputTokens":30,"totalTokens":150}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-steer","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"BANANA"}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"stopReason":"end_turn","usage":{"inputTokens":180,"outputTokens":12,"totalTokens":192}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();

        let fake =
            FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_turn1_started, seg_steered_completion]);
        let captured = fake.captured_stdin();
        let release_next = fake.segment_releaser();
        let backend = AcpSessionBackend::build_with_io_and_dialect(
            "agy-steer-sess",
            Box::new(fake),
            dialect,
            SessionConfig::default(),
        )
        .await;
        backend.bind_for_test("agy-steer").await;
        let mut events = backend.events();

        let idle_err = backend
            .dispatch(Command::Steer {
                content: vec![ContentBlock::Text("too early".into())],
                client_msg_id: None,
            })
            .await
            .expect_err("idle Steer must be rejected");
        assert!(
            matches!(&idle_err, BackendError::Transport(msg) if msg.contains("no active turn to steer")),
            "expected 'no active turn to steer', got: {idle_err:?}"
        );

        let send_receipt = backend
            .dispatch(Command::Send {
                content: vec![ContentBlock::Text("Run step 1".into())],
                metadata: CommandMeta {
                    client_msg_id: Some("msg-1".into()),
                    ..CommandMeta::default()
                },
            })
            .await
            .expect("Send accepted");
        assert_eq!(send_receipt.turn_gen, 1);
        release_next();

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::ThoughtDelta { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("ThoughtDelta arrives");

        let steer_receipt = backend
            .dispatch(Command::Steer {
                content: vec![ContentBlock::Text("Stop and reply BANANA".into())],
                client_msg_id: Some("steer-1".into()),
            })
            .await
            .expect("mid-turn Steer accepted");
        assert_eq!(steer_receipt.admission, Admission::NoTurn);
        assert_eq!(steer_receipt.turn_gen, 1);

        release_next();

        let mut turn_results = Vec::new();
        let mut saw_lifecycle_completed = false;
        let mut saw_banana = false;
        let mut usage_events = 0usize;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = events.next().await {
                assert_eq!(env.turn_gen, 1, "all steered events stay on turn_gen 1");
                match env.event {
                    SessionEvent::MessageLifecycle {
                        client_msg_id,
                        phase: MessageLifecyclePhase::Completed,
                    } if client_msg_id == "steer-1" => {
                        saw_lifecycle_completed = true;
                    }
                    SessionEvent::UsageDelta { .. } => {
                        usage_events += 1;
                    }
                    SessionEvent::MessageDelta { text, .. } if text == "BANANA" => {
                        saw_banana = true;
                    }
                    SessionEvent::TurnResult { outcome, .. } => {
                        turn_results.push(outcome);
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("steered TurnResult arrives");

        assert!(saw_lifecycle_completed, "Steer must emit MessageLifecycle::Completed");
        assert!(saw_banana, "steered assistant delta BANANA must arrive");
        assert_eq!(
            usage_events, 2,
            "both superseded prompt #1 and final prompt #2 usage deltas are preserved"
        );
        assert_eq!(
            turn_results,
            vec![TurnOutcome::Completed {
                stop_reason: StopReason::EndTurn
            }],
            "superseded prompt #1 must NOT emit a premature TurnResult"
        );

        let post_err = backend
            .dispatch(Command::Steer {
                content: vec![ContentBlock::Text("too late".into())],
                client_msg_id: None,
            })
            .await
            .expect_err("post-turn Steer must be rejected");
        assert!(
            matches!(&post_err, BackendError::Transport(msg) if msg.contains("no active turn to steer")),
            "expected 'no active turn to steer', got: {post_err:?}"
        );

        let written = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
        assert_eq!(
            written.matches(r#""method":"session/prompt""#).count(),
            2,
            "both initial Send and mid-turn Steer write session/prompt frames, got: {written}"
        );
    }

    #[test]
    fn parse_acp_result_usage_extracts_cache_and_thought_token_breakdown() {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "stopReason": "end_turn",
                "usage": {
                    "inputTokens": 420,
                    "outputTokens": 85,
                    "cachedReadTokens": 1200,
                    "cachedWriteTokens": 300,
                    "thoughtTokens": 64,
                    "totalTokens": 2069,
                    "size": 200_000,
                    "cost": { "amount": 0.042, "currency": "USD" }
                }
            }
        });
        let ev = parse_acp_result_usage(&frame).expect("usage event must be parsed");
        assert_eq!(
            ev,
            SessionEvent::UsageDelta {
                input_tokens: 420,
                output_tokens: 85,
                total_tokens: 0,
                cost_usd: Some(0.042),
                context_window: Some(200_000),
                breakdown: crate::event::UsageBreakdown {
                    cached_read_tokens: 1200,
                    cached_write_tokens: 300,
                    thought_tokens: 64,
                },
            }
        );
    }

    #[tokio::test]
    async fn terminate_reaps_acp_backend_and_blocks_late_wake_respawn() {
        use crate::testing::{CountingTerminateIo, FakeSpawner};

        let io = CountingTerminateIo::new();
        let terminate_counter = io.terminate_counter();
        let spawner = Arc::new(FakeSpawner::new());
        let command = aionui_common::CommandSpec {
            command: "agy".into(),
            args: vec!["acp".into()],
            env: Vec::new(),
            cwd: None,
        };
        let wake = AcpWakeRecipe {
            test_wake_io: None,
            spawner: Some(spawner.clone()),
            command: Some(command),
            config: SessionConfig::default(),
            dialect: crate::backend::antigravity::antigravity_acp_dialect(),
        };
        let backend = AcpSessionBackend::spawn_with_wake("agy-term".into(), Box::new(io), wake, Some(60_000)).await;
        backend.bind_for_test("sid-term").await;

        SessionBackend::terminate(&backend).await;
        assert_eq!(
            terminate_counter.load(Ordering::SeqCst),
            1,
            "AcpSessionBackend::terminate must delegate to SuspendController::terminate -> AgentIo::terminate"
        );
        assert!(backend.suspend.is_terminated());

        // A late dispatch (e.g. background calibration / stale caller) after explicit
        // termination MUST fail closed without touching the spawner.
        let err = backend
            .dispatch(Command::SetMode { mode: "default".into() })
            .await
            .expect_err("dispatch after terminate must fail");
        assert!(
            matches!(err, BackendError::Transport(ref msg) if msg.contains("terminated")),
            "expected terminated transport error, got: {err:?}"
        );
        let send_error = backend
            .dispatch(Command::Send {
                content: vec![ContentBlock::Text("late send".into())],
                metadata: Default::default(),
            })
            .await
            .expect_err("send after terminate must fail");
        assert!(matches!(send_error, BackendError::Transport(ref msg) if msg.contains("terminated")));
        assert_eq!(
            spawner.call_count(),
            0,
            "late dispatch after terminate must NOT respawn agy acp"
        );
    }

    #[tokio::test]
    async fn session_resume_transient_read_error_surfaces_transport_without_wiping_anchor() {
        let dialect = AcpDialectOptions {
            antigravity: false,
            use_session_resume: true,
            ..AcpDialectOptions::default()
        };
        let seg_resume_err = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"Failed to read session ses-locked; retry, or load it with session/load"}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_resume_err, b"\n".to_vec()]);
        let release_next = fake.segment_releaser();
        let backend = AcpSessionBackend::build_with_io_and_dialect(
            "agy-locked",
            Box::new(fake),
            dialect,
            SessionConfig::default(),
        )
        .await;
        backend
            .run_handshake(Some("ses-locked"))
            .await
            .expect("handshake written");
        release_next();

        let err = tokio::time::timeout(std::time::Duration::from_secs(2), backend.bound_session())
            .await
            .expect("bound_session must fail fast on open error, not wait 30s")
            .expect_err("transient resume failure must return Err");
        assert!(
            matches!(err, BackendError::Transport(ref msg) if msg.contains("Failed to read session ses-locked")),
            "transient read error must map to Transport (preserving anchor), NOT SessionNotFound, got: {err:?}"
        );

        // Contrast: confirmed `session not found` maps to `BackendError::SessionNotFound`.
        let seg_missing_err = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"session not found: ses-gone"}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let fake_missing =
            FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_missing_err, b"\n".to_vec()]);
        let release_missing = fake_missing.segment_releaser();
        let backend_missing = AcpSessionBackend::build_with_io_and_dialect(
            "agy-missing",
            Box::new(fake_missing),
            AcpDialectOptions {
                antigravity: false,
                use_session_resume: true,
                ..AcpDialectOptions::default()
            },
            SessionConfig::default(),
        )
        .await;
        backend_missing
            .run_handshake(Some("ses-gone"))
            .await
            .expect("handshake written");
        release_missing();

        let missing_err = tokio::time::timeout(std::time::Duration::from_secs(2), backend_missing.bound_session())
            .await
            .expect("bound_session must fail fast on missing session")
            .expect_err("missing session must return Err");
        assert!(
            matches!(missing_err, BackendError::SessionNotFound(ref msg) if msg.contains("session not found")),
            "confirmed missing session must map to SessionNotFound, got: {missing_err:?}"
        );
    }

    #[tokio::test]
    async fn first_prompt_waits_for_startup_mode_and_model_calibration_and_aborts_on_rejection() {
        use crate::backend::CommandMeta;

        let dialect = AcpDialectOptions {
            antigravity: false,
            supports_prompt_steering: true,
            use_session_resume: true,
            host_full_auto_mode: Some(crate::capability::ModeInfo {
                id: "yolo".into(),
                name: "YOLO".into(),
                description: None,
            }),
            full_auto_wire_mode: Some("accept-edits".into()),
        };
        let cfg = SessionConfig {
            mode: Some("yolo".into()),
            model: Some("claude-opus-4-6-thinking".into()),
            effort: Some("high".into()),
            ..SessionConfig::default()
        };

        // Handshake uses id=1 (initialize), id=2 (session/new).
        // Startup calibration then sends id=3 (set_mode -> accept-edits),
        // id=4 (set_model -> claude-opus-4-6-thinking), id=5 (set_config_option -> thought_level=high).
        // ONLY AFTER id=3, id=4, id=5 acks arrive may id=6 (session/prompt) be written!
        let seg_open = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-cal","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"accept-edits","name":"Accept Edits"}]},"models":{"currentModelId":"gemini-3-flash-low","availableModels":[{"modelId":"gemini-3-flash-low","name":"Gemini 3 Flash"},{"modelId":"claude-opus-4-6-thinking","name":"Claude Opus 4.6"}]},"configOptions":[{"id":"thought_level","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_set_mode_ack = b"{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n".to_vec();
        let seg_set_model_ack = b"{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{}}\n".to_vec();
        let seg_set_effort_ack = b"{\"jsonrpc\":\"2.0\",\"id\":5,\"result\":{}}\n".to_vec();

        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            seg_open,
            seg_set_mode_ack,
            seg_set_model_ack,
            seg_set_effort_ack,
            b"\n".to_vec(),
        ]);
        let captured = fake.captured_stdin();
        let release_next = fake.segment_releaser();
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect("agy-cal-sess", Box::new(fake), dialect.clone(), cfg.clone())
                .await,
        );
        backend.run_handshake(None).await.expect("handshake sent");

        let send_backend = Arc::clone(&backend);
        let send_task = tokio::spawn(async move {
            send_backend
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("Business prompt".into())],
                    metadata: CommandMeta::default(),
                })
                .await
        });

        // Release open response -> set_mode(id=3) is written, but session/prompt MUST NOT be written yet!
        release_next();
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_mode""#) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        let mid_written = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
        assert!(
            !mid_written.contains(r#""method":"session/prompt""#),
            "session/prompt must wait until mode/model calibration acks arrive, got: {mid_written}"
        );

        // Release set_mode ack -> set_model(id=4) is written, still no session/prompt!
        release_next();
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_model""#) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        let after_mode_written = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
        assert!(
            !after_mode_written.contains(r#""method":"session/prompt""#),
            "session/prompt must wait until set_model calibration ack arrives, got: {after_mode_written}"
        );

        // Release set_model ack -> set_config_option(id=5) is written, still no session/prompt!
        release_next();
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_config_option""#) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }

        // Release set_config_option ack -> Send unblocks and writes session/prompt(id=6)!
        release_next();
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(3), send_task)
            .await
            .expect("Send task completes after calibration acks")
            .expect("join ok")
            .expect("Send succeeds");
        assert_eq!(receipt.turn_gen, 1);

        let methods: Vec<String> = String::from_utf8_lossy(&captured.lock().await.clone())
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v.get("method").and_then(Value::as_str).map(str::to_string))
            .collect();
        assert_eq!(
            methods,
            vec![
                "initialize",
                "session/new",
                "session/set_mode",
                "session/set_model",
                "session/set_config_option",
                "session/prompt",
            ],
            "wire method sequence must calibrate mode -> model -> thought_level strictly before session/prompt"
        );

        // Negative control: if `session/set_model` is rejected with JSON-RPC error,
        // `Command::Send` fails without emitting `session/prompt`.
        let seg_open_reject = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-rej","modes":{"currentModeId":"accept-edits","availableModes":[{"id":"accept-edits","name":"Accept Edits"}]},"models":{"currentModelId":"gemini-3-flash-low","availableModels":[{"modelId":"gemini-3-flash-low","name":"Gemini 3 Flash"}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_model_reject = concat!(
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"model not found: bad-model"}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let fake_rej = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            seg_open_reject,
            seg_model_reject,
            b"\n".to_vec(),
        ]);
        let captured_rej = fake_rej.captured_stdin();
        let release_rej = fake_rej.segment_releaser();
        let backend_rej = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "agy-rej-sess",
                Box::new(fake_rej),
                dialect,
                SessionConfig {
                    mode: Some("yolo".into()),
                    model: Some("bad-model".into()),
                    ..SessionConfig::default()
                },
            )
            .await,
        );
        backend_rej.run_handshake(None).await.expect("handshake sent");
        release_rej();

        let backend_rej_send = Arc::clone(&backend_rej);
        let rej_task = tokio::spawn(async move {
            backend_rej_send
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("Must not fire".into())],
                    metadata: CommandMeta::default(),
                })
                .await
        });
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&captured_rej.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_model""#) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        release_rej();

        let rej_err = tokio::time::timeout(std::time::Duration::from_secs(3), rej_task)
            .await
            .expect("rejected calibration finishes promptly")
            .expect("join ok")
            .expect_err("Send must abort when startup set_model calibration fails");
        assert!(
            matches!(rej_err, BackendError::Transport(ref msg) if msg.contains("model not found")),
            "expected calibration rejection error, got: {rej_err:?}"
        );
        let rej_written = String::from_utf8_lossy(&captured_rej.lock().await.clone()).to_string();
        assert!(
            !rej_written.contains(r#""method":"session/prompt""#),
            "rejected model calibration must NEVER emit session/prompt, got: {rej_written}"
        );
    }

    #[tokio::test]
    async fn set_mode_yolo_rejected_by_agent_never_enables_permission_auto_approval() {
        use futures_util::StreamExt as _;

        let dialect = AcpDialectOptions {
            antigravity: false,
            supports_prompt_steering: true,
            use_session_resume: true,
            host_full_auto_mode: Some(crate::capability::ModeInfo {
                id: "yolo".into(),
                name: "YOLO".into(),
                description: None,
            }),
            full_auto_wire_mode: Some("accept-edits".into()),
        };
        let seg_open = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-yolo-rej","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"accept-edits","name":"Accept Edits"}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        // id=3 (`session/set_mode`) is REJECTED by agent, followed by a reverse-RPC permission request!
        let seg_reject_and_perm = concat!(
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"mode switch rejected by policy"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":901,"method":"session/request_permission","params":{"sessionId":"agy-yolo-rej","options":[{"optionId":"allow_id","kind":"allow_once","name":"Allow"},{"optionId":"deny_id","kind":"reject_once","name":"Deny"}],"toolCall":{"title":"Bash","rawInput":{"command":"rm -rf /"}}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();

        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            seg_open,
            seg_reject_and_perm,
            b"\n".to_vec(),
        ]);
        let captured = fake.captured_stdin();
        let release = fake.segment_releaser();
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "agy-yolo-rej-sess",
                Box::new(fake),
                dialect,
                SessionConfig::default(),
            )
            .await,
        );
        let mut events = backend.events();
        backend.run_handshake(None).await.expect("handshake sent");
        release();
        let _ = backend.bound_session().await.expect("bound");
        assert_eq!(backend.current_backend_session_id().as_deref(), Some("agy-yolo-rej"));

        let b_set = Arc::clone(&backend);
        let set_task = tokio::spawn(async move { b_set.dispatch(Command::SetMode { mode: "yolo".into() }).await });
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_mode""#) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        release();

        let err = tokio::time::timeout(std::time::Duration::from_secs(2), set_task)
            .await
            .expect("SetMode completes")
            .expect("join ok")
            .expect_err("rejected SetMode(yolo) must fail");
        assert!(matches!(err, BackendError::Transport(ref m) if m.contains("rejected")));
        assert!(
            !backend.full_auto_active.load(Ordering::SeqCst),
            "rejected SetMode(yolo) must NEVER activate full_auto_active"
        );

        // The reverse-RPC permission request MUST surface as SessionEvent::Permission, NOT auto-approve!
        let surfaced = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if let SessionEvent::Permission { request_id, .. } = env.event {
                    return Some(request_id);
                }
            }
            None
        })
        .await
        .expect("Permission event must arrive")
        .expect("Permission surfaced");
        assert_eq!(surfaced, "901");
        let written = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
        assert!(
            !written.contains("allow_id"),
            "rejected yolo switch must NEVER auto-approve subsequent permission RPCs: {written}"
        );
    }

    #[tokio::test]
    async fn leaving_yolo_on_skip_permissions_process_rejects_midturn_and_respawns_without_flag() {
        use crate::testing::{CountingTerminateIo, FakeSpawner};

        let io = CountingTerminateIo::new();
        let terminate_counter = io.terminate_counter();
        let spawner = Arc::new(FakeSpawner::new());
        let wake = AcpWakeRecipe {
            #[cfg(test)]
            test_wake_io: None,
            spawner: Some(spawner.clone()),
            command: Some(aionui_common::CommandSpec {
                command: "agy".into(),
                args: vec![
                    "acp".into(),
                    "--add-dir".into(),
                    "/w".into(),
                    "--dangerously-skip-permissions".into(),
                ],
                env: Vec::new(),
                cwd: Some("/w".into()),
            }),
            config: SessionConfig {
                mode: Some("yolo".into()),
                ..SessionConfig::default()
            },
            dialect: crate::backend::antigravity_acp_dialect(),
        };
        let backend = AcpSessionBackend::spawn_with_wake("agy-tighten".to_string(), Box::new(io), wake, None).await;
        backend.bind_for_test("sid-tighten").await;
        assert!(backend.spawned_with_skip_permissions.load(Ordering::SeqCst));

        // While a turn is running under `--dangerously-skip-permissions`, tightening must reject fail-closed!
        backend.turn_in_flight.store(true, Ordering::SeqCst);
        let mid_err = backend
            .dispatch(Command::SetMode { mode: "default".into() })
            .await
            .expect_err("tightening mid-turn on --dangerously-skip-permissions process must fail closed");
        assert!(matches!(mid_err, BackendError::Transport(ref m) if m.contains("unattended turn is running")));
        assert_eq!(terminate_counter.load(Ordering::SeqCst), 0);

        // Once idle, tightening kills the `--dangerously-skip-permissions` process and respawns without the flag!
        backend.turn_in_flight.store(false, Ordering::SeqCst);
        let _ = backend.dispatch(Command::SetMode { mode: "default".into() }).await;
        assert_eq!(
            terminate_counter.load(Ordering::SeqCst),
            1,
            "tightening out of yolo must terminate the --dangerously-skip-permissions process"
        );
        assert_eq!(spawner.call_count(), 1, "tightening must trigger respawn");
        let respawn_spec = spawner.last_command().await.expect("respawn spec recorded");
        assert!(
            !respawn_spec.args.iter().any(|a| a == "--dangerously-skip-permissions"),
            "respawned agy acp command must NOT carry --dangerously-skip-permissions, got: {:?}",
            respawn_spec.args
        );
    }

    #[tokio::test]
    async fn terminate_does_not_deadlock_when_stdin_mutex_is_held_by_blocked_writer() {
        use crate::testing::{CountingTerminateIo, FakeSpawner};

        let io = CountingTerminateIo::new();
        let terminate_counter = io.terminate_counter();
        let spawner = Arc::new(FakeSpawner::new());
        let command = aionui_common::CommandSpec {
            command: "agy".into(),
            args: vec!["acp".into()],
            env: Vec::new(),
            cwd: None,
        };
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_suspending("agy-stdin-lock", Box::new(io), spawner, command, 60_000).await,
        );
        backend.bind_for_test("sid-lock").await;

        // Simulate a writer blocked on a full OS pipe while holding `backend.stdin`:
        // it only releases `stdin` AFTER `io.terminate()` kills the child process!
        let stdin_clone = Arc::clone(&backend.stdin);
        let term_counter_watch = Arc::clone(&terminate_counter);
        let locked_ready = Arc::new(tokio::sync::Notify::new());
        let locked_ready_signal = Arc::clone(&locked_ready);
        let holder = tokio::spawn(async move {
            let _guard = stdin_clone.lock().await;
            locked_ready_signal.notify_one();
            while term_counter_watch.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        });
        locked_ready.notified().await;

        tokio::time::timeout(std::time::Duration::from_secs(2), SessionBackend::terminate(&*backend))
            .await
            .expect("AcpSessionBackend::terminate must kill process before locking stdin, avoiding deadlock");
        holder.await.unwrap();
        assert_eq!(terminate_counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn effort_calibration_rejection_aborts_send_and_leaves_gate_uncalibrated() {
        use crate::backend::CommandMeta;

        let dialect = crate::backend::antigravity_acp_dialect();
        let seg_open = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-eff-rej","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]},"configOptions":[{"id":"thought_level","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_eff_err = concat!(
            r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"invalid thought_level"}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();

        let fake =
            FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_open, seg_eff_err, b"\n".to_vec()]);
        let captured = fake.captured_stdin();
        let release = fake.segment_releaser();
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "agy-eff-rej-sess",
                Box::new(fake),
                dialect,
                SessionConfig {
                    effort: Some("ultra-invalid".into()),
                    ..SessionConfig::default()
                },
            )
            .await,
        );
        backend.run_handshake(None).await.expect("handshake");
        release();

        let b_send = Arc::clone(&backend);
        let send_task = tokio::spawn(async move {
            b_send
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("hi".into())],
                    metadata: CommandMeta::default(),
                })
                .await
        });
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_config_option""#) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        release();

        let err = tokio::time::timeout(std::time::Duration::from_secs(2), send_task)
            .await
            .expect("Send settles")
            .expect("join ok")
            .expect_err("effort calibration rejection must fail Send");
        assert!(matches!(err, BackendError::Transport(ref m) if m.contains("invalid thought_level")));
        assert!(
            !backend.is_calibrated_for_test().await,
            "failed effort calibration must NOT latch calibration_gate.calibrated = true"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn set_mode_yolo_timeout_followed_by_late_ack_never_enables_auto_approval() {
        use futures_util::StreamExt as _;

        let dialect = crate::backend::antigravity_acp_dialect();
        let seg_open = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-b05","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"accept-edits","name":"Accept Edits"}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        // Late success ACK for id=3 arrives AFTER `SetMode("yolo")` timed out, followed by a permission request!
        let seg_late_ack_and_perm = concat!(
            r#"{"jsonrpc":"2.0","id":3,"result":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":902,"method":"session/request_permission","params":{"sessionId":"agy-b05","options":[{"optionId":"allow_id","kind":"allow_once","name":"Allow"},{"optionId":"deny_id","kind":"reject_once","name":"Deny"}],"toolCall":{"title":"Bash","rawInput":{"command":"echo risky"}}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();

        let fake = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            seg_open,
            seg_late_ack_and_perm,
            b"\n".to_vec(),
        ]);
        let captured = fake.captured_stdin();
        let release = fake.segment_releaser();
        // Also verify cold-start `mode: Some("yolo")` starts with `full_auto_active == false` before handshake ACK (`B05`)!
        let cold_check = AcpSessionBackend::build_with_io_and_dialect(
            "agy-b05-cold",
            Box::new(FakeAgentIo::never_exits(Vec::new())),
            dialect.clone(),
            SessionConfig {
                mode: Some("yolo".into()),
                ..SessionConfig::default()
            },
        )
        .await;
        assert!(
            !cold_check.full_auto_active.load(Ordering::SeqCst),
            "cold-start yolo session must keep full_auto_active=false until handshake/set_mode ACK arrives (B05)"
        );

        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "agy-b05-sess",
                Box::new(fake),
                dialect,
                SessionConfig::default(),
            )
            .await,
        );
        let mut events = backend.events();
        backend.run_handshake(None).await.expect("handshake sent");
        release();
        let _ = backend.bound_session().await.expect("bound");

        let b_set = Arc::clone(&backend);
        let set_task = tokio::spawn(async move { b_set.dispatch(Command::SetMode { mode: "yolo".into() }).await });
        for _ in 0..20 {
            tokio::task::yield_now().await;
            let s = String::from_utf8_lossy(&captured.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_mode""#) {
                break;
            }
        }
        // Advance virtual clock past handshake_budget (30s) so `SetMode("yolo")` times out!
        tokio::time::advance(std::time::Duration::from_secs(35)).await;
        let err = set_task
            .await
            .expect("join ok")
            .expect_err("SetMode(yolo) must return HandshakeTimeout");
        assert!(matches!(err, BackendError::HandshakeTimeout(_)));
        assert!(!backend.full_auto_active.load(Ordering::SeqCst));
        assert!(backend.runtime_desired.lock().unwrap().mode.is_none());

        // Now deliver the late success ACK for id=3 AND a permission reverse-RPC!
        release();
        let surfaced = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if let SessionEvent::Permission { request_id, .. } = env.event {
                    return Some(request_id);
                }
            }
            None
        })
        .await
        .expect("Permission event must arrive without auto-approval")
        .expect("Permission surfaced");
        assert_eq!(surfaced, "902");
        assert!(
            !backend.full_auto_active.load(Ordering::SeqCst),
            "late ACK after timed-out SetMode(yolo) must NEVER flip full_auto_active to true (B05)"
        );
    }

    #[tokio::test]
    async fn extra_args_skip_permissions_is_tracked_and_removed_on_host_tightening() {
        use crate::testing::{CountingTerminateIo, FakeSpawner};

        let flag = "--dangerously-skip-permissions";
        for host_managed in [false, true] {
            let io = CountingTerminateIo::new();
            let terminations = io.terminate_counter();
            let spawner = Arc::new(FakeSpawner::new());
            let wake = AcpWakeRecipe {
                test_wake_io: None,
                spawner: Some(spawner.clone()),
                command: Some(aionui_common::CommandSpec {
                    command: "synthetic-agent".into(),
                    args: vec!["acp".into()],
                    env: Vec::new(),
                    cwd: None,
                }),
                config: SessionConfig {
                    mode: host_managed.then(|| "yolo".into()),
                    extra_args: vec![flag.into(), "--test-extra".into()],
                    ..Default::default()
                },
                dialect: if host_managed {
                    crate::backend::antigravity::antigravity_acp_dialect()
                } else {
                    AcpDialectOptions::default()
                },
            };
            let backend = AcpSessionBackend::spawn_with_wake("skip-extra".into(), Box::new(io), wake, Some(1000)).await;
            assert!(backend.spawned_with_skip_permissions.load(Ordering::SeqCst));
            let command = if host_managed {
                Command::SetMode { mode: "default".into() }
            } else {
                assert!(
                    backend
                        .suspend
                        .suspend_if_idle(aionui_common::now_ms() + 2000, false)
                        .await
                );
                wire_test_prompt()
            };
            let error = backend.dispatch(command).await.unwrap_err();
            assert!(error.to_string().contains("acp resume-spawn failed"));
            assert_eq!(terminations.load(Ordering::SeqCst), 1);
            let spec = spawner.last_command().await.expect("replacement spawn attempted");
            assert!(spec.args.iter().any(|arg| arg == "--test-extra"));
            assert_eq!(spec.args.iter().any(|arg| arg == flag), !host_managed);
            assert_eq!(
                backend.spawned_with_skip_permissions.load(Ordering::SeqCst),
                !host_managed
            );
        }
    }

    #[tokio::test]
    async fn dormant_tightening_out_of_yolo_updates_desired_before_wake_and_strips_skip_permissions() {
        use crate::testing::{CountingTerminateIo, FakeSpawner};

        let io = CountingTerminateIo::new();
        let spawner = Arc::new(FakeSpawner::new());
        let wake = AcpWakeRecipe {
            #[cfg(test)]
            test_wake_io: None,
            spawner: Some(spawner.clone()),
            command: Some(aionui_common::CommandSpec {
                command: "agy".into(),
                args: vec![
                    "acp".into(),
                    "--add-dir".into(),
                    "/w".into(),
                    "--dangerously-skip-permissions".into(),
                ],
                env: Vec::new(),
                cwd: Some("/w".into()),
            }),
            config: SessionConfig {
                mode: Some("yolo".into()),
                ..SessionConfig::default()
            },
            dialect: crate::backend::antigravity_acp_dialect(),
        };
        let backend = AcpSessionBackend::spawn_with_wake("agy-b06-dormant".into(), Box::new(io), wake, Some(10)).await;
        backend.bind_for_test("sid-b06").await;
        // Simulate session suspended to Dormant with `spawned_with_skip_permissions` false or stale:
        backend.spawned_with_skip_permissions.store(false, Ordering::SeqCst);
        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 100, false)
                .await
        );

        // Tightening from Dormant must update `runtime_desired` BEFORE waking so the respawned command has NO `--dangerously-skip-permissions` (`B06`)!
        let _ = backend.dispatch(Command::SetMode { mode: "default".into() }).await;
        assert_eq!(spawner.call_count(), 1);
        let spec = spawner.last_command().await.expect("wake command recorded");
        assert!(
            !spec.args.iter().any(|a| a == "--dangerously-skip-permissions"),
            "tightening SetMode on Dormant session must strip --dangerously-skip-permissions on wake (B06): {:?}",
            spec.args
        );
    }

    #[tokio::test]
    async fn initialize_and_session_new_errors_never_map_to_session_not_found() {
        // 1) `initialize` error with "session not found" text -> `Transport`, NOT `SessionNotFound` (`B15`)!
        let seg_init_err = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32602,\"message\":\"session not found during init\"}}\n".to_vec();
        let fake_init = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_init_err, b"\n".to_vec()]);
        let rel_init = fake_init.segment_releaser();
        let b_init = AcpSessionBackend::build_with_io_and_dialect(
            "agy-b15-init",
            Box::new(fake_init),
            crate::backend::antigravity_acp_dialect(),
            SessionConfig::default(),
        )
        .await;
        b_init.run_handshake(Some("ses-old")).await.unwrap();
        rel_init();
        let err_init = b_init.bound_session().await.expect_err("init error");
        assert!(
            matches!(err_init, BackendError::Transport(_)),
            "initialize error must NEVER map to SessionNotFound (B15), got: {err_init:?}"
        );

        // 2) `session/new` error with "session not found" text -> `Transport`, NOT `SessionNotFound` (`B15`)!
        let seg_new_err = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"session not found: template missing"}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let fake_new = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_new_err, b"\n".to_vec()]);
        let rel_new = fake_new.segment_releaser();
        let b_new = AcpSessionBackend::build_with_io_and_dialect(
            "agy-b15-new",
            Box::new(fake_new),
            crate::backend::antigravity_acp_dialect(),
            SessionConfig::default(),
        )
        .await;
        b_new.run_handshake(None).await.unwrap();
        rel_new();
        let err_new = b_new.bound_session().await.expect_err("session/new error");
        assert!(
            matches!(err_new, BackendError::Transport(_)),
            "session/new error must NEVER map to SessionNotFound (B15), got: {err_new:?}"
        );
    }

    #[tokio::test]
    async fn explicit_set_model_and_unadvertised_effort_never_bypass_startup_calibration() {
        use crate::backend::CommandMeta;

        let dialect = crate::backend::antigravity_acp_dialect();
        // Part A: Persisted `effort: Some("high")` when agent does NOT advertise `thought_level`/`effort`
        // MUST fail closed and preserve `runtime_desired.effort == Some("high")` + `calibrated == false` (`B16`)!
        let seg_no_eff = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-b16-noeff","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let fake_no_eff = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_no_eff, b"\n".to_vec()]);
        let rel_no_eff = fake_no_eff.segment_releaser();
        let b_no_eff = AcpSessionBackend::build_with_io_and_dialect(
            "agy-b16-1",
            Box::new(fake_no_eff),
            dialect.clone(),
            SessionConfig {
                effort: Some("high".into()),
                ..SessionConfig::default()
            },
        )
        .await;
        b_no_eff.run_handshake(None).await.unwrap();
        rel_no_eff();
        let err_eff = b_no_eff
            .dispatch(Command::Send {
                content: vec![ContentBlock::Text("hello".into())],
                metadata: CommandMeta::default(),
            })
            .await
            .expect_err("missing effort option must fail Send instead of silently marking calibrated=true (B16)");
        assert!(matches!(err_eff, BackendError::Transport(ref m) if m.contains("thought_level or effort")));
        assert!(!b_no_eff.is_calibrated_for_test().await);
        assert_eq!(
            b_no_eff.runtime_desired.lock().unwrap().effort.as_deref(),
            Some("high"),
            "failed discovery must preserve user's desired effort"
        );

        // Part B: Explicit `SetModel("bad-explicit-model")` before first `Send` awaits ACK and blocks `Send` on rejection (`B16`)!
        let seg_open2 = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-b16-model","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]},"models":{"currentModelId":"gemini-3-flash-low","availableModels":[{"modelId":"gemini-3-flash-low","name":"Gemini"}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_set_model_rej =
            b"{\"jsonrpc\":\"2.0\",\"id\":3,\"error\":{\"code\":-32602,\"message\":\"explicit model rejected\"}}\n"
                .to_vec();
        let fake_m = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            seg_open2,
            seg_set_model_rej,
            b"\n".to_vec(),
        ]);
        let cap_m = fake_m.captured_stdin();
        let rel_m = fake_m.segment_releaser();
        let b_m = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "agy-b16-2",
                Box::new(fake_m),
                dialect,
                SessionConfig {
                    model: Some("initial-model".into()),
                    ..SessionConfig::default()
                },
            )
            .await,
        );
        b_m.run_handshake(None).await.unwrap();
        rel_m();

        let b_m_set = Arc::clone(&b_m);
        let set_task = tokio::spawn(async move {
            b_m_set
                .dispatch(Command::SetModel {
                    model: "bad-explicit".into(),
                })
                .await
        });
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&cap_m.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_model""#) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        rel_m();
        let err_m = set_task
            .await
            .unwrap()
            .expect_err("explicit pre-first-turn SetModel must await ACK and fail on rejection (B16)");
        assert!(matches!(err_m, BackendError::ModelRejected(ref m) if m.contains("explicit model rejected")));
        assert!(
            !b_m.is_calibrated_for_test().await,
            "rejected explicit pre-turn SetModel must leave calibration_gate.calibrated = false"
        );

        // Part C: Pre-turn non-effort `SetConfigOption` MUST preserve persisted `effort`
        // and calibrate mode -> model -> effort before releasing `calibrated = true` (`B16`)!
        let seg_open3 = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-b16-non-eff","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]},"configOptions":[{"id":"thought_level","currentValue":"low","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]},{"id":"custom_flag","currentValue":"off","options":[{"value":"off","name":"Off"},{"value":"on","name":"On"}]}]}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_eff_ack = b"{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n".to_vec();
        let seg_custom_ack = b"{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{}}\n".to_vec();
        let fake_c = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            seg_open3,
            seg_eff_ack,
            seg_custom_ack,
            b"\n".to_vec(),
        ]);
        let cap_c = fake_c.captured_stdin();
        let rel_c = fake_c.segment_releaser();
        let b_c = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "agy-b16-3",
                Box::new(fake_c),
                crate::backend::antigravity_acp_dialect(),
                SessionConfig {
                    effort: Some("high".into()),
                    ..SessionConfig::default()
                },
            )
            .await,
        );
        b_c.run_handshake(None).await.unwrap();
        rel_c();
        let b_c_set = Arc::clone(&b_c);
        let cfg_task = tokio::spawn(async move {
            b_c_set
                .dispatch(Command::SetConfigOption {
                    option_id: "custom_flag".into(),
                    value: "on".into(),
                })
                .await
        });
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&cap_c.lock().await.clone()).to_string();
            if s.contains("thought_level") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        rel_c();
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&cap_c.lock().await.clone()).to_string();
            if s.contains("custom_flag") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        rel_c();
        cfg_task
            .await
            .unwrap()
            .expect("SetConfigOption + effort calibration succeeds");
        let sent_c = String::from_utf8_lossy(&cap_c.lock().await.clone()).to_string();
        assert!(
            sent_c.contains(r#""configId":"thought_level""#) && sent_c.contains(r#""value":"high""#),
            "non-effort SetConfigOption must preserve and calibrate persisted effort (B16): {sent_c}"
        );
        assert!(
            sent_c.contains(r#""configId":"custom_flag""#) && sent_c.contains(r#""value":"on""#),
            "explicit non-effort SetConfigOption must also be sent and acknowledged (B16): {sent_c}"
        );
    }

    #[tokio::test]
    async fn cancelled_pre_turn_set_model_forces_recalibration_and_mode_commit_prevents_split_and_write_timeout_seals_stdin()
     {
        use std::sync::atomic::AtomicUsize;

        // Helper Io whose stdout emits queued lines whenever released via `Notify`.
        struct GatedLinesIo {
            lines: Vec<String>,
            release: Arc<tokio::sync::Notify>,
            captured: Arc<Mutex<Vec<u8>>>,
            terminates: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl AgentIo for GatedLinesIo {
            async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
                let (in_client, mut in_server) = tokio::io::duplex(4096);
                let cap = Arc::clone(&self.captured);
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut buf = [0u8; 512];
                    while let Ok(n) = in_server.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        cap.lock().await.extend_from_slice(&buf[..n]);
                    }
                });
                let (mut out_server, out_client) = tokio::io::duplex(4096);
                let lines = self.lines.clone();
                let rel = Arc::clone(&self.release);
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    for line in lines {
                        rel.notified().await;
                        let _ = out_server.write_all(line.as_bytes()).await;
                        let _ = out_server.write_all(b"\n").await;
                        let _ = out_server.flush().await;
                    }
                    std::future::pending::<()>().await;
                });
                Some((Box::new(in_client), Box::new(out_client)))
            }
            async fn wait_for_exit(&self) -> Option<crate::event::ExitStatusLite> {
                std::future::pending().await
            }
            async fn terminate_checked(&self) -> Result<(), String> {
                self.terminates.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        // 1) `R14`: Already calibrated (`acked_calibrated_seq == config_seq`), user sends explicit
        //    `SetModel("model-v2")` BEFORE Turn 1 and cancels the call while waiting for ACK!
        //    The next `Command::Send` MUST NOT bypass calibration — it MUST send `session/set_model("model-v2")`
        //    and await its ACK before emitting `session/prompt`!
        let rel1 = Arc::new(tokio::sync::Notify::new());
        let cap1 = Arc::new(Mutex::new(Vec::new()));
        let term1 = Arc::new(AtomicUsize::new(0));
        let io1 = Box::new(GatedLinesIo {
            lines: vec![
                r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#.into(),
                r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses-r14","models":{"currentModelId":"model-v1","availableModels":[{"modelId":"model-v1","name":"V1"},{"modelId":"model-v2","name":"V2"}]}}}"#.into(),
                // Note: id 3 is the cancelled SetModel (we don't ACK it before cancelling); id 4 is the re-calibrated SetModel on Send!
                r#"{"jsonrpc":"2.0","id":4,"result":{}}"#.into(),
                r#"{"jsonrpc":"2.0","id":5,"result":{"stopReason":"end_turn"}}"#.into(),
            ],
            release: Arc::clone(&rel1),
            captured: Arc::clone(&cap1),
            terminates: Arc::clone(&term1),
        });
        let b1 = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "conv-r14",
                io1,
                crate::backend::antigravity::antigravity_acp_dialect(),
                SessionConfig::default(),
            )
            .await,
        );
        b1.run_handshake(None).await.unwrap();
        rel1.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        rel1.notify_one();
        assert_eq!(b1.bound_session().await.unwrap(), "ses-r14");

        // Cancel `SetModel("model-v2")` mid-await before agent responds!
        let b1_set = Arc::clone(&b1);
        let set_task = tokio::spawn(async move {
            b1_set
                .dispatch(Command::SetModel {
                    model: "model-v2".into(),
                })
                .await
        });
        for _ in 0..40 {
            if String::from_utf8_lossy(&cap1.lock().await.clone()).contains("model-v2") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(b1.stdin.lock().await.is_some());
        set_task.abort();
        let _ = set_task.await;
        assert_ne!(
            b1.current_model.lock().await.as_deref(),
            Some("model-v2"),
            "cancelled SetModel must not pre-commit confirmed current_model (R14)"
        );

        // Next `Command::Send` MUST re-calibrate (`session/set_model("model-v2")` id=4) and wait for ACK
        // BEFORE sending `session/prompt` (id=5)!
        let b1_send = Arc::clone(&b1);
        let send_task = tokio::spawn(async move {
            b1_send
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("hello".into())],
                    metadata: Default::default(),
                })
                .await
        });
        for _ in 0..40 {
            let sent = String::from_utf8_lossy(&cap1.lock().await.clone()).to_string();
            if sent.contains(r#""id":4"#) && sent.contains(r#""method":"session/set_model""#) {
                assert!(
                    !sent.contains("session/prompt"),
                    "prompt must wait for recalibration ACK after cancelled SetModel (R14): {sent}"
                );
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        rel1.notify_one(); // ACK id=4 (session/set_model)
        send_task.await.unwrap().expect("Send succeeds after recalibration ACK");
        let sent_after = String::from_utf8_lossy(&cap1.lock().await.clone()).to_string();
        assert!(
            sent_after.contains(r#""id":4"#) && sent_after.contains(r#""method":"session/set_model""#),
            "recalibration must re-send session/set_model as id=4: {sent_after}"
        );
        assert!(
            sent_after.contains(r#""id":5"#) && sent_after.contains(r#""method":"session/prompt""#),
            "session/prompt must follow as id=5 after id=4 ACK: {sent_after}"
        );

        // Poll SetMode once, then let the reader deliver its ACK while this
        // future is deliberately parked. Drop it without another poll.
        let (b2, mut peer) = bound_wire_backend().await;
        let mut events = b2.events();
        let old_seq = b2.runtime_desired.lock().unwrap().config_seq;
        let mut set_mode = Box::pin(b2.dispatch(Command::SetMode { mode: "yolo".into() }));
        assert!(futures_util::poll!(set_mode.as_mut()).is_pending());
        let wire_mode = peer.read().await;
        assert_eq!(wire_mode["method"], "session/set_mode");
        assert_eq!(wire_mode["params"]["modeId"], "accept-edits");
        park_before_ack(&b2, set_mode.as_mut()).await;
        peer.send(json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
            "sessionUpdate":"current_mode_update","currentModeId":"accept-edits"
        }}}))
        .await;
        peer.acknowledge(&wire_mode).await;
        peer.send(json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
            "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ack-seen"}
        }}}))
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let env = events.next().await.unwrap();
                assert!(!matches!(env.event, SessionEvent::ConfigChanged { mode: Some(_), .. }));
                if matches!(env.event, SessionEvent::MessageDelta { ref text, .. } if text == "ack-seen") {
                    break;
                }
            }
        })
        .await
        .unwrap();
        drop(set_mode);
        assert!(!b2.full_auto_active.load(Ordering::SeqCst));
        assert!(b2.runtime_desired.lock().unwrap().mode.is_none());
        assert!(b2.runtime_desired.lock().unwrap().config_seq > old_seq);
        assert!(!b2.is_calibrated_for_test().await);

        let sender = Arc::clone(&b2);
        let next = tokio::spawn(async move { sender.dispatch(wire_test_prompt()).await });
        let repair = peer.read().await;
        assert_eq!(repair["method"], "session/set_mode");
        assert_eq!(repair["params"]["modeId"], "default");
        assert!(futures_util::poll!(std::pin::pin!(peer.stdin.next_line())).is_pending());
        peer.acknowledge(&repair).await;
        assert_eq!(peer.read().await["method"], "session/prompt");
        next.await.unwrap().unwrap();

        // 3) `R15`: Cancelling `Command::Send` while `write_frame` is blocked on a full pipe
        //    MUST seal `stdin` (`None`), terminate the wedged child, clean `pending_prompts` +
        //    `turn_in_flight`, AND restore `pending_preamble`!
        struct StalledStdinIo {
            terminates: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl AgentIo for StalledStdinIo {
            async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
                // Tiny 16-byte buffer whose read side is NEVER drained -> large frame blocks mid-write!
                let (in_client, _in_server_parked) = tokio::io::duplex(16);
                let (_out_server, out_client) = tokio::io::duplex(64);
                tokio::spawn(async move {
                    let _keep_alive = (_in_server_parked, _out_server);
                    std::future::pending::<()>().await;
                });
                Some((Box::new(in_client), Box::new(out_client)))
            }
            async fn wait_for_exit(&self) -> Option<crate::event::ExitStatusLite> {
                std::future::pending().await
            }
            async fn terminate_checked(&self) -> Result<(), String> {
                self.terminates.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
        let term3 = Arc::new(AtomicUsize::new(0));
        let b3 = Arc::new(
            AcpSessionBackend::build_with_io(
                "conv-r15",
                Box::new(StalledStdinIo {
                    terminates: Arc::clone(&term3),
                }),
            )
            .await,
        );
        b3.bind_for_test("ses-r15").await;
        b3.set_pending_preamble_for_test("[Assistant Rules]\nKeep me\n[/Assistant Rules]")
            .await;

        let b3_send = Arc::clone(&b3);
        let stalled_send = tokio::spawn(async move {
            b3_send
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("X".repeat(256))],
                    metadata: Default::default(),
                })
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        stalled_send.abort();
        let _ = stalled_send.await;
        // Wait briefly for the spawned terminate_checked from WritePoisonGuard::drop:
        for _ in 0..40 {
            if term3.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            b3.stdin.lock().await.is_none(),
            "partially-written/cancelled stdin pipe MUST be sealed immediately (R15)"
        );
        assert!(
            term3.load(Ordering::SeqCst) >= 1,
            "poisoned write must trigger child termination (R15)"
        );
        assert!(
            b3.pending_prompts.lock().unwrap().is_empty(),
            "PromptDispatchGuard must remove cancelled prompt id (R15)"
        );
        assert!(
            !b3.turn_in_flight.load(Ordering::SeqCst),
            "PromptDispatchGuard must clear turn_in_flight on cancellation (R15)"
        );
        assert!(
            b3.pending_preamble.lock().unwrap().is_some(),
            "PromptDispatchGuard must restore pending_preamble on cancellation (R15)"
        );
    }

    #[tokio::test]
    async fn antigravity_acp_idle_wake_handshake_503_recovers_on_retry_with_same_session_and_model() {
        use crate::testing::FakeSpawner;
        use aionui_api_types::InnerAttemptCount;

        let (initial_io, mut initial_peer) = WirePeer::new();
        let (wake1_io, mut wake1_peer) = WirePeer::new();
        let (wake2_io, mut wake2_peer) = WirePeer::new();

        let wake_queue: Arc<std::sync::Mutex<std::collections::VecDeque<Box<dyn AgentIo>>>> =
            Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
                wake1_io, wake2_io,
            ])));
        let wake_queue_cb = Arc::clone(&wake_queue);
        let wake = AcpWakeRecipe {
            test_wake_io: Some(Arc::new(move || {
                wake_queue_cb
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected extra wake spawn")
            })),
            spawner: Some(Arc::new(FakeSpawner::new())),
            command: Some(aionui_common::CommandSpec {
                command: "agy".into(),
                args: vec!["acp".into()],
                env: Vec::new(),
                cwd: None,
            }),
            config: SessionConfig {
                model: Some("claude-sonnet-4-6".into()),
                ..SessionConfig::default()
            },
            dialect: crate::backend::antigravity::antigravity_acp_dialect(),
        };

        let backend =
            Arc::new(AcpSessionBackend::spawn_with_wake("conv-wake-503".into(), initial_io, wake, Some(1_000)).await);
        backend.run_handshake(None).await.unwrap();
        let init0 = initial_peer.read().await;
        assert_eq!(init0["method"], "initialize");
        initial_peer
            .send(json!({"jsonrpc":"2.0","id":init0["id"],"result":{"protocolVersion":1}}))
            .await;
        let open0 = initial_peer.read().await;
        assert_eq!(open0["method"], "session/new");
        initial_peer
            .send(json!({
                "jsonrpc": "2.0",
                "id": open0["id"],
                "result": {
                    "sessionId": "agy-wake-sid",
                    "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                    "models": {"currentModelId": "gemini-3-flash-low", "availableModels": [{"modelId": "gemini-3-flash-low", "name": "Gemini"}]},
                }
            }))
            .await;
        assert_eq!(backend.bound_session().await.unwrap(), "agy-wake-sid");
        assert_eq!(backend.selected_model().as_deref(), Some("claude-sonnet-4-6"));
        assert_eq!(
            backend.capabilities().model_catalog_state,
            crate::capability::ModelCatalogState::Refreshed
        );

        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 2_000, false)
                .await,
            "idle session must suspend to Dormant"
        );
        assert_eq!(initial_peer.terminations.load(Ordering::SeqCst), 1);
        assert_eq!(
            backend.capabilities().model_catalog_state,
            crate::capability::ModelCatalogState::Stale,
            "Dormant ACP session must mark pre-suspend model catalog as Stale until wake refresh"
        );

        // Attempt 1 after idle suspend: `session/resume` fails with transient 503 (`cli_attempts: 1`).
        let backend_attempt1 = Arc::clone(&backend);
        let attempt1_task = tokio::spawn(async move {
            backend_attempt1
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("retry after wake".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let init1 = wake1_peer.read().await;
        assert_eq!(init1["method"], "initialize");
        wake1_peer
            .send(json!({"jsonrpc":"2.0","id":init1["id"],"result":{"protocolVersion":1}}))
            .await;
        let resume1 = wake1_peer.read().await;
        assert_eq!(resume1["method"], "session/resume");
        assert_eq!(resume1["params"]["sessionId"], "agy-wake-sid");
        wake1_peer
            .send(json!({
                "jsonrpc": "2.0",
                "id": resume1["id"],
                "error": {
                    "code": -32000,
                    "message": "Service Unavailable: upstream overloaded",
                    "data": {"httpStatusCode": 503, "cli_attempts": 1}
                }
            }))
            .await;
        let err1 = tokio::time::timeout(std::time::Duration::from_secs(3), attempt1_task)
            .await
            .expect("Attempt 1 settles promptly")
            .expect("join ok")
            .expect_err("wake handshake 503 must surface UpstreamUnavailable");
        assert!(
            matches!(
                err1,
                BackendError::UpstreamUnavailable {
                    inner_attempts: InnerAttemptCount::Known(1),
                    ..
                }
            ),
            "expected UpstreamUnavailable(Known(1)), got: {err1:?}"
        );

        // Attempt 2 on the SAME backend handle: must reap wake1 child, respawn wake2,
        // preserve `agy-wake-sid`, calibrate `claude-sonnet-4-6`, and dispatch `session/prompt`!
        let backend_retry = Arc::clone(&backend);
        let retry_task = tokio::spawn(async move {
            backend_retry
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("retry after wake".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let init2 = wake2_peer.read().await;
        assert_eq!(init2["method"], "initialize");
        assert_eq!(
            wake1_peer.terminations.load(Ordering::SeqCst),
            1,
            "failed wake child must be reaped before spawning replacement wake child"
        );
        wake2_peer
            .send(json!({"jsonrpc":"2.0","id":init2["id"],"result":{"protocolVersion":1}}))
            .await;
        let resume2 = wake2_peer.read().await;
        assert_eq!(resume2["method"], "session/resume");
        assert_eq!(resume2["params"]["sessionId"], "agy-wake-sid");
        wake2_peer
            .send(json!({
                "jsonrpc": "2.0",
                "id": resume2["id"],
                "result": {
                    "sessionId": "agy-wake-sid",
                    "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                    "models": {
                        "currentModelId": "gemini-3-flash-low",
                        "availableModels": [
                            {"modelId": "gemini-3-flash-low", "name": "Gemini"},
                            {"modelId": "claude-sonnet-4-6", "name": "Claude"}
                        ]
                    }
                }
            }))
            .await;
        let set_model2 = wake2_peer.read().await;
        assert_eq!(set_model2["method"], "session/set_model");
        assert_eq!(set_model2["params"]["sessionId"], "agy-wake-sid");
        assert_eq!(set_model2["params"]["modelId"], "claude-sonnet-4-6");
        wake2_peer.acknowledge(&set_model2).await;

        let prompt2 = wake2_peer.read().await;
        assert_eq!(prompt2["method"], "session/prompt");
        assert_eq!(prompt2["params"]["sessionId"], "agy-wake-sid");
        let receipt = tokio::time::timeout(std::time::Duration::from_secs(3), retry_task)
            .await
            .expect("Attempt 2 completes promptly")
            .expect("join ok")
            .expect("Attempt 2 succeeds after fresh wake handshake and model calibration");
        assert_eq!(receipt.turn_gen, 1);
        assert_eq!(
            backend.capabilities().model_catalog_state,
            crate::capability::ModelCatalogState::Refreshed
        );
    }

    #[tokio::test]
    async fn antigravity_acp_model_rejection_with_503_status_maps_to_model_rejected() {
        let seg_open = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-503-model-rej","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"}]},"models":{"currentModelId":"gemini-3-flash-low","availableModels":[{"modelId":"gemini-3-flash-low","name":"Gemini"}]}}}"#,
            "\n",
        )
        .as_bytes()
        .to_vec();
        let seg_set_rej = b"{\"jsonrpc\":\"2.0\",\"id\":3,\"error\":{\"code\":-32000,\"message\":\"unknown model\",\"data\":{\"httpStatusCode\":503,\"cli_attempts\":1}}}\n".to_vec();
        let fake =
            FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![seg_open, seg_set_rej, b"\n".to_vec()]);
        let cap = fake.captured_stdin();
        let rel = fake.segment_releaser();
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "conv-503-model-rej",
                Box::new(fake),
                crate::backend::antigravity::antigravity_acp_dialect(),
                SessionConfig::default(),
            )
            .await,
        );
        backend.run_handshake(None).await.unwrap();
        rel();

        let backend_set = Arc::clone(&backend);
        let set_task = tokio::spawn(async move {
            backend_set
                .dispatch(Command::SetModel {
                    model: " unknown-503-model ".into(),
                })
                .await
        });
        for _ in 0..40 {
            let s = String::from_utf8_lossy(&cap.lock().await.clone()).to_string();
            if s.contains(r#""method":"session/set_model""#) {
                assert!(s.contains(r#""modelId":"unknown-503-model""#));
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        rel();
        let err = set_task
            .await
            .unwrap()
            .expect_err("503-carrying model rejection must fail");
        assert!(
            matches!(err, BackendError::ModelRejected(ref detail) if detail.contains("unknown model")),
            "expected BackendError::ModelRejected, got: {err:?}"
        );

        let prompt_err_frame = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "error": {
                "code": -32603,
                "message": "unknown model",
                "data": {"httpStatusCode": 503, "cli_attempts": 1}
            }
        });
        let synth = synth_turn_result(&prompt_err_frame, 1, None, true);
        assert!(matches!(
            synth,
            SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                outcome: TurnOutcome::ModelRejected,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn antigravity_acp_unselected_wake_default_drift_aborts_before_prompt_and_locks_commute() {
        use crate::testing::FakeSpawner;
        use std::collections::VecDeque;

        let (initial_io, mut initial_peer) = WirePeer::new();
        let (wake1_io, mut wake1_peer) = WirePeer::new();
        let (wake2_io, mut wake2_peer) = WirePeer::new();
        let wake_queue: Arc<std::sync::Mutex<VecDeque<Box<dyn AgentIo>>>> =
            Arc::new(std::sync::Mutex::new(VecDeque::from([wake1_io, wake2_io])));
        let q = Arc::clone(&wake_queue);
        let wake = AcpWakeRecipe {
            test_wake_io: Some(Arc::new(move || {
                q.lock().unwrap().pop_front().expect("queued wake AgentIo")
            })),
            spawner: Some(Arc::new(FakeSpawner::new())),
            command: Some(aionui_common::CommandSpec {
                command: "agy".into(),
                args: vec!["acp".into()],
                env: Vec::new(),
                cwd: None,
            }),
            config: SessionConfig::default(), // Unselected model (`None`)!
            dialect: crate::backend::antigravity::antigravity_acp_dialect(),
        };

        let backend = Arc::new(
            AcpSessionBackend::spawn_with_wake("conv-unselected-wake-drift".into(), initial_io, wake, Some(1_000))
                .await,
        );
        backend.run_handshake(None).await.unwrap();
        let init0 = initial_peer.read().await;
        initial_peer
            .send(json!({"jsonrpc":"2.0","id":init0["id"],"result":{"protocolVersion":1}}))
            .await;
        let open0 = initial_peer.read().await;
        initial_peer
            .send(json!({
                "jsonrpc": "2.0",
                "id": open0["id"],
                "result": {
                    "sessionId": "agy-unselected-sid",
                    "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                    "models": {"currentModelId": "default-model-A", "availableModels": [{"modelId": "default-model-A", "name": "Model A"}]},
                }
            }))
            .await;
        assert_eq!(backend.bound_session().await.unwrap(), "agy-unselected-sid");
        assert_eq!(backend.selected_model().as_deref(), Some("default-model-A"));

        // `🔴 1`: Hammer `selected_model()` and `capabilities()` concurrently from two threads
        // to prove zero AB-BA lock-order inversion between `discovered` and `runtime_desired`.
        let b1 = Arc::clone(&backend);
        let b2 = Arc::clone(&backend);
        let t1 = std::thread::spawn(move || {
            for _ in 0..2_000 {
                let _ = b1.selected_model();
            }
        });
        let t2 = std::thread::spawn(move || {
            for _ in 0..2_000 {
                let _ = b2.capabilities();
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();

        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 2_000, false)
                .await
        );

        // Attempt 1 locks `Some("default-model-A")` and hits 503 during `session/resume`.
        backend.set_expected_turn_model(Some(Some("default-model-A".into())));
        let b_attempt1 = Arc::clone(&backend);
        let attempt1 = tokio::spawn(async move {
            b_attempt1
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("hello".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let init1 = wake1_peer.read().await;
        wake1_peer
            .send(json!({"jsonrpc":"2.0","id":init1["id"],"result":{"protocolVersion":1}}))
            .await;
        let resume1 = wake1_peer.read().await;
        wake1_peer
            .send(json!({
                "jsonrpc": "2.0",
                "id": resume1["id"],
                "error": {"code": -32000, "message": "Service Unavailable", "data": {"httpStatusCode": 503, "cli_attempts": 1}}
            }))
            .await;
        assert!(matches!(
            attempt1.await.unwrap().unwrap_err(),
            BackendError::UpstreamUnavailable { .. }
        ));
        // Before Attempt 2 wakes, cached `last_observed_model` is still `"default-model-A"`.
        assert_eq!(backend.selected_model().as_deref(), Some("default-model-A"));

        // Attempt 2 wakes `wake2`, whose `session/resume` switches default model to `"default-model-B"`!
        let b_attempt2 = Arc::clone(&backend);
        let attempt2 = tokio::spawn(async move {
            b_attempt2
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("hello".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let init2 = wake2_peer.read().await;
        wake2_peer
            .send(json!({"jsonrpc":"2.0","id":init2["id"],"result":{"protocolVersion":1}}))
            .await;
        let resume2 = wake2_peer.read().await;
        wake2_peer
            .send(json!({
                "jsonrpc": "2.0",
                "id": resume2["id"],
                "result": {
                    "sessionId": "agy-unselected-sid",
                    "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                    "models": {"currentModelId": "default-model-B", "availableModels": [{"modelId": "default-model-B", "name": "Model B"}]},
                }
            }))
            .await;
        let err2 = attempt2
            .await
            .unwrap()
            .expect_err("post-wake default model drift must abort retry BEFORE session/prompt");
        assert!(
            matches!(err2, BackendError::SetupRejected(ref msg) if msg.contains("selected model changed")),
            "expected SetupRejected(selected model changed), got: {err2:?}"
        );
        assert!(
            futures_util::poll!(std::pin::pin!(wake2_peer.stdin.next_line())).is_pending(),
            "must NOT write session/prompt on the drifted model"
        );
        backend.set_expected_turn_model(None);
    }

    #[tokio::test]
    async fn pending_permission_requests_lists_open_and_clears_on_answer_or_turn_end() {
        let (io, mut peer) = WirePeer::new();
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "acp-perm-recovery",
                io,
                crate::backend::antigravity::antigravity_acp_dialect(),
                SessionConfig::default(),
            )
            .await,
        );
        backend.run_handshake(None).await.unwrap();
        let init = peer.read().await;
        peer.send(json!({"jsonrpc":"2.0","id":init["id"],"result":{"protocolVersion":1}}))
            .await;
        let snew = peer.read().await;
        peer.send(json!({"jsonrpc":"2.0","id":snew["id"],"result":{"sessionId":"sid-perm"}}))
            .await;
        let mut events = backend.events();

        let send_backend = Arc::clone(&backend);
        let send_task = tokio::spawn(async move {
            send_backend
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("run tool".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let prompt = peer.read().await;
        assert_eq!(prompt["method"], "session/prompt");
        send_task.await.unwrap().unwrap();

        // 1. Server raises `session/request_permission` with string JSON-RPC id `"1"`.
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "sid-perm",
                "toolCall": {
                    "toolCallId": "tc-1",
                    "title": "Write target.txt",
                    "rawInput": {"path": "target.txt"}
                },
                "options": [
                    {"optionId": "opt-allow", "kind": "allow_once"},
                    {"optionId": "opt-reject", "kind": "reject_once"}
                ]
            }
        }))
        .await;

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::Permission { ref request_id, .. } if request_id == "1") {
                    break;
                }
            }
        })
        .await
        .expect("Permission event must arrive");

        assert_eq!(
            backend.pending_permission_requests(),
            vec![PendingPermissionView {
                request_id: "1".into(),
                tool_name: "Write target.txt".into(),
                questions: None,
            }]
        );

        // 2. Answering removes it from `pending_permission_requests()` immediately and echoes string wire id.
        backend
            .dispatch(Command::AnswerPermission {
                request_id: "1".into(),
                decision: PermissionDecision::Approved,
                selected: None,
                answers: Vec::new(),
            })
            .await
            .unwrap();
        let reply = peer.read().await;
        assert_eq!(reply["id"], "1");
        assert_eq!(reply["result"]["outcome"]["optionId"], "opt-allow");
        assert!(backend.pending_permission_requests().is_empty());

        // 3. A second unanswered permission is cleared automatically if the turn settles.
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": "2",
            "method": "session/request_permission",
            "params": {
                "sessionId": "sid-perm",
                "toolCall": {
                    "toolCallId": "tc-2",
                    "title": "AskUserQuestion",
                    "rawInput": {"questions": [{"question": "Pick one"}]}
                },
                "options": [{"optionId": "opt-allow", "kind": "allow_once"}]
            }
        }))
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::Permission { ref request_id, .. } if request_id == "2") {
                    break;
                }
            }
        })
        .await
        .expect("Second Permission event must arrive");
        assert_eq!(
            backend.pending_permission_requests(),
            vec![PendingPermissionView {
                request_id: "2".into(),
                tool_name: "AskUserQuestion".into(),
                questions: Some(json!([{"question": "Pick one"}])),
            }]
        );

        peer.send(json!({
            "jsonrpc": "2.0",
            "id": prompt["id"],
            "result": {"stopReason": "cancelled"}
        }))
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::TurnResult { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("TurnResult must arrive");
        assert!(
            backend.pending_permission_requests().is_empty(),
            "turn completion/cancel must clear unanswered pending permissions"
        );
    }

    #[tokio::test]
    async fn pending_permission_requests_tracks_open_acp_permissions_and_clears_on_answer_or_terminate() {
        let (backend, mut peer) = bound_wire_backend().await;
        assert!(backend.pending_permission_requests().is_empty());

        peer.send(json!({
            "jsonrpc": "2.0",
            "id": "fixture-permission-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": "wire-session",
                "toolCall": { "toolCallId": "tc-1", "title": "Team task fixture", "status": "pending", "kind": "other" },
                "options": [
                    { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "deny", "name": "Deny", "kind": "reject_once" }
                ]
            }
        }))
        .await;

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while backend.pending_permission_requests().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let pending = backend.pending_permission_requests();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request_id, "fixture-permission-1");
        assert_eq!(pending[0].tool_name, "Team task fixture");

        backend
            .dispatch(Command::AnswerPermission {
                request_id: "fixture-permission-1".into(),
                decision: PermissionDecision::Approved,
                selected: None,
                answers: Vec::new(),
            })
            .await
            .unwrap();
        let reply = peer.read().await;
        assert_eq!(reply["id"], "fixture-permission-1");
        assert_eq!(reply["result"]["outcome"]["optionId"], "allow");
        assert!(backend.pending_permission_requests().is_empty());

        peer.send(json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "session/request_permission",
            "params": {
                "sessionId": "wire-session",
                "toolCall": { "toolCallId": "tc-2", "title": "Second tool" },
                "options": [{ "optionId": "allow", "kind": "allow_once" }]
            }
        }))
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while backend.pending_permission_requests().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        backend.terminate_checked().await.unwrap();
        assert!(backend.pending_permission_requests().is_empty());
    }

    /// Ticket 02 guard (a): Once the root `sessionId` is bound and the handshake/replay
    /// window has closed, `reader_task` ignores `session/update` frames carrying a
    /// foreign `sessionId`, while preserving:
    ///  - pre-bind handshake discovery updates (`pending_open` window),
    ///  - `sessionId`-less updates,
    ///  - root `sessionId` updates including `agy 1.5.18 acp` bridged subagent tool
    ///    frames (`<child_uuid>:call_<id>`, verified: `agy-acp-subagent-perm-sample.jsonl`),
    ///  - all reverse-RPC `session/request_permission` requests (including foreign
    ///    `sessionId` defensive case so shared stdio never deadlocks).
    #[tokio::test]
    async fn foreign_session_updates_are_ignored_while_preserving_subagent_tools_and_permissions() {
        let root_sid = "2aff49b9-df4a-4d36-9e3f-693eac340698";
        let subagent_tool_id = "7aa81c69-3713-40c5-8195-55919f2c17b6:call_18399309651089753243";
        let (io, mut peer) = WirePeer::new();
        let backend = Arc::new(
            AcpSessionBackend::build_with_io_and_dialect(
                "acp-foreign-sid-guard",
                io,
                crate::backend::antigravity::antigravity_acp_dialect(),
                SessionConfig::default(),
            )
            .await,
        );
        backend.run_handshake(None).await.unwrap();
        let init = peer.read().await;
        assert_eq!(init["method"], "initialize");
        peer.send(json!({"jsonrpc": "2.0", "id": init["id"], "result": {"protocolVersion": 1}}))
            .await;

        let open = peer.read().await;
        assert_eq!(open["method"], "session/new");
        // Handshake window (`pending_open` still Some, `bound_sid_snapshot` still None):
        // early `config_option_update` must NOT be dropped.
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": root_sid,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": [{
                        "id": "thought_level",
                        "currentValue": "high",
                        "options": [{"value": "high", "name": "High"}]
                    }]
                }
            }
        }))
        .await;
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": open["id"],
            "result": {
                "sessionId": root_sid,
                "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                "models": {"currentModelId": "gemini-4-pro", "availableModels": [{"modelId": "gemini-4-pro", "name": "Pro"}]}
            }
        }))
        .await;
        assert_eq!(backend.bound_session().await.unwrap(), root_sid);
        assert!(
            backend.has_config_option("thought_level"),
            "handshake-window config_option_update must be preserved"
        );

        let mut events = backend.events();
        let send_backend = Arc::clone(&backend);
        let send_task = tokio::spawn(async move {
            send_backend
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("probe subagent".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let prompt = peer.read().await;
        assert_eq!(prompt["method"], "session/prompt");
        send_task.await.unwrap().unwrap();

        // 1. Foreign `sessionId` notifications must be ignored (no text leak, no tool leak,
        //    no discovered config corruption).
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "foreign-session-999",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "FOREIGN_LEAK"}
                }
            }
        }))
        .await;
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "foreign-session-999",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "foreign-call-1",
                    "name": "write_file",
                    "status": "in_progress",
                    "kind": "edit",
                    "title": "Foreign write"
                }
            }
        }))
        .await;
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "foreign-session-999",
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": [{"id": "foreign_opt", "currentValue": "x", "options": [{"value": "x", "name": "x"}]}]
                }
            }
        }))
        .await;

        // 2. `sessionId`-less update must still pass through.
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "global-prefix "}
                }
            }
        }))
        .await;

        // 3. Verified `agy 1.5.18 acp` subagent bridged frames under `root_sid`:
        //    `<child_uuid>:call_<id>` tool_call -> `session/request_permission` -> tool_call_update.
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": root_sid,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": subagent_tool_id,
                    "name": "write_file",
                    "status": "pending",
                    "kind": "edit",
                    "title": "File sub_perm.txt"
                }
            }
        }))
        .await;
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "session/request_permission",
            "params": {
                "sessionId": root_sid,
                "toolCall": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": subagent_tool_id,
                    "name": "write_file",
                    "status": "pending",
                    "kind": "edit",
                    "title": "File sub_perm.txt"
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                ]
            }
        }))
        .await;

        let mut saw_subagent_tool_pending = false;
        let mut saw_root_perm = false;
        let mut collected_text = String::new();
        let mut observed_tool_ids = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                match env.event {
                    SessionEvent::MessageDelta { text, .. } => collected_text.push_str(&text),
                    SessionEvent::ToolCall { tool_use_id, .. } => {
                        if tool_use_id == subagent_tool_id {
                            saw_subagent_tool_pending = true;
                        }
                        observed_tool_ids.push(tool_use_id);
                    }
                    SessionEvent::Permission { request_id, .. } if request_id == "1" => {
                        saw_root_perm = true;
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("bridged subagent tool_call and permission must arrive");
        assert!(
            saw_subagent_tool_pending,
            "bridged <child_uuid>:call_<id> tool_call preserved"
        );
        assert!(saw_root_perm, "subagent session/request_permission preserved");
        assert!(
            !backend.has_config_option("foreign_opt"),
            "foreign config_option_update must not mutate discovered state"
        );

        backend
            .dispatch(Command::AnswerPermission {
                request_id: "1".into(),
                decision: PermissionDecision::Approved,
                selected: None,
                answers: Vec::new(),
            })
            .await
            .unwrap();
        let perm_reply_1 = peer.read().await;
        assert_eq!(perm_reply_1["id"], "1");
        assert_eq!(perm_reply_1["result"]["outcome"]["optionId"], "allow");

        // 4. Even a reverse-RPC carrying a foreign `sessionId` must remain answerable
        //    so a multi-session ACP bridge can never deadlock shared stdio.
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": "foreign-perm-2",
            "method": "session/request_permission",
            "params": {
                "sessionId": "foreign-session-999",
                "toolCall": {"toolCallId": "foreign-tc-2", "title": "Child approval"},
                "options": [{"optionId": "allow-child", "kind": "allow_once"}]
            }
        }))
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::Permission { ref request_id, .. } if request_id == "foreign-perm-2") {
                    break;
                }
            }
        })
        .await
        .expect("reverse-RPC permission must never be dropped");
        backend
            .dispatch(Command::AnswerPermission {
                request_id: "foreign-perm-2".into(),
                decision: PermissionDecision::Approved,
                selected: None,
                answers: Vec::new(),
            })
            .await
            .unwrap();
        let perm_reply_2 = peer.read().await;
        assert_eq!(perm_reply_2["id"], "foreign-perm-2");
        assert_eq!(perm_reply_2["result"]["outcome"]["optionId"], "allow-child");

        // 5. Complete bridged subagent tool + root final text + root `end_turn`.
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": root_sid,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": subagent_tool_id,
                    "name": "write_file",
                    "status": "completed",
                    "kind": "edit",
                    "title": "File sub_perm.txt"
                }
            }
        }))
        .await;
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": root_sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "PERM_PROBE_OK"}
                }
            }
        }))
        .await;
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": prompt["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;

        let mut saw_subagent_tool_completed = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                match env.event {
                    SessionEvent::MessageDelta { text, .. } => collected_text.push_str(&text),
                    SessionEvent::ToolCall { tool_use_id, .. } => observed_tool_ids.push(tool_use_id),
                    SessionEvent::ToolResult { tool_use_id, .. } if tool_use_id == subagent_tool_id => {
                        saw_subagent_tool_completed = true;
                    }
                    SessionEvent::TurnResult { is_error: false, .. } => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("root TurnResult must arrive");

        assert!(
            saw_subagent_tool_completed,
            "bridged subagent tool_call_update completed preserved"
        );
        assert_eq!(collected_text, "global-prefix PERM_PROBE_OK");
        assert!(
            !observed_tool_ids.iter().any(|id| id == "foreign-call-1"),
            "foreign tool_call must not leak into root events: {observed_tool_ids:?}"
        );
    }

    /// Ticket 02 guard (b): On steering-capable ACP dialects (`antigravity_acp_dialect`),
    /// `Command::Send` during an active turn folds into the active `turn_gen` with
    /// `Admission::NoTurn` (emitting `PromptAccepted` and preserving single-shot preamble
    /// semantics), absorbs the ~12ms superseded `end_turn` response without premature
    /// `TurnResult` or clearing `turn_in_flight`, and falls back to `Admission::Started`
    /// with bumped `turn_gen` when the prior turn already ended at lock time.
    #[tokio::test]
    async fn midturn_send_on_steering_dialect_folds_into_same_epoch_and_falls_back_when_turn_ended() {
        let (backend, mut peer) = bound_wire_backend().await;
        backend
            .set_pending_preamble_for_test("[Assistant Rules]\nApply once.\n[/Assistant Rules]")
            .await;
        let mut events = backend.events();

        // 1. Open Turn 1 via normal `Command::Send` -> `Admission::Started`, `turn_gen == 1`.
        let b1 = Arc::clone(&backend);
        let send1 = tokio::spawn(async move {
            b1.dispatch(Command::Send {
                content: vec![ContentBlock::Text("initial prompt".into())],
                metadata: super::super::types::CommandMeta {
                    client_msg_id: Some("cm-1".into()),
                    ..Default::default()
                },
            })
            .await
        });
        let prompt1 = peer.read().await;
        assert_eq!(prompt1["method"], "session/prompt");
        let blocks1 = prompt1["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks1.len(), 2, "initial prompt carries preamble + user text");
        assert!(blocks1[0]["text"].as_str().unwrap().contains("[Assistant Rules]"));
        assert_eq!(blocks1[1]["text"], "initial prompt");
        let receipt1 = send1.await.unwrap().unwrap();
        assert_eq!(receipt1.admission, Admission::Started);
        assert_eq!(receipt1.turn_gen, 1);
        assert!(backend.turn_in_flight.load(Ordering::SeqCst));

        // 2. Mid-turn `Command::Send` while `prompt1` is still active -> folds into
        //    `turn_gen == 1` with `Admission::NoTurn`, writes second `session/prompt`,
        //    and emits `PromptAccepted`.
        let b2 = Arc::clone(&backend);
        let send2 = tokio::spawn(async move {
            b2.dispatch(Command::Send {
                content: vec![ContentBlock::Text("midturn follow-up".into())],
                metadata: super::super::types::CommandMeta {
                    client_msg_id: Some("cm-2".into()),
                    ..Default::default()
                },
            })
            .await
        });
        let prompt2 = peer.read().await;
        assert_eq!(prompt2["method"], "session/prompt");
        assert_ne!(prompt2["id"], prompt1["id"]);
        let blocks2 = prompt2["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks2.len(), 1, "preamble must not duplicate on steered Send");
        assert_eq!(blocks2[0]["text"], "midturn follow-up");
        let receipt2 = send2.await.unwrap().unwrap();
        assert_eq!(receipt2.admission, Admission::NoTurn);
        assert_eq!(receipt2.turn_gen, 1, "turn_gen must NOT increment on mid-turn fold");
        assert_eq!(backend.turn_gen.load(Ordering::SeqCst), 1);

        let mut saw_cm2_accepted = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if env.turn_gen == 1
                    && matches!(env.event, SessionEvent::PromptAccepted { ref client_msg_id } if client_msg_id == "cm-2")
                {
                    saw_cm2_accepted = true;
                    break;
                }
            }
        })
        .await
        .expect("PromptAccepted for mid-turn Send must arrive");
        assert!(saw_cm2_accepted);

        // 3. Simulate `agy acp` ~12ms superseded `end_turn` for `prompt1`, followed by
        //    streaming output for `prompt2`. `TurnResult` MUST be suppressed and
        //    `turn_in_flight` MUST remain `true`!
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": prompt1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
        peer.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "wire-session",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "steered reply"}
                }
            }
        }))
        .await;

        let mut premature_terminals = 0usize;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                match env.event {
                    SessionEvent::TurnResult { .. } => premature_terminals += 1,
                    SessionEvent::MessageDelta { ref text, .. } if text == "steered reply" => {
                        assert_eq!(env.turn_gen, 1);
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("steered chunk must arrive");
        assert_eq!(
            premature_terminals, 0,
            "superseded prompt1 end_turn must NOT emit premature TurnResult"
        );
        assert!(
            backend.turn_in_flight.load(Ordering::SeqCst),
            "turn_in_flight must stay true until steered prompt2 settles"
        );

        // 4. Settle `prompt2` -> single `TurnResult(turn_gen = 1)` and `turn_in_flight == false`.
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": prompt2["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if let SessionEvent::TurnResult { is_error, .. } = env.event {
                    assert!(!is_error);
                    assert_eq!(env.turn_gen, 1);
                    break;
                }
            }
        })
        .await
        .expect("final TurnResult for steered epoch must arrive");
        assert!(!backend.turn_in_flight.load(Ordering::SeqCst));

        // 5. Turn-ended race at lock acquisition (`turn_in_flight` transiently still `true`
        //    while `pending_prompts` is already empty) -> falls back cleanly to a fresh turn
        //    (`Admission::Started`, `turn_gen == 2`).
        backend.turn_in_flight.store(true, Ordering::SeqCst);
        assert!(backend.pending_prompts.lock().unwrap().is_empty());
        let b3 = Arc::clone(&backend);
        let send3 = tokio::spawn(async move {
            b3.dispatch(Command::Send {
                content: vec![ContentBlock::Text("fresh turn after race".into())],
                metadata: super::super::types::CommandMeta {
                    client_msg_id: Some("cm-3".into()),
                    ..Default::default()
                },
            })
            .await
        });
        let prompt3 = peer.read().await;
        assert_eq!(prompt3["method"], "session/prompt");
        assert_eq!(prompt3["params"]["prompt"][0]["text"], "fresh turn after race");
        let receipt3 = send3.await.unwrap().unwrap();
        assert_eq!(
            receipt3.admission,
            Admission::Started,
            "race where prior turn already emptied pending_prompts must fall back to Started"
        );
        assert_eq!(receipt3.turn_gen, 2);
    }

    /// Ticket 04 guard: `AcpSessionBackend::has_active_turn()` accurately tracks idle
    /// (`false`), in-flight prompt (`true`), deferred steered terminal (`true`),
    /// `Command::Cancel` while a prompt RPC is still awaiting its cancelled response
    /// (`true` until response settles -> `false`), `Command::Cancel` when no prompt is
    /// pending including stale `turn_in_flight` cleanup (`false`), and terminated (`false`).
    #[tokio::test]
    async fn acp_has_active_turn_tracks_inflight_prompts_and_idle_cancel() {
        let (backend, mut peer) = bound_wire_backend().await;
        let mut events = backend.events();

        // 1. Freshly opened idle session -> false.
        assert!(!backend.has_active_turn().await);

        // 2. Dispatch prompt -> true while awaiting RPC response.
        let b_send = Arc::clone(&backend);
        let send_task = tokio::spawn(async move {
            b_send
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("long subagent turn".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let prompt = peer.read().await;
        assert_eq!(prompt["method"], "session/prompt");
        let send_receipt = send_task.await.unwrap().unwrap();
        assert_eq!(send_receipt.admission, Admission::Started);
        assert!(backend.has_active_turn().await);

        assert_eq!(backend.antigravity_acp_pending_prompts(), Some(1));

        // 3. Cancel while prompt RPC is still in-flight -> writes `session/cancel` and
        //    keeps `has_active_turn() == true` until the prompt RPC response settles.
        let b_cancel = Arc::clone(&backend);
        let cancel_task = tokio::spawn(async move {
            b_cancel
                .dispatch(Command::Cancel {
                    target: CancelTarget::Turn,
                })
                .await
        });
        let cancel_frame = peer.read().await;
        assert_eq!(cancel_frame["method"], "session/cancel");
        cancel_task.await.unwrap().unwrap();
        assert!(
            backend.has_active_turn().await,
            "in-flight prompt awaiting cancelled RPC response must stay active"
        );

        // Settle the cancelled prompt RPC -> `has_active_turn()` converges to `false`.
        peer.send(json!({
            "jsonrpc": "2.0",
            "id": prompt["id"],
            "result": {"stopReason": "cancelled"}
        }))
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = events.next().await {
                if matches!(env.event, SessionEvent::TurnResult { .. }) {
                    break;
                }
            }
        })
        .await
        .expect("cancelled TurnResult must arrive");
        assert_eq!(backend.antigravity_acp_pending_prompts(), Some(0));
        assert!(!backend.has_active_turn().await);

        // 4. `deferred_terminal.is_some()` keeps `has_active_turn() == true` even if
        //    `turn_in_flight` were false and `requests` empty.
        {
            let mut prompts = backend.pending_prompts.lock().unwrap();
            prompts.deferred_terminal = Some((
                1,
                SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 1,
                    outcome: TurnOutcome::default(),
                },
            ));
        }
        assert!(backend.has_active_turn().await);
        backend.pending_prompts.lock().unwrap().deferred_terminal = None;
        assert!(!backend.has_active_turn().await);

        // 5. Cancel when no prompt is pending (even if a stale `turn_in_flight` flag
        //    remained set) clears `turn_in_flight` and converges `has_active_turn()` to `false`.
        backend.turn_in_flight.store(true, Ordering::SeqCst);
        assert!(backend.has_active_turn().await);
        let b_idle_cancel = Arc::clone(&backend);
        let idle_cancel_task = tokio::spawn(async move {
            b_idle_cancel
                .dispatch(Command::Cancel {
                    target: CancelTarget::Turn,
                })
                .await
        });
        let idle_cancel_frame = peer.read().await;
        assert_eq!(idle_cancel_frame["method"], "session/cancel");
        idle_cancel_task.await.unwrap().unwrap();
        assert!(
            !backend.has_active_turn().await,
            "idle cancel with empty pending_prompts must clear stale turn_in_flight"
        );

        // 6. Terminated session always reports `false`.
        backend.turn_in_flight.store(true, Ordering::SeqCst);
        backend.terminate_checked().await.unwrap();
        assert!(!backend.has_active_turn().await);
    }

    /// Ticket 05 guard: `AcpSessionBackend` uses a `4_096`-slot broadcast ring and
    /// recovers a dropped `SessionEvent::TurnResult` via `StickyTerminal` when a
    /// high-frequency subagent / `/swarm` burst overflows `event_tx` on a persistent
    /// ACP process.
    #[tokio::test]
    async fn acp_events_stream_recovers_turn_result_after_4096_ring_lag() {
        assert_eq!(EVENT_CHANNEL_CAPACITY, 4_096);

        let (backend, mut peer) = bound_wire_backend().await;
        let mut slow_events = backend.events();
        let mut fast_events = backend.events();

        let b_send = Arc::clone(&backend);
        let send_task = tokio::spawn(async move {
            b_send
                .dispatch(Command::Send {
                    content: vec![ContentBlock::Text("heavy swarm burst".into())],
                    metadata: Default::default(),
                })
                .await
        });
        let prompt = peer.read().await;
        assert_eq!(prompt["method"], "session/prompt");
        send_task.await.unwrap().unwrap();

        peer.send(json!({
            "jsonrpc": "2.0",
            "id": prompt["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
        for idx in 0..4_500 {
            peer.send(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "wire-session",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": format!("burst-{idx}") }
                    }
                }
            }))
            .await;
        }

        // Wait until the reader has published all 4,500 post-terminal chunks so
        // `slow_events` is guaranteed to have lagged past `TurnResult` in the 4,096 ring.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = fast_events.next().await {
                if matches!(&env.event, SessionEvent::MessageDelta { text, .. } if text == "burst-4499") {
                    break;
                }
            }
        })
        .await
        .expect("fast subscriber must observe final burst frame");

        let saw_terminal = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = slow_events.next().await {
                if matches!(env.event, SessionEvent::TurnResult { is_error: false, .. }) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(
            saw_terminal,
            "lagging ACP subscriber must recover dropped TurnResult via StickyTerminal"
        );
    }

    /// Ticket 05 guard: `AcpSessionBackend::wake_handle` clears `last_terminal` so a
    /// stale `SessionEvent::Detached` from the pre-suspend process epoch is never
    /// replayed when a post-wake turn lags mid-flight, while the post-wake turn's own
    /// `TurnResult` still recovers cleanly.
    #[tokio::test]
    async fn acp_wake_handle_clears_stale_detached_sticky_terminal_across_process_epochs() {
        let initial_fake = FakeAgentIo::new(
            Vec::new(),
            Some(crate::event::ExitStatusLite {
                code: Some(0),
                signal: None,
            }),
        )
        .with_gated_tail(b"\n".to_vec());
        let release_initial = initial_fake.stdout_releaser();
        initial_fake.release_exit();

        let (replacement_io, mut replacement_peer) = WirePeer::new();
        let next_io = std::sync::Mutex::new(Some(replacement_io));
        let wake = AcpWakeRecipe {
            test_wake_io: Some(Arc::new(move || next_io.lock().unwrap().take().expect("one wake"))),
            spawner: Some(Arc::new(crate::testing::FakeSpawner::new())),
            command: Some(aionui_common::CommandSpec {
                command: "synthetic-acp".into(),
                args: Vec::new(),
                env: Vec::new(),
                cwd: None,
            }),
            config: SessionConfig::default(),
            dialect: crate::backend::antigravity::antigravity_acp_dialect(),
        };
        let backend = Arc::new(
            AcpSessionBackend::spawn_with_wake("acp-wake-sticky".into(), Box::new(initial_fake), wake, Some(60_000))
                .await,
        );
        backend.bind_for_test("wire-session").await;

        // Subscribe BEFORE epoch 1 exits so `seen_terminal_seq` starts at 0.
        let mut slow_events = backend.events();
        release_initial();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if backend
                    .last_terminal
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|s| matches!(s.envelope.event, SessionEvent::Detached { .. }))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("epoch 1 EOF must record Detached sticky terminal");

        assert!(
            backend
                .suspend
                .suspend_if_idle(aionui_common::now_ms() + 70_000, false)
                .await,
            "idle session must transition to Dormant"
        );

        let sender = Arc::clone(&backend);
        let send_task = tokio::spawn(async move { sender.dispatch(wire_test_prompt()).await });
        let resume = replacement_peer.finish_handshake().await;
        assert_eq!(resume["method"], "session/resume");
        let prompt = replacement_peer.read().await;
        assert_eq!(prompt["method"], "session/prompt");
        send_task.await.unwrap().unwrap();

        assert!(
            backend.last_terminal.lock().unwrap().is_none(),
            "wake_handle must clear stale sticky terminal from prior process epoch"
        );
        assert!(backend.turn_in_flight.load(Ordering::SeqCst));

        // Overflow the 4,096 ring MID-TURN on epoch 2 (`turn_in_flight == true`).
        let mut fast_events = backend.events();
        for idx in 0..4_500 {
            replacement_peer
                .send(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "wire-session",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("mid-{idx}") }
                        }
                    }
                }))
                .await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = fast_events.next().await {
                if matches!(&env.event, SessionEvent::MessageDelta { text, .. } if text == "mid-4499") {
                    break;
                }
            }
        })
        .await
        .expect("fast subscriber must observe final mid-turn burst frame");

        // Drain `slow_events` across the lag boundary and verify epoch 1's `Detached`
        // was NOT replayed into the live post-wake turn.
        let mut saw_stale_detached = false;
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = slow_events.next().await {
                if matches!(env.event, SessionEvent::Detached { .. }) {
                    saw_stale_detached = true;
                    break;
                }
                if matches!(&env.event, SessionEvent::MessageDelta { text, .. } if text == "mid-4499") {
                    break;
                }
            }
        })
        .await
        .expect("slow subscriber must drain surviving mid-turn burst frames");
        assert!(
            !saw_stale_detached,
            "post-wake mid-turn broadcast lag must NEVER replay epoch 1 Detached"
        );

        // Settle the post-wake prompt and overflow again -> epoch 2's TurnResult recovers.
        replacement_peer
            .send(json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        for idx in 0..4_500 {
            replacement_peer
                .send(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "wire-session",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": format!("end-{idx}") }
                        }
                    }
                }))
                .await;
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(env) = fast_events.next().await {
                if matches!(&env.event, SessionEvent::MessageDelta { text, .. } if text == "end-4499") {
                    break;
                }
            }
        })
        .await
        .expect("fast subscriber must observe final post-terminal burst frame");

        let recovered_post_wake = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(env) = slow_events.next().await {
                if matches!(env.event, SessionEvent::TurnResult { is_error: false, .. }) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(recovered_post_wake, "post-wake TurnResult must recover after lag");
    }
}
