//! `AntigravityConnection` / `AntigravitySessionBackend` — the direct-CLI
//! backend for the `agy` CLI.
//!
//! Shape: ONE PROCESS PER TURN. Unlike the claude lane (a persistent process
//! fed through a retained stdin FIFO), agy has no `--input-format`, so a turn
//! is a complete `agy -p …` invocation that exits when the turn ends.
//! Continuity across turns comes from `--conversation <id>`, which agy resumes
//! from its own on-disk store; the id arrives in the `init` frame and is kept
//! as this session's resume anchor.
//!
//! Consequences of that shape:
//! - `open_session` spawns NOTHING. It only registers the session; the first
//!   process appears on the first `Send`.
//! - There is no mid-turn steering wire (agy ignores stdin once running —
//!   verified), so `supported_commands.steer` is false.
//! - `Cancel` kills the process; the turn's own `result` frame may never
//!   arrive, so the reader synthesizes the terminal event on exit.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use aionui_api_types::InnerAttemptCount;
use aionui_common::{CommandSpec, ModelSelectionKind};
use aionui_process::Spawner;
use futures_util::stream::BoxStream;
use tokio::sync::{Mutex, broadcast, oneshot};

use super::argv::{ArgvInput, build_argv};
use super::attempt::{is_model_rejection, log_turn_model, model_rejected};
use super::models::probe_models;
use super::skills::skill_commands_from_dirs;
use super::translate::Translator;
use super::wire::{AgyEvent, AgyStepType, parse_line};
use crate::adapter::{AgentIo, ManagedProcessIo};
use crate::backend::cli_version::session_drift_notice;
use crate::backend::types::{
    Admission, BackendError, CancelTarget, Command, CommandReceipt, ContentBlock, PendingPermissionView,
    PermissionDecision, SessionEnvelope, SessionSpec,
};
use crate::backend::{BackendConnection, SessionBackend, SessionConfig};
use crate::capability::{
    BlockSet, Capabilities, CapabilityTier, CommandSet, ModeInfo, ModeSwitchEffect, ModelCatalogState, ModelInfo,
    PromptAcceptedSource, SignalSet, SlashCommandInfo,
};
use crate::event::{PermissionKind, SessionEvent, TurnOutcome};

/// Broadcast backlog for a session's event stream. Matches the other backends:
/// large enough that a slow subscriber does not lose a turn's worth of frames.
const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Model list shared by every Antigravity session in this process.
///
/// The list belongs to the signed-in agy account, not to a conversation, and
/// discovering it costs a process launch. Caching it keeps the second and later
/// sessions from opening with an empty model picker.
///
/// Only non-empty lists are stored: an empty result means "not signed in" or
/// "probe failed", which must not be cached as though it were the answer.
static MODEL_CACHE: std::sync::OnceLock<std::sync::RwLock<Vec<ModelInfo>>> = std::sync::OnceLock::new();

fn model_cache() -> &'static std::sync::RwLock<Vec<ModelInfo>> {
    MODEL_CACHE.get_or_init(|| std::sync::RwLock::new(Vec::new()))
}

fn cached_models() -> Option<Vec<ModelInfo>> {
    let guard = model_cache().read().ok()?;
    (!guard.is_empty()).then(|| guard.clone())
}

pub fn store_models(models: &[ModelInfo]) {
    // Guard here rather than at the call site: caching "not signed in" would
    // pin an empty picker for the rest of the process.
    if models.is_empty() {
        return;
    }
    if let Ok(mut guard) = model_cache().write() {
        *guard = models.to_vec();
    }
}

/// How long a permission card may stay unanswered before we answer `deny` for
/// the user.
///
/// agy abandons a PreToolUse hook after ~30s and then runs the tool regardless
/// (measured against 1.1.9: a hook that blocked for 180s saw the tool execute
/// at 29.5s / 30.0s while it was still blocked). Deciding before that keeps the
/// refusal ours; leaving it to agy would mean silent approval.
const PERMISSION_ANSWER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);

/// Which text represents the turn's reply, given agy's terminal frame.
///
/// agy's `result.response` is the SAME reply the deltas carried, but assembled
/// once and therefore intact — the deltas are cut on byte boundaries and mangle
/// any multi-byte character that straddles two of them (verified against agy
/// 1.1.9: `--output-format stream-json` yields U+FFFD where `json`/`text` do
/// not). So the terminal frame wins whenever it actually carries the reply.
///
/// On a failed turn `result_text` is the error, not the reply, so the buffered
/// deltas are the only reply there is.
fn final_turn_text(is_error: bool, result_text: &str, buffered: &str) -> Option<String> {
    let authoritative = (!is_error && !result_text.is_empty()).then(|| result_text.to_owned());
    authoritative
        .or_else(|| (!buffered.is_empty()).then(|| buffered.to_owned()))
        .filter(|t| !t.is_empty())
}

/// Append one `text_delta` to the turn's buffered reply, collapsing the
/// U+FFFD run agy leaves at the join.
///
/// A multi-byte character agy cuts across two deltas arrives as a U+FFFD run —
/// a suffix on one delta plus a prefix on the next — that together stand for
/// exactly ONE lost character (measured against agy 1.1.14:
/// samples/antigravity-cli/1.1.14/print_stream-json_long_chinese_fffd.ndjson,
/// 49 of 49 splits are a 1+2 or 2+1 suffix/prefix pair, never mid-delta).
/// The bytes are gone before agy serializes the frame, so the character cannot
/// be restored — but it can be shown as one U+FFFD instead of three. Only the
/// join case is touched: a U+FFFD away from a boundary passes through, since
/// only the buffered fallback of a failed or cancelled turn ever renders this
/// text (a successful turn is replaced wholesale by `result.response`).
fn append_delta(buffered: &mut String, delta: &str) {
    const REPLACEMENT: char = '\u{FFFD}';
    let mut delta = delta;
    if buffered.ends_with(REPLACEMENT) && delta.starts_with(REPLACEMENT) {
        while buffered.ends_with(REPLACEMENT) {
            buffered.pop();
        }
        delta = delta.trim_start_matches(REPLACEMENT);
        buffered.push(REPLACEMENT);
    }
    buffered.push_str(delta);
}

/// agy's declared capability surface.
pub fn antigravity_capabilities() -> Capabilities {
    Capabilities {
        tier: CapabilityTier::Parsed,
        emits: SignalSet {
            heartbeat: false,
            tool_lifecycle: true,
            terminal_result: true,
        },
        supported_commands: CommandSet {
            // agy ignores stdin once a turn is running, so there is no wire to
            // steer through. Queueing for the NEXT turn is a separate axis.
            steer: false,
            cancel_tool: false,
            answer_permission: true,
            answer_auth: false,
            acknowledge: true,
            set_mode: true,
            set_model: true,
            rewind: false,
            list_checkpoints: false,
            query_session_info: false,
        },
        prompt_blocks: BlockSet {
            text: true,
            // `agy -p` takes a text prompt only — it has no image input flag.
            image: false,
            audio: false,
            resource: false,
            at_mention: false,
        },
        // agy has no prompt-ack frame; the backend synthesizes one.
        prompt_accepted: PromptAcceptedSource::Synthesized,
        // A Send during a running turn is QUEUED for the next one. agy cannot
        // take input mid-turn, but its next turn is a fresh process anyway, so
        // the input box can stay usable instead of locking until the turn ends.
        accepts_proactive_input: true,
        // agy runs ONE PROCESS PER TURN and ignores stdin mid-turn (see the
        // `capabilities_allow_queueing_but_not_steering` test), so a message sent
        // during a turn cannot reach it — it waits for the next process. agy MUST
        // therefore behave exactly like ACP in the UI.
        supports_midturn_delivery: false,
        ..Default::default()
    }
}

/// agy's fixed mode axis (`--mode`). Unlike models this never depends on the
/// account, so it needs no probe.
pub fn antigravity_modes() -> Vec<ModeInfo> {
    // `yolo` is NOT one of agy's modes — it is AionUi's sentinel for "run
    // without asking", offered here so a user can pick full auto deliberately
    // and so a teammate / scheduled run carries the same value. The backend
    // answers it by not installing its approval hook and never forwards it as
    // agy's `--mode`.
    [
        ("default", "Default", None),
        (
            "accept-edits",
            "Accept Edits",
            Some("File edits are auto-approved; commands still ask."),
        ),
        ("plan", "Plan", Some("Research and plan only.")),
        (
            "yolo",
            "Full Auto",
            Some("Every tool runs without asking. Used automatically by teams and scheduled runs."),
        ),
    ]
    .into_iter()
    .map(|(id, name, description)| ModeInfo {
        id: id.to_owned(),
        name: name.to_owned(),
        description: description.map(str::to_owned),
    })
    .collect()
}

/// Connection-level factory. agy is 1:1 (one process per turn, one logical
/// session per backend handle), so this only carries the injected spawner.
pub struct AntigravityConnection {
    spawner: Arc<dyn Spawner>,
    #[cfg(any(test, feature = "test-support"))]
    test_spawn: Option<TestTurnSpawn>,
}

impl AntigravityConnection {
    pub fn new(spawner: Arc<dyn Spawner>) -> Self {
        Self {
            spawner,
            #[cfg(any(test, feature = "test-support"))]
            test_spawn: None,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_turn_io_for_test(
        mut self,
        spawn: impl Fn(CommandSpec) -> Result<Arc<dyn AgentIo>, BackendError> + Send + Sync + 'static,
    ) -> Self {
        self.test_spawn = Some(Arc::new(spawn));
        self
    }

    async fn open_legacy_session(
        &self,
        spec: SessionSpec,
        config: SessionConfig,
    ) -> Result<Arc<AntigravitySessionBackend>, BackendError> {
        // No process is spawned here: agy has nothing to keep alive between
        // turns. Resume simply pre-seeds the anchor the next `Send` will pass
        // through `--conversation`.
        let (session_id, anchor) = match spec {
            SessionSpec::Fresh { session_id } => (session_id, None),
            SessionSpec::Resume {
                session_id,
                backend_session_id,
            } => (session_id, backend_session_id),
            // Product decision: antigravity has no headless fork surface (its
            // only fork is the interactive TUI `/fork`). Defensive reject — the
            // fork API already refuses agy via the capability gate.
            SessionSpec::Fork { .. } => {
                return Err(BackendError::Transport(
                    "antigravity does not support session forking".into(),
                ));
            }
        };
        // No workspace MCP file is written. agy does NOT read
        // `{workspace}/.agents/mcp_config.json`: measured with a purpose-built
        // stdio MCP server under `--dangerously-skip-permissions` (which
        // `argv.rs` always passes), the same server is invoked when configured
        // in `~/.gemini/config/mcp_config.json` and is NOT invoked from the
        // workspace file, where agy logs `empty component: prompt section
        // "mcp_servers"`. Its own docs list only the global path and
        // `plugins/<name>/mcp_config.json`, and `descriptor.rs` already declares
        // agy with no MCP transport, which routes Team coordination down the CLI
        // it was silently using anyway. So the writer was producing a file with
        // no consumer -- and doing it inside the user's workspace.

        // From the session's resolved skill dirs, not from the workspace: AionUi
        // no longer writes `.agents/skills`, and this source is exactly the
        // conversation's enabled set.
        let slash_commands = skill_commands_from_dirs(&config.init.skill_dirs);

        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let backend = Arc::new(AntigravitySessionBackend {
            session_id,
            slash_commands,
            models: Arc::default(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config,
            spawner: Arc::clone(&self.spawner),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(anchor)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        });

        // Discover models OFF the open path. `agy models` costs a process
        // launch, and blocking here would add that latency to every session
        // open for a list that only the picker needs. The catalog write-back
        // already polls `capabilities()` for late discovery, so it picks this
        // up when it lands.
        let _ = backend.weak_self.set(Arc::downgrade(&backend));
        #[cfg(any(test, feature = "test-support"))]
        if let Some(spawn) = &self.test_spawn {
            let _ = backend.lifecycle.test_spawn.set(spawn.clone());
        }
        backend.spawn_model_probe();
        backend.spawn_version_check();
        Ok(backend)
    }
}

#[async_trait::async_trait]
impl BackendConnection for AntigravityConnection {
    async fn open_session(
        &self,
        spec: SessionSpec,
        config: SessionConfig,
    ) -> Result<Arc<dyn SessionBackend>, BackendError> {
        Ok(self.open_legacy_session(spec, config).await?)
    }

    async fn close_session(&self, _session_id: &str) -> Result<(), BackendError> {
        // Nothing to unbind: a session owns no transport between turns.
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        antigravity_capabilities()
    }
}

pub struct AntigravitySessionBackend {
    session_id: String,
    /// Models discovered from `agy models`, surfaced through `capabilities()`
    /// so the catalog write-back can populate the picker. Filled in by a
    /// background probe, hence the lock.
    models: Arc<std::sync::RwLock<(ModelCatalogState, Vec<ModelInfo>)>>,
    model_override: Arc<std::sync::RwLock<Option<String>>>,
    deferred_model_confirm: Arc<Mutex<Option<String>>>,
    model_allows_tools: Arc<AtomicBool>,
    /// Mode chosen at runtime, overriding the create-time seed.
    mode_override: Arc<std::sync::RwLock<Option<String>>>,
    config: SessionConfig,
    spawner: Arc<dyn Spawner>,
    event_tx: broadcast::Sender<SessionEnvelope>,
    turn_gen: Arc<AtomicU64>,
    next_turn_gen: AtomicU64,
    /// agy conversation id to resume with. Set from the first `init` frame and
    /// kept for every later turn.
    anchor: Arc<Mutex<Option<String>>>,
    /// The in-flight turn's process, retained so `Cancel` / `terminate` can
    /// reach it. `None` between turns — that is the normal resting state.
    current: Arc<std::sync::Mutex<Option<Arc<dyn AgentIo>>>>,
    /// Tool approvals raised by the PreToolUse hook and not yet answered.
    ///
    /// Each entry parks a hook process (which is holding agy's tool call open)
    /// until the user answers in the UI. Everything that ends a turn must drain
    /// this as `Denied` — a hook left waiting blocks agy until its
    /// `--print-timeout`, which looks like a hang with no explanation.
    pending: Arc<Mutex<HashMap<String, PendingPermission>>>,
    /// Monotonic counter behind each permission's `request_id`.
    permission_seq: AtomicU64,
    /// True while a turn's process is alive. agy has no way to accept input
    /// mid-turn, so a Send arriving now has to wait for the next process.
    in_flight: Arc<AtomicBool>,
    /// Whether the CURRENTLY RUNNING turn was spawned with the approval hook on disk.
    ///
    /// This is what decides whether a mid-turn mode switch can reach agy at all. The
    /// permission gate lives on the host — agy calls back per tool use and
    /// `request_external_permission` re-reads the mode each time — so a hooked turn
    /// honours a switch immediately, in both directions. A turn spawned in FULL AUTO has
    /// no hook, never calls back, and therefore cannot learn about a tightening until the
    /// next process starts; `sync_permission_hook` writes the file back, but nothing
    /// proves a running agy re-reads it.
    ///
    /// Recorded at spawn rather than derived from the current mode, because the current
    /// mode is exactly what the user just changed.
    turn_started_hooked: Arc<AtomicBool>,
    /// A mode switch accepted while the running turn could not hear it. Confirmed at the
    /// next spawn, where argv finally carries it.
    deferred_mode_confirm: Arc<Mutex<Option<String>>>,
    /// Skills provisioned into this workspace, exposed as slash commands. agy
    /// has no command-list interface, so this is read off the skill files.
    slash_commands: Vec<SlashCommandInfo>,
    /// Handle to itself, so the reader task can start the next queued turn when
    /// this one ends. `dispatch` only has `&self` (trait signature), so the
    /// Arc cannot be threaded through the call.
    weak_self: std::sync::OnceLock<std::sync::Weak<Self>>,
    /// Messages the user sent while a turn was running, in order.
    ///
    /// Each becomes its OWN next turn rather than being merged: merging would
    /// silently collapse two things the user said into one, and they would
    /// never see the second one echoed.
    queued: Arc<Mutex<VecDeque<QueuedTurn>>>,
    /// Explicit resume-stage failure proof (`R12`): set to `true` ONLY when a turn
    /// invoked with `--conversation <id>` fails BEFORE `agy` binds an `init` session
    /// or emits any step update, proving the error originated during session resume
    /// rather than a normal post-init business turn.
    last_turn_resume_failed: Arc<AtomicBool>,
    resume_phase_resolved: Arc<AtomicBool>,
    /// Revocation latch + reader/probe abort handles so both explicit
    /// `terminate()` and `Drop` abort detached reader tasks immediately (23 P-1).
    lifecycle: Arc<BackendLifecycle>,
}

#[derive(Default)]
struct BackendLifecycle {
    terminated: AtomicBool,
    hook_cleaned: AtomicBool,
    /// Serializes `start_turn` and `terminate` so an in-flight spawn can NEVER
    /// register a live process or stdout reader after `terminate()` returns (`🔴 #7`).
    turn_gate: Mutex<()>,
    stop_in_flight: std::sync::Mutex<Option<StopResult>>,
    #[cfg(any(test, feature = "test-support"))]
    test_spawn: std::sync::OnceLock<TestTurnSpawn>,
    reader_abort: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
    probe_aborts: std::sync::Mutex<Vec<tokio::task::AbortHandle>>,
}

impl BackendLifecycle {
    fn abort_all_tasks(&self) {
        if let Some(reader) = self.reader_abort.lock().unwrap_or_else(|e| e.into_inner()).take() {
            reader.abort();
        }
        let probes: Vec<_> = self
            .probe_aborts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for probe in probes {
            probe.abort();
        }
    }
}

struct QueuedTurn {
    turn_gen: u64,
    client_msg_id: String,
    content: Vec<ContentBlock>,
}

#[cfg(any(test, feature = "test-support"))]
type TestTurnSpawn = Arc<dyn Fn(CommandSpec) -> Result<Arc<dyn AgentIo>, BackendError> + Send + Sync>;

type StopResult = tokio::sync::watch::Receiver<Option<Result<(), String>>>;

// Only called under turn_gate. Keep the process in its slot until the entire
// tree is confirmed gone, including when the reaper itself is interrupted.
async fn reap_current_process(current: &std::sync::Mutex<Option<Arc<dyn AgentIo>>>) -> Result<(), String> {
    let io = current.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(io) = io {
        io.terminate_checked().await?;
        *current.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    Ok(())
}

struct PendingPermission {
    tool_name: String,
    answer: oneshot::Sender<PermissionDecision>,
}

impl AntigravitySessionBackend {
    /// Flatten a prompt into the single text argument `agy -p` accepts.
    /// Non-text blocks are dropped: `prompt_blocks` advertises text only, so
    /// the conversation layer never sends them.
    fn prompt_text(content: &[ContentBlock]) -> String {
        content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Kick off `agy models` in the background and store whatever it reports.
    ///
    /// Best-effort: a signed-out or missing agy simply leaves the list empty,
    /// which shows up as an empty picker rather than a failed session.
    fn spawn_model_probe(self: &Arc<Self>) {
        let spawner = Arc::clone(&self.spawner);
        let slot = Arc::clone(&self.models);
        let session_id = self.session_id.clone();
        let program = self
            .config
            .cli_program
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("agy"));
        // Same env conversation turns use (proxy / agent env_override). The
        // model registry call needs the same network path as a real turn.
        let spawn_env = self.config.spawn_env.clone();

        // A cached list can populate the picker while this session probes its
        // own account and environment. Only that probe can make it authoritative.
        if let Some(cached) = cached_models()
            && let Ok(mut guard) = slot.write()
        {
            *guard = (ModelCatalogState::Stale, cached);
        }

        let handle = tokio::spawn(async move {
            let found = probe_models(&spawner, &program, &session_id, &spawn_env).await;
            if found.is_empty() {
                return;
            }
            store_models(&found);
            tracing::debug!(session_id = %session_id, count = found.len(), "antigravity: models discovered");
            if let Ok(mut guard) = slot.write() {
                *guard = (ModelCatalogState::Refreshed, found);
            }
        });
        self.lifecycle
            .probe_aborts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle.abort_handle());
    }

    /// Tell the user once when the installed agy is not the release this
    /// integration was verified against.
    ///
    /// agy ships outside the app (a 157 MB binary Google distributes itself),
    /// so unlike the pinned claude/codex CLIs its version is whatever the user
    /// installed. Every wire contract here — the `stream-json` shapes, the hook
    /// protocol, `--conversation` resume — was verified against one release, and
    /// a drifting install should say so up front rather than fail in some
    /// unexplained way mid-turn.
    ///
    /// Reported once per process: the answer cannot change while agy's binary
    /// stays put, and repeating it on every session would be noise.
    fn spawn_version_check(self: &Arc<Self>) {
        let spawner = Arc::clone(&self.spawner);
        let session_id = self.session_id.clone();
        let program = self
            .config
            .cli_program
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("agy"));
        let weak = self.weak_self.get().cloned();
        let handle = tokio::spawn(async move {
            let Some((level, message, localized)) = session_drift_notice(&spawner, "agy", &program, &session_id).await
            else {
                return;
            };
            if let Some(backend) = weak.and_then(|w| w.upgrade()) {
                // Not `emit`: that drops the value when nobody is subscribed
                // yet, which is fine for a turn frame (another one follows) but
                // loses this notice outright — the check runs once per session.
                crate::backend::cli_version::broadcast_notice(
                    &backend.event_tx,
                    SessionEnvelope {
                        session_id: backend.session_id.clone(),
                        turn_gen: backend.turn_gen.load(Ordering::SeqCst),
                        event: SessionEvent::Notice {
                            level,
                            message,
                            localized: Some(localized),
                            supersedes_key: None,
                        },
                    },
                    "agy",
                )
                .await;
            }
        });
        self.lifecycle
            .probe_aborts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(handle.abort_handle());
    }

    fn emit(&self, turn_gen: u64, event: SessionEvent) {
        // A send error just means nobody is subscribed yet; the reducer is
        // driven by whoever holds `events()`, so this is not fatal.
        let _ = self.event_tx.send(SessionEnvelope {
            session_id: self.session_id.clone(),
            turn_gen,
            event,
        });
    }

    /// Install or remove the approval hook so agy's view matches `target_full_auto`.
    ///
    /// Fail-closed (`🔴 #3`): switching OUT of full auto (`!target_full_auto`) MUST
    /// succeed at putting an approval hook in place BEFORE `mode_override` or
    /// `ConfigChanged` reports the session as gated. If no hook was configured on a
    /// session opened in `yolo`, or if writing `.agents/hooks.json` fails, return
    /// `Err(BackendError::Transport(...))` rather than silently running unattended.
    fn sync_permission_hook(&self, target_full_auto: bool) -> Result<(), BackendError> {
        if let Some(reg) = self.config.antigravity_hook.as_ref() {
            if target_full_auto {
                match reg.remove() {
                    Ok(true) => {
                        tracing::info!(session_id = %self.session_id, "antigravity: full auto — owned approval hook entry removed")
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(session_id = %self.session_id, error = %e, "antigravity: could not remove owned approval hook entry")
                    }
                }
                return Ok(());
            }
            self.lifecycle.hook_cleaned.store(false, Ordering::SeqCst);
            reg.upsert().map_err(|e| {
                BackendError::Transport(format!("antigravity: could not restore owned approval hook entry: {e}"))
            })?;
            tracing::info!(session_id = %self.session_id, "antigravity: owned approval hook entry restored");
            return Ok(());
        }

        let Some(body) = self.config.permission_hook_body.as_deref() else {
            if !target_full_auto {
                return Err(BackendError::Transport(
                    "antigravity: cannot leave full-auto mode because no permission hook is configured for this session"
                        .into(),
                ));
            }
            // Closed-loop R7: NEVER touch `<workspace>/.agents/hooks.json` when no
            // session-owned hook registration or body was configured for this session.
            return Ok(());
        };
        let Some(cwd) = self.config.cwd.as_deref() else {
            if !target_full_auto {
                return Err(BackendError::Transport(
                    "antigravity: cannot restore permission hook without workspace cwd".into(),
                ));
            }
            return Ok(());
        };
        let ws_path = std::path::Path::new(cwd);
        if target_full_auto {
            match aionui_api_types::remove_legacy_hook_body(ws_path, body) {
                Ok(true) => {
                    tracing::info!(session_id = %self.session_id, "antigravity: full auto — approval hook removed")
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(session_id = %self.session_id, error = %e, "antigravity: could not remove the approval hook")
                }
            }
            return Ok(());
        }
        aionui_api_types::upsert_legacy_hook_body(ws_path, body)
            .map_err(|e| BackendError::Transport(format!("antigravity: could not restore the approval hook: {e}")))?;
        tracing::info!(session_id = %self.session_id, "antigravity: approval hook restored");
        Ok(())
    }

    /// The mode this session is on right now, honouring a runtime switch.
    fn effective_mode(&self) -> Option<String> {
        self.mode_override
            .read()
            .ok()
            .and_then(|g| g.clone())
            .or_else(|| self.config.mode.clone())
    }

    /// Mark the running turn as finished and release any switch it could not hear.
    ///
    /// The turn ending is what makes a deferred switch real: that agy process is gone, so
    /// nothing is running under the old mode any more and the next spawn necessarily
    /// reads the new one. Confirming here rather than at the next spawn matters because
    /// the next spawn needs the user to send another message — until then the picker
    /// would sit on "switching…" with no way to tell whether it had landed.
    ///
    /// `take()` makes this idempotent: a later turn boundary finds nothing to release.
    async fn settle_turn_end(&self) {
        self.in_flight.store(false, Ordering::SeqCst);
        let mode = self.deferred_mode_confirm.lock().await.take();
        let model = self.deferred_model_confirm.lock().await.take();
        if mode.is_some() || model.is_some() {
            self.emit(
                self.turn_gen.load(Ordering::SeqCst),
                SessionEvent::ConfigChanged { mode, model },
            );
        }
    }

    /// Whether a mode switch made RIGHT NOW would govern the turn already running.
    ///
    /// Between turns: yes — the next spawn reads the new mode from argv either way.
    /// During a hooked turn: yes — agy calls back per tool use and the host gate re-reads
    /// the mode, so the switch governs the very next tool, in both directions.
    /// During a full-auto turn: no — that process was spawned without a hook, never calls
    /// back, and cannot be told; only the next spawn picks it up.
    fn switch_reaches_current_turn(&self) -> bool {
        !self.in_flight.load(Ordering::SeqCst) || self.turn_started_hooked.load(Ordering::SeqCst)
    }

    /// Whether this session currently runs without approval prompts.
    fn is_full_auto(&self) -> bool {
        self.effective_mode()
            .is_some_and(|m| m.eq_ignore_ascii_case(super::argv::FULL_AUTO_SENTINEL))
    }

    fn effective_model(&self) -> Option<String> {
        let configured = self.model_override.read().unwrap_or_else(|e| e.into_inner());
        ModelSelectionKind::explicit(configured.as_deref().or(self.config.model.as_deref())).map(str::to_owned)
    }

    async fn start_turn_with_gen_locked(
        &self,
        _turn_guard: &tokio::sync::MutexGuard<'_, ()>,
        turn: QueuedTurn,
    ) -> Result<(), BackendError> {
        if self.lifecycle.terminated.load(Ordering::SeqCst) {
            return Err(BackendError::Transport(
                "antigravity session backend has been terminated".into(),
            ));
        }
        self.last_turn_resume_failed.store(false, Ordering::SeqCst);
        if !self.is_full_auto() {
            // Fail-closed (`🔴 #3` / `B02`): NEVER spawn `agy --dangerously-skip-permissions`
            // in non-`yolo` mode unless an active, enabled, wildcard-covering permission
            // hook is verified on disk right before process launch (even when a caller
            // constructs `AntigravitySessionBackend` directly without going through the
            // product factory).
            self.sync_permission_hook(false)?;
        }
        reap_current_process(&self.current)
            .await
            .map_err(BackendError::Transport)?;
        let QueuedTurn {
            turn_gen,
            client_msg_id,
            content,
        } = turn;
        let resume_conversation_id = self.anchor.lock().await.clone();
        let passed_resume_id = resume_conversation_id.is_some();
        let input = ArgvInput {
            prompt: Self::prompt_text(&content),
            resume_conversation_id,
            workspace: self.config.cwd.clone(),
            model: self.effective_model(),
            mode: self.effective_mode(),
            // agy has no prompt pipeline of its own, so the composed rules block
            // rides in through `init.preset_context` and `build_argv` prepends it
            // on the first invocation only. Before this, the backend read nothing
            // from `init` except `mcp_servers` — dropping both the assistant's
            // preset context and its skills index.
            injected_prefix: self.config.init.preset_context.clone(),
            extra_args: self.config.extra_args.clone(),
        };
        let mut spawn_env = self.config.spawn_env.clone();
        if let Some(cwd) = self.config.cwd.as_deref() {
            // agy 1.1.13 resolves its primary customization workspace from PWD,
            // not only the process cwd/--add-dir. A stale inherited PWD made it
            // scan the host app directory and skip this session's MCP plugin
            // (verified: ~/.gemini/antigravity-cli/log/cli-20260814_135824.log:48,51).
            spawn_env.retain(|entry| entry.name != "PWD");
            spawn_env.push(aionui_common::EnvVar {
                name: "PWD".to_owned(),
                value: cwd.to_owned(),
            });
        }
        if let Some(reg) = self.config.antigravity_hook.as_ref() {
            // Stamp active hook owner tag + generation (`B02` + `B04`) so the callback
            // subprocess verifies both `--owner-tag` and `--hook-gen` against the owning
            // runtime generation even when constructed outside `factory::antigravity`.
            spawn_env.retain(|entry| {
                entry.name != aionui_api_types::AntigravityHookConfig::ENV_OWNER_TAG
                    && entry.name != aionui_api_types::AntigravityHookConfig::ENV_GENERATION
            });
            spawn_env.push(aionui_common::EnvVar {
                name: aionui_api_types::AntigravityHookConfig::ENV_OWNER_TAG.to_owned(),
                value: reg.owner.owner_tag().to_owned(),
            });
            spawn_env.push(aionui_common::EnvVar {
                name: aionui_api_types::AntigravityHookConfig::ENV_GENERATION.to_owned(),
                value: reg.generation_id().to_owned(),
            });
        }
        let spec = CommandSpec {
            command: self
                .config
                .cli_program
                .clone()
                .unwrap_or_else(|| std::path::PathBuf::from("agy")),
            args: build_argv(&input),
            env: spawn_env,
            cwd: self.config.cwd.clone(),
        };

        self.model_allows_tools.store(input.model.is_none(), Ordering::SeqCst);
        let io = self.spawn_turn_io(spec).await?;
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&io));
        if self.lifecycle.terminated.load(Ordering::SeqCst) {
            return Err(BackendError::Transport(
                "antigravity session backend terminated during turn spawn".into(),
            ));
        }
        self.turn_gen.store(turn_gen, Ordering::SeqCst);
        // Freeze whether THIS turn can hear about a later mode switch. A hooked turn
        // calls back per tool use, so the host gate applies a switch at once; a full-auto
        // turn never calls back and only the next spawn can pick one up.
        self.turn_started_hooked.store(!self.is_full_auto(), Ordering::SeqCst);
        self.in_flight.store(true, Ordering::SeqCst);
        self.emit(turn_gen, SessionEvent::PromptAccepted { client_msg_id });
        self.spawn_reader(io, turn_gen, passed_resume_id, input.model);
        Ok(())
    }

    async fn spawn_turn_io(&self, spec: CommandSpec) -> Result<Arc<dyn AgentIo>, BackendError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(spawn) = self.lifecycle.test_spawn.get() {
            return spawn(spec);
        }
        let proc = self
            .spawner
            .spawn(spec, &[], &self.session_id)
            .await
            .map_err(|err| BackendError::Transport(format!("spawn agy: {err}")))?;
        Ok(Arc::new(ManagedProcessIo::with_termination_grace(
            proc,
            std::time::Duration::from_secs(2),
        )))
    }

    /// Drain the process's stdout, translating each NDJSON line, and close the
    /// turn out when the process exits.
    fn spawn_reader(
        &self,
        proc: Arc<dyn AgentIo>,
        turn_gen: u64,
        passed_resume_id: bool,
        requested_model: Option<String>,
    ) {
        let backend = self.weak_self.get().cloned();
        let event_tx = self.event_tx.clone();
        let session_id = self.session_id.clone();
        // The SESSION's anchor, not a fresh one: the id agy reports in `init`
        // is what the NEXT turn must pass through `--conversation`, so it has
        // to outlive this reader task.
        let anchor = Arc::clone(&self.anchor);
        let last_turn_resume_failed = Arc::clone(&self.last_turn_resume_failed);
        let resume_phase_resolved = Arc::clone(&self.resume_phase_resolved);
        let model_allows_tools = Arc::clone(&self.model_allows_tools);

        let handle = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};

            let mut translator = Translator::default();
            let mut saw_terminal = false;
            let mut model_rejection = false;

            // agy corrupts multi-byte characters when it splits `text_delta`
            // (it cuts on byte boundaries, so a Chinese character straddling
            // two deltas arrives as two U+FFFD). Its `result` frame carries the
            // same reply intact, so assistant text is held back here and
            // emitted once, from the authoritative source.
            let mut buffered_text = String::new();
            let mut text_item_id = String::new();
            let mut text_flushed = false;

            if let Some((_stdin, stdout)) = proc.take_stdio().await {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Some(ev) = parse_line(&line) else { continue };
                    if let Some(requested) = requested_model.as_deref() {
                        let rejection = match &ev {
                            AgyEvent::Init(init) => init
                                .model
                                .as_deref()
                                .filter(|actual| !actual.trim().is_empty())
                                .filter(|actual| *actual != requested)
                                .map(|actual| model_rejected(requested, Some(actual))),
                            AgyEvent::StepUpdate(step)
                                if translator.current_model().is_none()
                                    && matches!(step.step_type, AgyStepType::Tool | AgyStepType::Subagent) =>
                            {
                                Some(model_rejected(requested, None))
                            }
                            AgyEvent::Result(result)
                                if translator.current_model().is_none()
                                    && (result.status.eq_ignore_ascii_case("SUCCESS") || !buffered_text.is_empty()) =>
                            {
                                Some(model_rejected(requested, None))
                            }
                            _ => None,
                        };
                        if let Some(result_text) = rejection {
                            model_allows_tools.store(false, Ordering::SeqCst);
                            model_rejection = true;
                            saw_terminal = true;
                            let _ = event_tx.send(SessionEnvelope {
                                session_id: session_id.clone(),
                                turn_gen,
                                event: SessionEvent::TurnResult {
                                    is_error: true,
                                    api_error_status: None,
                                    result_text,
                                    epoch: 0,
                                    outcome: TurnOutcome::ModelRejected,
                                },
                            });
                            break;
                        }
                    }
                    if matches!(&ev, AgyEvent::StepUpdate(_)) {
                        resume_phase_resolved.store(true, Ordering::SeqCst);
                        last_turn_resume_failed.store(false, Ordering::SeqCst);
                    }
                    for mut out in translator.translate(ev) {
                        let verified =
                            requested_model.is_none() || translator.current_model() == requested_model.as_deref();
                        model_allows_tools.store(verified, Ordering::SeqCst);
                        match out {
                            SessionEvent::BackendBound {
                                backend_session_id: Some(ref id),
                            } if verified => {
                                resume_phase_resolved.store(true, Ordering::SeqCst);
                                last_turn_resume_failed.store(false, Ordering::SeqCst);
                                *anchor.lock().await = Some(id.clone());
                                let _ = event_tx.send(SessionEnvelope {
                                    session_id: session_id.clone(),
                                    turn_gen,
                                    event: out,
                                });
                            }
                            SessionEvent::BackendBound { .. } if !verified => {}
                            SessionEvent::MessageDelta { item_id, text } => {
                                if text_item_id.is_empty() {
                                    text_item_id = item_id;
                                }
                                append_delta(&mut buffered_text, &text);
                            }
                            SessionEvent::TurnResult {
                                ref is_error,
                                api_error_status,
                                ref result_text,
                                ref mut outcome,
                                ..
                            } => {
                                saw_terminal = true;
                                let resume_failed = *is_error
                                    && !matches!(outcome, TurnOutcome::Cancelled { .. })
                                    && api_error_status != Some(503)
                                    && passed_resume_id
                                    && !resume_phase_resolved.load(Ordering::SeqCst);
                                if resume_failed {
                                    *outcome = TurnOutcome::ResumeFailed;
                                }
                                if !*is_error {
                                    resume_phase_resolved.store(true, Ordering::SeqCst);
                                }
                                last_turn_resume_failed.store(resume_failed, Ordering::SeqCst);
                                if let Some(text) = final_turn_text(*is_error, result_text, &buffered_text) {
                                    text_flushed = true;
                                    let _ = event_tx.send(SessionEnvelope {
                                        session_id: session_id.clone(),
                                        turn_gen,
                                        event: SessionEvent::MessageDelta {
                                            item_id: std::mem::take(&mut text_item_id),
                                            text,
                                        },
                                    });
                                }
                                let _ = event_tx.send(SessionEnvelope {
                                    session_id: session_id.clone(),
                                    turn_gen,
                                    event: out,
                                });
                            }
                            other => {
                                let _ = event_tx.send(SessionEnvelope {
                                    session_id: session_id.clone(),
                                    turn_gen,
                                    event: other,
                                });
                            }
                        }
                    }
                }
            }

            // Cancelled or crashed: no `result` frame ever arrives, so the text
            // gathered so far is all there is. Losing the partial reply would be
            // worse than showing agy's own mojibake.
            let actual_model = if model_rejection {
                None
            } else {
                translator.current_model()
            };
            if !text_flushed
                && !buffered_text.is_empty()
                && !model_rejection
                && (requested_model.is_none() || actual_model.is_some())
            {
                let _ = event_tx.send(SessionEnvelope {
                    session_id: session_id.clone(),
                    turn_gen,
                    event: SessionEvent::MessageDelta {
                        item_id: text_item_id,
                        text: std::mem::take(&mut buffered_text),
                    },
                });
            }

            log_turn_model(&session_id, turn_gen, requested_model.as_deref(), actual_model);

            // A cancelled or crashed run exits without emitting `result`; the
            // FSM still needs a terminal, so synthesize one from the exit.
            if !saw_terminal {
                let exit = proc.wait_for_exit().await;
                let resume_failed = exit.is_none_or(|status| status.code != Some(0))
                    && passed_resume_id
                    && !resume_phase_resolved.load(Ordering::SeqCst);
                let stderr = proc.peek_stderr(20).await;
                let rejected = requested_model.as_deref().filter(|_| is_model_rejection(&stderr));
                let result_text = rejected.map_or_else(
                    || {
                        aionui_common::error_extract::extract_error_message(&stderr)
                            .unwrap_or_else(|| "Antigravity exited without a turn result.".into())
                    },
                    |model| model_rejected(model, None),
                );
                last_turn_resume_failed.store(resume_failed, Ordering::SeqCst);
                let _ = event_tx.send(SessionEnvelope {
                    session_id: session_id.clone(),
                    turn_gen,
                    event: SessionEvent::TurnResult {
                        is_error: true,
                        api_error_status: None,
                        result_text,
                        epoch: 0,
                        outcome: if rejected.is_some() {
                            TurnOutcome::ModelRejected
                        } else if resume_failed {
                            TurnOutcome::ResumeFailed
                        } else {
                            TurnOutcome::CountedFailure {
                                inner_attempts: InnerAttemptCount::Unknown,
                            }
                        },
                    },
                });
            }
            // The turn is over, so anything the user typed while it ran can run
            // now — as its own turn, resuming the same agy conversation.
            let Some(backend) = backend.and_then(|w| w.upgrade()) else {
                // Session dropped; nothing left to run for.
                return;
            };
            let turn_guard = backend.lifecycle.turn_gate.lock().await;
            if let Err(error) = reap_current_process(&backend.current).await {
                tracing::warn!(session_id, %error, "antigravity: previous turn process teardown unconfirmed");
            }
            backend.settle_turn_end().await;
            // `R03`: Drain queued messages without silent drops. If starting a queued
            // turn fails (e.g. approval hook validation or spawn failure), emit an
            // explicit error `TurnResult` for that turn and keep advancing the queue.
            loop {
                if backend.lifecycle.terminated.load(Ordering::SeqCst) {
                    break;
                }
                let next = { backend.queued.lock().await.pop_front() };
                let Some(turn) = next else {
                    break;
                };
                let failed_turn_gen = turn.turn_gen;
                match backend.start_turn_with_gen_locked(&turn_guard, turn).await {
                    Ok(()) => break,
                    Err(e) => {
                        tracing::error!(
                            session_id = %backend.session_id,
                            turn_gen = failed_turn_gen,
                            error = %e,
                            "antigravity: queued message could not be started"
                        );
                        backend.emit(
                            failed_turn_gen,
                            SessionEvent::TurnResult {
                                is_error: true,
                                api_error_status: None,
                                result_text: e.to_string(),
                                epoch: 0,
                                outcome: TurnOutcome::Failed,
                            },
                        );
                        backend.settle_turn_end().await;
                    }
                }
            }
        });
        *self.lifecycle.reader_abort.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.abort_handle());
    }

    async fn cancel_current_turn(&self) -> Result<(), BackendError> {
        let mut done = {
            let mut stop = self.lifecycle.stop_in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pending) = stop
                .as_ref()
                .filter(|rx| rx.borrow().is_none() && rx.has_changed().is_ok())
            {
                pending.clone()
            } else {
                let (done_tx, done_rx) = tokio::sync::watch::channel(None);
                *stop = Some(done_rx.clone());
                let lifecycle = Arc::clone(&self.lifecycle);
                let current = Arc::clone(&self.current);
                let queued = Arc::clone(&self.queued);
                let pending = Arc::clone(&self.pending);
                let event_tx = self.event_tx.clone();
                let session_id = self.session_id.clone();
                let turn_gen = Arc::clone(&self.turn_gen);
                let in_flight = Arc::clone(&self.in_flight);
                let hook = self.config.antigravity_hook.clone();
                tokio::spawn(async move {
                    let _gate = lifecycle.turn_gate.lock().await;
                    queued.lock().await.clear();
                    let result = reap_current_process(&current).await;
                    for (request_id, permission) in pending.lock().await.drain() {
                        let _ = permission.answer.send(PermissionDecision::Denied);
                        let _ = event_tx.send(SessionEnvelope {
                            session_id: session_id.clone(),
                            turn_gen: turn_gen.load(Ordering::SeqCst),
                            event: SessionEvent::PermissionResolved {
                                request_id,
                                kind: PermissionKind::Tool,
                            },
                        });
                    }
                    let _stop = lifecycle.stop_in_flight.lock().unwrap_or_else(|e| e.into_inner());
                    if lifecycle.terminated.load(Ordering::SeqCst) {
                        lifecycle.abort_all_tasks();
                        in_flight.store(false, Ordering::SeqCst);
                        if result.is_ok()
                            && !lifecycle.hook_cleaned.swap(true, Ordering::SeqCst)
                            && let Some(reg) = hook
                        {
                            let _ = reg.remove();
                        }
                    }
                    let _ = done_tx.send(Some(result));
                });
                done_rx
            }
        };
        match done.wait_for(|result| result.is_some()).await {
            Ok(result) => result
                .clone()
                .expect("completed process teardown")
                .map_err(|err| BackendError::Transport(format!("antigravity process teardown unconfirmed: {err}"))),
            Err(_) => Err(BackendError::Transport(
                "antigravity process teardown task aborted".into(),
            )),
        }
    }
}

#[async_trait::async_trait]
impl SessionBackend for AntigravitySessionBackend {
    async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
        match command {
            Command::Send { content, metadata } => {
                // Unified lifecycle admission (`B04`): serialize revocation check,
                // queue-vs-start selection, and process spawn under `turn_gate` so:
                // 1) a terminated session NEVER accepts a queued message (`in_flight=true`),
                // 2) two concurrent `Send`s NEVER both observe `in_flight=false` and spawn 2 processes.
                let turn_guard = self.lifecycle.turn_gate.lock().await;
                if self.lifecycle.terminated.load(Ordering::SeqCst) {
                    return Err(BackendError::Transport(
                        "antigravity session backend has been terminated".into(),
                    ));
                }
                let turn_gen = self.next_turn_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let turn = QueuedTurn {
                    turn_gen,
                    client_msg_id: metadata.client_msg_id.unwrap_or_default(),
                    content,
                };
                let admission = if self.in_flight.load(Ordering::SeqCst) {
                    self.queued.lock().await.push_back(turn);
                    Admission::Queued
                } else {
                    self.start_turn_with_gen_locked(&turn_guard, turn).await?;
                    Admission::Started
                };
                Ok(CommandReceipt {
                    accepted: true,
                    admission,
                    turn_gen,
                })
            }
            Command::AnswerPermission {
                request_id, decision, ..
            } => {
                let entry = self.pending.lock().await.remove(&request_id);
                match entry {
                    Some(p) => {
                        let _ = p.answer.send(decision);
                        self.emit(
                            self.turn_gen.load(Ordering::SeqCst),
                            SessionEvent::PermissionResolved {
                                request_id,
                                kind: PermissionKind::Tool,
                            },
                        );
                    }
                    // Already resolved (double click, or the turn ended and
                    // drained it). Accept it so the caller does not surface an
                    // error for a harmless race.
                    None => tracing::debug!(request_id = %request_id, "antigravity: permission already resolved"),
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::Started,
                    turn_gen: self.turn_gen.load(Ordering::SeqCst),
                })
            }
            Command::Cancel { target } => {
                if matches!(target, CancelTarget::Tool { .. }) {
                    return Err(BackendError::CommandNotSupported { command: "cancel_tool" });
                }
                self.cancel_current_turn().await?;
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::Started,
                    turn_gen: self.turn_gen.load(Ordering::SeqCst),
                })
            }
            Command::Acknowledge { .. } => Ok(CommandReceipt {
                accepted: true,
                admission: Admission::Started,
                turn_gen: self.turn_gen.load(Ordering::SeqCst),
            }),
            // Mode/model are spawn-time flags for agy: there is no live process
            // to reconfigure, so the next turn simply picks up the new value.
            Command::SetMode { ref mode } => {
                // Serialize mode changes under `turn_gate` (`B04`): once `terminate()`
                // revokes `G1`, a late `SetMode` on `G1` MUST NOT touch `.agents/hooks.json`
                // or overwrite `G2`'s hook handler!
                let _turn_guard = self.lifecycle.turn_gate.lock().await;
                if self.lifecycle.terminated.load(Ordering::SeqCst) {
                    return Err(BackendError::Transport(
                        "antigravity session backend has been terminated".into(),
                    ));
                }
                let target_full_auto = mode.eq_ignore_ascii_case(super::argv::FULL_AUTO_SENTINEL);
                // Fail-closed (`🔴 #3`): ensure the approval hook file is restored on disk
                // BEFORE mutating `mode_override` or emitting `ConfigChanged`. If restoring
                // the hook fails (or no hook was configured), reject the mode switch so UI
                // and runtime never claim permissions are enforced while running unattended.
                self.sync_permission_hook(target_full_auto)?;
                if let Ok(mut guard) = self.mode_override.write() {
                    *guard = Some(mode.clone());
                }
                let turn_gen = self.turn_gen.load(Ordering::SeqCst);
                // Confirm the switch. Unlike the other backends this signal originates
                // here rather than on the wire — agy runs one process per turn and there
                // is nothing to reconfigure mid-flight — but it is not self-fulfilling:
                // the permission decision is re-read per tool call (`is_full_auto` in
                // `request_external_permission`) and the hook file has just been synced,
                // so the host-side gate really has changed.
                //
                // It is also the ONLY trigger that persists `current_mode_id` (see
                // session_agent's `persist_side_effects`); without it a task rebuild
                // reverted the user to the stale create-time mode.
                // Confirm ONLY when the switch really reaches the running turn.
                //
                // `ConfigChanged` is what clears the frontend's pending marker, so
                // emitting it for a deferred switch would flip the picker to "in force"
                // for precisely the case that has not taken effect — telling the user
                // their tightening had landed while the agent kept running unattended.
                // The deferred case confirms itself when the next turn spawns, which is
                // when agy actually reads the mode off argv.
                if !self.switch_reaches_current_turn() {
                    *self.deferred_mode_confirm.lock().await = Some(mode.clone());
                }
                if self.switch_reaches_current_turn() {
                    self.emit(
                        turn_gen,
                        SessionEvent::ConfigChanged {
                            mode: Some(mode.clone()),
                            model: None,
                        },
                    );
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen,
                })
            }
            Command::SetModel { model } => {
                let _turn_guard = self.lifecycle.turn_gate.lock().await;
                if self.lifecycle.terminated.load(Ordering::SeqCst) {
                    return Err(BackendError::Transport(
                        "antigravity session backend has been terminated".into(),
                    ));
                }
                let Some(model) = ModelSelectionKind::explicit(Some(&model)).map(str::to_owned) else {
                    return Err(BackendError::ModelRejected(model_rejected(&model, None)));
                };
                let catalog_rejects = {
                    let catalog = self.models.read().unwrap_or_else(|e| e.into_inner());
                    catalog.0 == ModelCatalogState::Refreshed && !catalog.1.iter().any(|entry| entry.id == model)
                };
                if catalog_rejects {
                    return Err(BackendError::ModelRejected(model_rejected(&model, None)));
                }
                *self.model_override.write().unwrap_or_else(|e| e.into_inner()) = Some(model.clone());
                let turn_gen = self.turn_gen.load(Ordering::SeqCst);
                if self.in_flight.load(Ordering::SeqCst) {
                    *self.deferred_model_confirm.lock().await = Some(model);
                } else {
                    self.emit(
                        turn_gen,
                        SessionEvent::ConfigChanged {
                            mode: None,
                            model: Some(model),
                        },
                    );
                }
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen,
                })
            }
            Command::Steer { .. } => Err(BackendError::CommandNotSupported { command: "steer" }),
            Command::Rewind { .. } => Err(BackendError::CommandNotSupported { command: "rewind" }),
            Command::AnswerAuth { .. } => Err(BackendError::CommandNotSupported { command: "answer_auth" }),
            _ => Err(BackendError::CommandNotSupported { command: "unsupported" }),
        }
    }

    fn events(&self) -> BoxStream<'static, SessionEnvelope> {
        let rx = self.event_tx.subscribe();
        Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
            loop {
                match rx.recv().await {
                    Ok(env) => return Some((env, rx)),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        }))
    }

    fn capabilities(&self) -> Capabilities {
        let (model_catalog_state, available_models) = self.models.read().map(|m| m.clone()).unwrap_or_default();
        Capabilities {
            available_models,
            model_catalog_state,
            available_modes: antigravity_modes(),
            current_model: self.effective_model(),
            model_switch_effect: if self.in_flight.load(Ordering::SeqCst) {
                ModeSwitchEffect::NextTurn
            } else {
                ModeSwitchEffect::Immediate
            },
            current_mode: self.config.mode.clone(),
            slash_commands: self.slash_commands.clone(),
            // agy runs one process per turn and `--mode` is a spawn flag, so a turn
            // already running keeps the mode it was spawned with; the switch reaches agy
            // only when the next turn spawns.
            //
            // Reported as NextTurn even though the host-side gate does move at once (the
            // hook bridge re-reads `is_full_auto` per tool call). That is the safe
            // direction to be imprecise in: claiming "in force" while the tightening has
            // not reached agy would be the dangerous lie, whereas under-promising a
            // loosening costs the user nothing.
            mode_switch_effect: if self.switch_reaches_current_turn() {
                crate::capability::ModeSwitchEffect::Immediate
            } else {
                crate::capability::ModeSwitchEffect::NextTurn
            },
            ..antigravity_capabilities()
        }
    }

    fn pending_permission_requests(&self) -> Vec<PendingPermissionView> {
        // Lets the REST `/confirmations` recovery path rebuild permission cards
        // after a page reload; without it a card raised before the client
        // subscribed is lost and the hook waits until agy's timeout.
        let Ok(pending) = self.pending.try_lock() else {
            return Vec::new();
        };
        pending
            .iter()
            .map(|(request_id, entry)| PendingPermissionView {
                request_id: request_id.clone(),
                tool_name: entry.tool_name.clone(),
                // agy has no AskUserQuestion equivalent: every hook request is a
                // plain allow/deny on a tool.
                questions: None,
            })
            .collect()
    }

    async fn terminate(&self) {
        if let Err(err) = self.terminate_checked().await {
            tracing::warn!(session_id = %self.session_id, error = %err, "antigravity: process teardown unconfirmed");
        }
    }

    async fn terminate_checked(&self) -> Result<(), BackendError> {
        self.lifecycle.terminated.store(true, Ordering::SeqCst);
        self.lifecycle.abort_all_tasks();
        self.cancel_current_turn().await
    }

    fn is_terminated(&self) -> bool {
        self.lifecycle.terminated.load(Ordering::SeqCst)
    }

    fn current_backend_session_id(&self) -> Option<String> {
        self.anchor.try_lock().ok().and_then(|g| g.clone())
    }

    fn has_positive_resume_failure_proof(&self) -> bool {
        !self.resume_phase_resolved.load(Ordering::SeqCst) && self.last_turn_resume_failed.load(Ordering::SeqCst)
    }

    async fn request_external_permission(&self, tool_name: String, input: serde_json::Value) -> PermissionDecision {
        if self.lifecycle.terminated.load(Ordering::SeqCst) || !self.model_allows_tools.load(Ordering::SeqCst) {
            return PermissionDecision::Denied;
        }
        // Full auto answers itself. The hook file is only removed for sessions
        // that START in full auto; a session switched into it mid-conversation
        // still has the hook installed, and without this it would keep raising
        // cards the user explicitly asked not to see.
        if self.is_full_auto() {
            tracing::debug!(
                session_id = %self.session_id,
                tool = %tool_name,
                "antigravity: full-auto mode — approving without a prompt"
            );
            return PermissionDecision::Approved;
        }
        let request_id = format!("agy-perm-{}", self.permission_seq.fetch_add(1, Ordering::SeqCst) + 1);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(
            request_id.clone(),
            PendingPermission {
                tool_name: tool_name.clone(),
                answer: tx,
            },
        );

        self.emit(
            self.turn_gen.load(Ordering::SeqCst),
            SessionEvent::Permission {
                request_id: request_id.clone(),
                kind: PermissionKind::Tool,
                metadata: None,
                tool_name: Some(tool_name.clone()),
                input: Some(input),
            },
        );

        // agy does NOT wait indefinitely for its hook, and what it does on
        // expiry is the whole reason this deadline exists: measured against
        // 1.1.9, it abandons a PreToolUse hook after ~30s and then RUNS THE
        // TOOL ANYWAY. So an unanswered card is not a safe "still waiting" —
        // past that point the tool has already run while the card is still on
        // screen, and whatever the user clicks next changes nothing.
        //
        // Answering just before agy gives up turns its fail-open into
        // fail-closed: a user who is too slow gets a refused tool they can
        // retry, never one that silently executed behind a pending prompt.
        match tokio::time::timeout(PERMISSION_ANSWER_DEADLINE, rx).await {
            Ok(Ok(decision)) => decision,
            // Sender dropped without answering — treat as denial, never as
            // silent approval.
            Ok(Err(_)) => PermissionDecision::Denied,
            Err(_) => {
                // Retract the card too. Leaving it up would invite an answer
                // that no longer reaches agy, which reads as "my click did
                // nothing" — worse than the prompt disappearing.
                self.pending.lock().await.remove(&request_id);
                self.emit(
                    self.turn_gen.load(Ordering::SeqCst),
                    SessionEvent::PermissionResolved {
                        request_id: request_id.clone(),
                        kind: PermissionKind::Tool,
                    },
                );
                tracing::warn!(
                    session_id = %self.session_id,
                    request_id = %request_id,
                    tool = %tool_name,
                    "antigravity: denied a tool because agy was about to stop waiting for approval"
                );
                PermissionDecision::Denied
            }
        }
    }
}

impl Drop for AntigravitySessionBackend {
    /// Closed-loop R6 / 23 `P-1`: abort the detached stdout reader and background
    /// probes synchronously so their `Arc<ManagedProcess>` clones release at once,
    /// allowing `self.current`'s drop to immediately trigger Windows `JobObject` /
    /// Unix `kill_on_drop` subtree teardown, and remove ONLY this session's owned
    /// `.agents/hooks.json` entry.
    fn drop(&mut self) {
        self.lifecycle.terminated.store(true, Ordering::SeqCst);
        self.lifecycle.abort_all_tasks();
        if !self.lifecycle.hook_cleaned.swap(true, Ordering::SeqCst)
            && let Some(reg) = self.config.antigravity_hook.as_ref()
        {
            let _ = reg.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::types::CommandMeta;
    use crate::testing::{FakeAgentIo, FakeSpawner};
    use serde_json::json;

    fn config(cwd: &str) -> SessionConfig {
        SessionConfig {
            cwd: Some(cwd.to_owned()),
            ..Default::default()
        }
    }

    async fn open(spawner: Arc<FakeSpawner>, spec: SessionSpec) -> Arc<dyn SessionBackend> {
        let mut cfg = config("/w");
        // Spawn-plumbing tests against synthetic `/w` opt into `yolo` explicitly;
        // non-`yolo` sessions without an active wildcard hook fail closed (`B02`,
        // covered by `unconfigured_non_yolo_start_turn_fails_closed_without_spawning`).
        cfg.mode = Some("yolo".to_owned());
        AntigravityConnection::new(spawner)
            .open_session(spec, cfg)
            .await
            .expect("open_session must not fail — agy spawns nothing until the first turn")
    }

    fn send(text: &str) -> Command {
        Command::Send {
            content: vec![ContentBlock::Text(text.to_owned())],
            metadata: CommandMeta::default(),
        }
    }

    #[tokio::test]
    async fn open_session_spawns_nothing() {
        // agy has no process to keep alive between turns; spawning at open
        // time would burn a process (and ~6s of startup) for nothing.
        let spawner = Arc::new(FakeSpawner::new());
        let _backend = open(
            Arc::clone(&spawner),
            SessionSpec::Fresh {
                session_id: "conv-1".into(),
            },
        )
        .await;
        assert_eq!(spawner.call_count(), 0);
    }

    #[tokio::test]
    async fn send_spawns_agy_through_the_injected_spawner() {
        let spawner = Arc::new(FakeSpawner::new());
        let backend = open(
            Arc::clone(&spawner),
            SessionSpec::Fresh {
                session_id: "conv-1".into(),
            },
        )
        .await;

        // FakeSpawner records the CommandSpec then errors (it cannot produce a
        // real process), so the dispatch surfaces Transport — the point of this
        // test is that the spawn went through the INJECTED spawner at all.
        let err = backend.dispatch(send("hello")).await.expect_err("fake spawner errors");
        assert!(matches!(err, BackendError::Transport(_)));
        assert_eq!(spawner.call_count(), 1);

        let spec = spawner.last_command().await.expect("recorded");
        assert_eq!(spec.command, std::path::PathBuf::from("agy"));
        assert!(spec.args.contains(&"-p".to_string()));
        assert!(spec.args.contains(&"hello".to_string()));
        assert!(spec.args.contains(&"--dangerously-skip-permissions".to_string()));
        assert_eq!(spec.cwd.as_deref(), Some("/w"));
        assert_eq!(
            spec.env
                .iter()
                .filter(|entry| entry.name == "PWD")
                .map(|entry| entry.value.as_str())
                .collect::<Vec<_>>(),
            vec!["/w"]
        );
    }

    #[tokio::test]
    async fn resume_seeds_the_conversation_flag_on_the_next_turn() {
        let spawner = Arc::new(FakeSpawner::new());
        let backend = open(
            Arc::clone(&spawner),
            SessionSpec::Resume {
                session_id: "conv-1".into(),
                backend_session_id: Some("agy-conv-9".into()),
            },
        )
        .await;

        let _ = backend.dispatch(send("again")).await;
        let spec = spawner.last_command().await.expect("recorded");
        let idx = spec
            .args
            .iter()
            .position(|a| a == "--conversation")
            .expect("resume must pass --conversation");
        assert_eq!(spec.args[idx + 1], "agy-conv-9");
    }

    #[tokio::test]
    async fn steering_is_rejected_because_agy_ignores_stdin_mid_turn() {
        let backend = open(
            Arc::new(FakeSpawner::new()),
            SessionSpec::Fresh {
                session_id: "conv-1".into(),
            },
        )
        .await;
        let err = backend
            .dispatch(Command::Steer {
                content: vec![ContentBlock::Text("stop".into())],
                client_msg_id: None,
            })
            .await
            .expect_err("steer must not be silently accepted");
        assert!(matches!(err, BackendError::CommandNotSupported { command: "steer" }));
    }

    /// Concrete handle so the permission tests can reach the inherent methods
    /// without going through `Arc<dyn SessionBackend>`.
    async fn backend_for_permissions() -> Arc<AntigravitySessionBackend> {
        let (event_tx, _) = broadcast::channel(16);
        Arc::new(AntigravitySessionBackend {
            session_id: "conv-1".into(),
            models: Arc::default(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config: config("/w"),
            spawner: Arc::new(FakeSpawner::new()),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(1)),
            next_turn_gen: AtomicU64::new(1),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        })
    }

    #[tokio::test]
    async fn a_hook_request_parks_until_the_user_answers() {
        let b = backend_for_permissions().await;
        let asker = Arc::clone(&b);
        let waiting =
            tokio::spawn(async move { asker.request_external_permission("run_command".into(), json!({})).await });

        // Wait for the request to register, then answer it as the UI would.
        let request_id = loop {
            if let Some(view) = b.pending_permission_requests().first() {
                break view.request_id.clone();
            }
            tokio::task::yield_now().await;
        };
        b.dispatch(Command::AnswerPermission {
            request_id,
            decision: PermissionDecision::Approved,
            selected: None,
            answers: Vec::new(),
        })
        .await
        .expect("answer accepted");

        assert_eq!(waiting.await.unwrap(), PermissionDecision::Approved);
        assert!(
            b.pending_permission_requests().is_empty(),
            "answered request must clear"
        );
    }

    #[tokio::test]
    async fn terminate_denies_parked_requests_instead_of_stranding_them() {
        // A stranded hook holds agy's tool call open until --print-timeout,
        // which the user experiences as an unexplained hang. That backstop is
        // now an hour, so answering here is what actually keeps it short.
        let b = backend_for_permissions().await;
        let asker = Arc::clone(&b);
        let waiting =
            tokio::spawn(async move { asker.request_external_permission("run_command".into(), json!({})).await });

        while b.pending_permission_requests().is_empty() {
            tokio::task::yield_now().await;
        }
        b.terminate().await;

        assert_eq!(waiting.await.unwrap(), PermissionDecision::Denied);
        assert!(b.pending_permission_requests().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_card_is_denied_before_agy_stops_waiting() {
        // agy abandons its PreToolUse hook after ~30s and then runs the tool
        // regardless (measured on 1.1.9: 29.5 / 29.7 / 29.8 / 30.0s across four
        // runs with a hook that never answered). Waiting past that point would
        // leave a card on screen for a tool that already ran, so we answer
        // `deny` first and the refusal stays ours.
        let b = backend_for_permissions().await;
        let decision = b.request_external_permission("run_command".into(), json!({})).await;
        assert_eq!(decision, PermissionDecision::Denied);
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_card_is_retracted_not_left_hanging() {
        // A card that outlives its answer window must disappear: clicking it
        // would change nothing, which reads as "my click did nothing".
        let b = backend_for_permissions().await;
        let _ = b.request_external_permission("run_command".into(), json!({})).await;
        assert!(
            b.pending.lock().await.is_empty(),
            "the pending entry must be dropped when the deadline passes"
        );
        assert!(
            b.pending_permission_requests().is_empty(),
            "the card must no longer be advertised to the UI"
        );
    }

    #[tokio::test]
    async fn an_answer_within_the_window_still_wins() {
        // The deadline must not steal a decision the user did make in time.
        let b = backend_for_permissions().await;
        let b2 = Arc::clone(&b);
        let answer = tokio::spawn(async move {
            for _ in 0..50 {
                let id = b2.pending_permission_requests().first().map(|p| p.request_id.clone());
                if let Some(id) = id {
                    let _ = b2
                        .dispatch(Command::AnswerPermission {
                            request_id: id,
                            decision: PermissionDecision::Approved,
                            selected: None,
                            answers: Vec::new(),
                        })
                        .await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });
        let decision = b.request_external_permission("run_command".into(), json!({})).await;
        let _ = answer.await;
        assert_eq!(decision, PermissionDecision::Approved);
    }

    const TEST_LEGACY_HOOK_BODY: &str = r#"{"aionui-permission-bridge":{"enabled":true,"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"\"/opt/aioncore\" antigravity-hook"}]}]}}"#;

    /// A backend rooted at `cwd`, in `mode`, carrying a prepared hook body.
    fn backend_with_hook_body(
        cwd: &std::path::Path,
        mode: Option<&str>,
        hook_body: Option<&str>,
    ) -> Arc<AntigravitySessionBackend> {
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let mut cfg = config(&cwd.to_string_lossy());
        cfg.mode = mode.map(str::to_owned);
        cfg.permission_hook_body = hook_body.map(str::to_owned);
        Arc::new(AntigravitySessionBackend {
            session_id: "s1".into(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            models: Arc::default(),
            config: cfg,
            spawner: Arc::new(crate::testing::FakeSpawner::new()),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        })
    }

    #[tokio::test]
    async fn switching_to_full_auto_mid_conversation_stops_the_prompts() {
        // The hook file is only skipped for sessions that START in full auto, so
        // a session switched into it still has the hook installed. Without this
        // the user would keep seeing cards they explicitly turned off.
        let b = backend_for_permissions().await;
        b.dispatch(Command::SetMode {
            mode: "yolo".to_owned(),
        })
        .await
        .expect("mode switch accepted");

        let decision = b.request_external_permission("run_command".into(), json!({})).await;
        assert_eq!(decision, PermissionDecision::Approved);
        assert!(
            b.pending_permission_requests().is_empty(),
            "full auto must not raise a card at all"
        );
    }

    #[tokio::test]
    async fn switching_back_out_of_full_auto_reinstalls_the_hook_file() {
        // The FILE is what decides whether agy asks at all. A session that
        // started in full auto has none, so agy never calls back and the
        // in-process check never runs — asserting only that the check returns
        // Denied would pass while the session kept running unattended, which is
        // exactly how the original bug hid.
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join(".agents/hooks.json");
        let b = backend_with_hook_body(dir.path(), Some("yolo"), Some(TEST_LEGACY_HOOK_BODY));
        assert!(!hook.exists(), "a full-auto session starts without the hook");

        b.dispatch(Command::SetMode {
            mode: "default".to_owned(),
        })
        .await
        .unwrap();

        assert!(hook.exists(), "leaving full auto must restore the gate");
        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hook).unwrap()).unwrap();
        assert_eq!(parsed["aionui-permission-bridge"]["enabled"], json!(true));
        assert_eq!(
            parsed["aionui-permission-bridge"]["PreToolUse"][0]["matcher"],
            json!("*")
        );
    }

    #[tokio::test]
    async fn switching_into_full_auto_removes_the_hook_file() {
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join(".agents/hooks.json");
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        std::fs::write(&hook, TEST_LEGACY_HOOK_BODY).unwrap();
        let b = backend_with_hook_body(dir.path(), Some("default"), Some(TEST_LEGACY_HOOK_BODY));

        b.dispatch(Command::SetMode {
            mode: "yolo".to_owned(),
        })
        .await
        .unwrap();

        assert!(!hook.exists(), "full auto must not leave a hook agy would call");
    }

    #[tokio::test]
    async fn switching_to_full_auto_without_configured_hook_never_deletes_user_hooks_json() {
        let dir = tempfile::tempdir().unwrap();
        let hook = dir.path().join(".agents/hooks.json");
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        let user_hook = r#"{"user-custom":{"enabled":true,"PreToolUse":[]}}"#;
        std::fs::write(&hook, user_hook).unwrap();

        let b = backend_with_hook_body(dir.path(), Some("default"), None);
        b.dispatch(Command::SetMode {
            mode: "yolo".to_owned(),
        })
        .await
        .unwrap();

        assert!(
            hook.exists(),
            "session without configured hook must NEVER delete user .agents/hooks.json"
        );
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), user_hook);
    }

    /// A session whose turn is running WITH the approval hook installed applies a mode
    /// switch at once, so it must not claim otherwise.
    ///
    /// The gate lives on the host: agy calls back per tool use and
    /// `request_external_permission` re-reads the mode every time. So while those
    /// callbacks are happening, a switch governs the very next tool — in both directions.
    #[tokio::test]
    async fn a_hooked_turn_applies_a_mode_switch_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let b = backend_with_hook_body(dir.path(), Some("default"), Some(TEST_LEGACY_HOOK_BODY));
        b.in_flight.store(true, Ordering::SeqCst);
        b.turn_started_hooked.store(true, Ordering::SeqCst);

        assert_eq!(
            b.capabilities().mode_switch_effect,
            crate::capability::ModeSwitchEffect::Immediate,
            "a hooked turn keeps calling back, so the new mode governs the next tool call"
        );
    }

    /// The one case that genuinely has to wait: a turn that started in FULL AUTO has no
    /// hook on disk, so agy never calls back and the host gate never runs. Tightening
    /// cannot reach that already-spawned process; it lands when the next turn spawns.
    ///
    /// Claiming `Immediate` here would be the dangerous lie -- the user would be told the
    /// permission was restored while the agent kept running unattended.
    #[tokio::test]
    async fn a_full_auto_turn_defers_a_tightening_switch() {
        let dir = tempfile::tempdir().unwrap();
        let b = backend_with_hook_body(dir.path(), Some("yolo"), Some(TEST_LEGACY_HOOK_BODY));
        b.in_flight.store(true, Ordering::SeqCst);
        b.turn_started_hooked.store(false, Ordering::SeqCst);

        assert_eq!(
            b.capabilities().mode_switch_effect,
            crate::capability::ModeSwitchEffect::NextTurn,
            "no hook was installed for this turn, so agy cannot learn about the switch"
        );
    }

    /// Between turns there is no agy process at all, so the next spawn necessarily reads
    /// the new mode from argv.
    #[tokio::test]
    async fn an_idle_session_applies_a_mode_switch_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let b = backend_with_hook_body(dir.path(), Some("yolo"), Some(TEST_LEGACY_HOOK_BODY));
        assert_eq!(
            b.capabilities().mode_switch_effect,
            crate::capability::ModeSwitchEffect::Immediate
        );
    }

    /// A deferred switch must NOT announce itself as applied.
    ///
    /// `ConfigChanged` is what clears the frontend's pending marker, so emitting it here
    /// would flip the picker to "in force" for exactly the case that has not taken effect
    /// -- the contradiction this pair of rules exists to prevent.
    #[tokio::test]
    async fn a_deferred_switch_emits_no_premature_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let b = backend_with_hook_body(dir.path(), Some("yolo"), Some(TEST_LEGACY_HOOK_BODY));
        b.in_flight.store(true, Ordering::SeqCst);
        b.turn_started_hooked.store(false, Ordering::SeqCst);
        let mut events = b.events();

        b.dispatch(Command::SetMode {
            mode: "default".to_owned(),
        })
        .await
        .unwrap();

        let confirmed = tokio::time::timeout(std::time::Duration::from_millis(400), async {
            use futures_util::StreamExt as _;
            while let Some(env) = events.next().await {
                if let SessionEvent::ConfigChanged { mode, .. } = env.event {
                    return mode;
                }
            }
            None
        })
        .await;
        assert!(
            confirmed.is_err() || confirmed.as_ref().unwrap().is_none(),
            "a switch agy cannot see yet must not be confirmed, got {confirmed:?}"
        );
    }

    /// A deferred switch confirms as soon as the turn that could not hear it ENDS.
    ///
    /// Waiting for the next spawn was too conservative: once that turn is over its agy
    /// process is gone, so nothing is running under the old mode any more and the next
    /// spawn necessarily reads the new one. Holding "switching…" until the user happens
    /// to send another message left the picker stuck with no way to tell whether the
    /// switch had landed — and made a second switch appear to work instantly while the
    /// first still looked pending.
    #[tokio::test]
    async fn a_deferred_switch_confirms_when_the_turn_ends() {
        let dir = tempfile::tempdir().unwrap();
        let b = backend_with_hook_body(dir.path(), Some("yolo"), Some(TEST_LEGACY_HOOK_BODY));
        b.in_flight.store(true, Ordering::SeqCst);
        b.turn_started_hooked.store(false, Ordering::SeqCst);
        let mut events = b.events();

        b.dispatch(Command::SetMode {
            mode: "default".to_owned(),
        })
        .await
        .unwrap();

        b.settle_turn_end().await;

        let confirmed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            use futures_util::StreamExt as _;
            while let Some(env) = events.next().await {
                if let SessionEvent::ConfigChanged { mode, .. } = env.event {
                    return mode;
                }
            }
            None
        })
        .await
        .expect("the turn ending must release the held confirmation");
        assert_eq!(confirmed.as_deref(), Some("default"));
    }

    /// ...and only once: a second turn boundary must not re-announce it.
    #[tokio::test]
    async fn a_released_confirmation_is_not_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let b = backend_with_hook_body(dir.path(), Some("yolo"), Some(TEST_LEGACY_HOOK_BODY));
        b.in_flight.store(true, Ordering::SeqCst);
        b.turn_started_hooked.store(false, Ordering::SeqCst);

        b.dispatch(Command::SetMode {
            mode: "default".to_owned(),
        })
        .await
        .unwrap();
        b.settle_turn_end().await;

        let mut events = b.events();
        b.settle_turn_end().await;
        let again = tokio::time::timeout(std::time::Duration::from_millis(300), async {
            use futures_util::StreamExt as _;
            while let Some(env) = events.next().await {
                if let SessionEvent::ConfigChanged { .. } = env.event {
                    return true;
                }
            }
            false
        })
        .await;
        assert!(
            again.is_err() || !again.unwrap(),
            "the held confirmation is released once, not on every turn boundary"
        );
    }

    /// A runtime mode switch must emit `ConfigChanged`.
    ///
    /// Two things ride on it, and both were broken by its absence:
    ///   - PERSISTENCE. `ConfigChanged` is the ONLY trigger that writes
    ///     `current_mode_id` (session_agent's `persist_side_effects`), so without it
    ///     the switch lived only in this backend instance's `mode_override` and a task
    ///     rebuild silently reverted the user to the stale create-time mode.
    ///   - CONFIRMATION. It is what tells the frontend the switch really landed,
    ///     instead of the self-fulfilling `Observed` the task layer synthesizes.
    ///
    /// Honest for agy specifically: the permission decision is re-read per tool call
    /// (`is_full_auto` in `request_external_permission`), so once the override is
    /// recorded and the hook file synced, the host-side gate HAS changed — regardless
    /// of the already-spawned process's `--mode` flag.
    #[tokio::test]
    async fn a_runtime_mode_switch_emits_config_changed() {
        let dir = tempfile::tempdir().unwrap();
        let b = backend_with_hook_body(dir.path(), Some("default"), Some(TEST_LEGACY_HOOK_BODY));
        let mut events = b.events();

        b.dispatch(Command::SetMode {
            mode: "yolo".to_owned(),
        })
        .await
        .unwrap();

        let confirmed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            use futures_util::StreamExt as _;
            while let Some(env) = events.next().await {
                if let SessionEvent::ConfigChanged { mode, .. } = env.event {
                    return mode;
                }
            }
            None
        })
        .await
        .expect("a mode switch must emit ConfigChanged within 2s");
        assert_eq!(
            confirmed.as_deref(),
            Some("yolo"),
            "the confirmation must carry the mode that is now in force"
        );
    }

    #[test]
    fn a_runtime_switch_reaches_the_next_turns_argv() {
        // agy spawns a fresh process per turn, so the mode only takes effect if
        // the override is what argv reads.
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let mut cfg = config("/tmp/ws");
        cfg.mode = Some("default".to_owned());
        let b = AntigravitySessionBackend {
            session_id: "s1".into(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            models: Arc::default(),
            config: cfg,
            spawner: Arc::new(crate::testing::FakeSpawner::new()),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        };
        assert_eq!(b.effective_mode().as_deref(), Some("default"));
        *b.mode_override.write().unwrap() = Some("plan".to_owned());
        assert_eq!(b.effective_mode().as_deref(), Some("plan"));
    }

    #[tokio::test]
    async fn answering_an_unknown_request_is_not_an_error() {
        // Double-click, or an answer racing the turn's own drain.
        let b = backend_for_permissions().await;
        b.dispatch(Command::AnswerPermission {
            request_id: "agy-perm-does-not-exist".into(),
            decision: PermissionDecision::Approved,
            selected: None,
            answers: Vec::new(),
        })
        .await
        .expect("a resolved-twice answer must not surface an error");
    }

    #[tokio::test]
    async fn other_backends_deny_externally_raised_permissions_by_default() {
        // The trait default must never be "allow": a backend that does not
        // implement this has no way to ask the user.
        struct Bare;
        #[async_trait::async_trait]
        impl SessionBackend for Bare {
            async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
                unreachable!()
            }
            fn events(&self) -> BoxStream<'static, SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
        }
        let decision = Bare.request_external_permission("x".into(), json!({})).await;
        assert_eq!(decision, PermissionDecision::Denied);
    }

    #[tokio::test]
    async fn capabilities_carry_the_discovered_models_and_fixed_modes() {
        // The catalog write-back reads capabilities() to populate the pickers;
        // if the discovered models never reach it, the model picker stays empty
        // and the user silently gets agy's default model.
        let (event_tx, _) = broadcast::channel(16);
        let backend = AntigravitySessionBackend {
            session_id: "conv-1".into(),
            models: Arc::new(std::sync::RwLock::new((
                ModelCatalogState::Refreshed,
                vec![ModelInfo {
                    id: "gemini-3.1-pro-high".into(),
                    name: "gemini-3.1-pro-high".into(),
                    description: None,
                    reasoning_efforts: Vec::new(),
                }],
            ))),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config: SessionConfig {
                cwd: Some("/w".into()),
                model: Some("gemini-3.1-pro-high".into()),
                mode: Some("plan".into()),
                ..Default::default()
            },
            spawner: Arc::new(FakeSpawner::new()),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        };

        let caps = backend.capabilities();
        assert_eq!(
            caps.available_models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["gemini-3.1-pro-high"]
        );
        assert_eq!(caps.current_model.as_deref(), Some("gemini-3.1-pro-high"));
        assert_eq!(
            caps.available_modes.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["default", "accept-edits", "plan", "yolo"]
        );
        assert_eq!(caps.current_mode.as_deref(), Some("plan"));
    }

    #[test]
    fn modes_are_agys_three_plus_the_full_auto_sentinel() {
        // agy's own axis is default / accept-edits / plan. `yolo` is AionUi's
        // sentinel for "no approval prompts" — offered as a choice so a user can
        // pick full auto deliberately, and carried by teams / scheduled runs.
        let modes = antigravity_modes();
        assert_eq!(
            modes.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["default", "accept-edits", "plan", "yolo"]
        );
        assert_eq!(modes[1].name, "Accept Edits");

        // The two agy explains itself, in agy's own words, plus the sentinel:
        // a mode whose consequence is invisible must say what it does.
        for id in ["accept-edits", "plan", "yolo"] {
            let m = modes.iter().find(|m| m.id == id).unwrap();
            assert!(m.description.is_some(), "{id} needs a description");
        }
    }

    #[tokio::test]
    async fn a_send_during_a_running_turn_is_queued_not_rejected() {
        // agy cannot take input mid-turn, but its next turn is a fresh process
        // anyway — so the input box stays usable instead of locking.
        let b = backend_for_permissions().await;
        b.in_flight.store(true, Ordering::SeqCst);

        let receipt = b.dispatch(send("second")).await.expect("queued send is accepted");
        assert!(receipt.accepted);
        assert_eq!(receipt.admission, Admission::Queued);
        assert_eq!(b.queued.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn queued_messages_stay_separate_and_ordered() {
        // Merging them would collapse two things the user said into one turn,
        // and the second would never be echoed back.
        let b = backend_for_permissions().await;
        b.in_flight.store(true, Ordering::SeqCst);

        b.dispatch(send("first")).await.unwrap();
        b.dispatch(send("second")).await.unwrap();

        let q = b.queued.lock().await;
        assert_eq!(q.len(), 2, "must not merge");
        assert!(matches!(&q[0].content[0], ContentBlock::Text(t) if t == "first"));
        assert!(matches!(&q[1].content[0], ContentBlock::Text(t) if t == "second"));
    }

    #[tokio::test]
    async fn cancel_discards_queued_messages() {
        // The user asked to stop; running what they queued afterwards would be
        // the opposite of what they meant.
        let b = backend_for_permissions().await;
        b.in_flight.store(true, Ordering::SeqCst);
        b.dispatch(send("queued")).await.unwrap();

        b.dispatch(Command::Cancel {
            target: CancelTarget::Turn,
        })
        .await
        .unwrap();
        assert!(b.queued.lock().await.is_empty());
    }

    #[test]
    fn capabilities_allow_queueing_but_not_steering() {
        let c = antigravity_capabilities();
        // agy ignores stdin mid-turn, so steering is impossible...
        assert!(!c.supported_commands.steer);
        // ...but queueing for the next turn is natural for a per-turn process.
        assert!(c.accepts_proactive_input);
    }

    /// Verified backend matrix (task-1 brief): agy MUST NOT advertise
    /// `supports_midturn_delivery` — it is one-process-per-turn and ignores
    /// stdin mid-turn, so it must behave like ACP in the UI.
    #[test]
    fn capabilities_do_not_advertise_midturn_delivery() {
        assert!(!antigravity_capabilities().supports_midturn_delivery);
    }

    #[test]
    fn capabilities_reflect_the_one_process_per_turn_shape() {
        let c = antigravity_capabilities();
        assert!(!c.supported_commands.steer, "agy ignores stdin mid-turn");
        assert!(c.supported_commands.answer_permission, "the hook bridge answers");
        assert!(c.supported_commands.set_mode && c.supported_commands.set_model);
        assert!(!c.supported_commands.rewind);
        assert!(c.prompt_blocks.text);
        assert!(!c.prompt_blocks.image, "`agy -p` has no image input");
        assert_eq!(c.prompt_accepted, PromptAcceptedSource::Synthesized);
    }

    /// Build a backend with a known model list, bypassing the async probe.
    fn backend_with_models(models: &[&str], requested: Option<&str>) -> AntigravitySessionBackend {
        let (event_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let mut cfg = config("/tmp/ws");
        cfg.model = requested.map(str::to_owned);
        AntigravitySessionBackend {
            session_id: "s1".into(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            models: Arc::new(std::sync::RwLock::new((
                if models.is_empty() {
                    ModelCatalogState::Unknown
                } else {
                    ModelCatalogState::Refreshed
                },
                models
                    .iter()
                    .map(|id| crate::capability::ModelInfo {
                        id: (*id).to_owned(),
                        name: (*id).to_owned(),
                        description: None,
                        reasoning_efforts: Vec::new(),
                    })
                    .collect(),
            ))),
            config: cfg,
            spawner: Arc::new(crate::testing::FakeSpawner::new()),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        }
    }

    #[test]
    fn a_model_absent_from_discovery_is_still_sent_for_backend_confirmation() {
        let b = backend_with_models(
            &["gemini-3.1-pro-low", "claude-sonnet-4-6"],
            Some("gemini-3.1-pro-preview"),
        );
        assert_eq!(b.effective_model().as_deref(), Some("gemini-3.1-pro-preview"));
    }

    #[test]
    fn a_model_agy_reported_is_passed_through() {
        let b = backend_with_models(&["gemini-3.1-pro-low"], Some("gemini-3.1-pro-low"));
        assert_eq!(b.effective_model().as_deref(), Some("gemini-3.1-pro-low"));
    }

    #[tokio::test]
    async fn legacy_model_switch_updates_the_next_turn_model_and_picker() {
        let b = backend_with_models(
            &["gemini-3.1-pro-low", "gemini-3.1-pro-high"],
            Some("gemini-3.1-pro-low"),
        );
        let receipt = b
            .dispatch(Command::SetModel {
                model: "gemini-3.1-pro-high".into(),
            })
            .await
            .unwrap();
        assert!(receipt.accepted);
        assert_eq!(b.effective_model().as_deref(), Some("gemini-3.1-pro-high"));
        assert_eq!(b.capabilities().current_model.as_deref(), Some("gemini-3.1-pro-high"));
    }

    #[test]
    fn an_empty_model_list_means_unknown_not_invalid() {
        // Discovery may not have finished (or agy is signed out). Dropping the
        // user's model here would silently ignore a perfectly good choice.
        let b = backend_with_models(&[], Some("gemini-3.1-pro-low"));
        assert_eq!(b.effective_model().as_deref(), Some("gemini-3.1-pro-low"));
    }

    #[test]
    fn an_empty_model_list_still_drops_the_ui_placeholder() {
        // AionUi's team-creation flow used to persist the literal placeholder
        // "default" as a member's model. agy never reports a model with that
        // id, so passing it through while discovery is empty fails every turn
        // with a non-retryable model-not-found; agy's own default is strictly
        // better. Real ids keep passing through (see the test above).
        let b = backend_with_models(&[], Some("default"));
        assert_eq!(b.effective_model(), None);
    }

    #[test]
    fn the_terminal_frame_wins_because_the_deltas_are_mangled() {
        // agy cuts `text_delta` on byte boundaries, so a multi-byte character
        // split across two deltas arrives as a pair of U+FFFD. Its `result`
        // frame carries the same reply assembled once, hence intact.
        let buffered = "\u{fffd}\u{fffd}建 Web 应用程序";
        let clean = "设计和构建 Web 应用程序";
        assert_eq!(final_turn_text(false, clean, buffered).as_deref(), Some(clean));
    }

    #[test]
    fn a_failed_turn_keeps_the_reply_it_managed_to_stream() {
        // On failure `result_text` is the error message, not the reply.
        let out = final_turn_text(true, "authentication failed", "partial reply");
        assert_eq!(out.as_deref(), Some("partial reply"));
    }

    #[test]
    fn a_terminal_frame_without_a_reply_falls_back_to_the_deltas() {
        assert_eq!(
            final_turn_text(false, "", "streamed only").as_deref(),
            Some("streamed only")
        );
    }

    #[test]
    fn a_turn_with_no_text_at_all_emits_nothing() {
        // A tool-only turn must not produce an empty assistant bubble.
        assert_eq!(final_turn_text(false, "", ""), None);
        assert_eq!(final_turn_text(true, "", ""), None);
    }

    #[test]
    fn a_split_character_collapses_to_one_replacement_at_the_join() {
        // agy 1.1.14 splits a 3-byte character into a 2-U+FFFD suffix plus a
        // 1-U+FFFD prefix, or the 1+2 mirror (samples/antigravity-cli/1.1.14/
        // print_stream-json_long_chinese_fffd.ndjson). One lost character must
        // render as ONE marker, not three.
        let mut buf = String::from("报告概述与背\u{fffd}\u{fffd}");
        append_delta(&mut buf, "\u{fffd}\n\n在现代");
        assert_eq!(buf, "报告概述与背\u{fffd}\n\n在现代");

        let mut buf = String::from("性能\u{fffd}");
        append_delta(&mut buf, "\u{fffd}\u{fffd}优化");
        assert_eq!(buf, "性能\u{fffd}优化");
    }

    #[test]
    fn a_replacement_on_only_one_side_of_the_join_is_kept() {
        // A marker without a counterpart across the join is not a split
        // character — it must survive untouched.
        let mut buf = String::from("结尾\u{fffd}");
        append_delta(&mut buf, "继续");
        assert_eq!(buf, "结尾\u{fffd}继续");

        let mut buf = String::from("结尾");
        append_delta(&mut buf, "\u{fffd}继续");
        assert_eq!(buf, "结尾\u{fffd}继续");
    }

    #[test]
    fn a_replacement_away_from_the_join_passes_through() {
        // Only join runs are collapsed; anything mid-delta is the model's own
        // text, and the capture shows agy never mangles mid-delta.
        let mut buf = String::from("前文");
        append_delta(&mut buf, "中间\u{fffd}\u{fffd}还在");
        assert_eq!(buf, "前文中间\u{fffd}\u{fffd}还在");
    }

    #[test]
    fn an_empty_probe_result_is_never_cached() {
        // "not signed in" must not be pinned as the answer for the rest of the
        // process — the next session has to be free to probe again.
        store_models(&[]);
        assert!(cached_models().is_none() || !cached_models().unwrap().is_empty());
    }

    #[test]
    fn a_discovered_list_is_shared_with_later_sessions() {
        // agy's models belong to the signed-in account, so re-probing per
        // session only delays the picker.
        store_models(&[ModelInfo {
            id: "gemini-3.1-pro-low".into(),
            name: "gemini-3.1-pro-low".into(),
            description: None,
            reasoning_efforts: Vec::new(),
        }]);
        let cached = cached_models().expect("a non-empty list must be cached");
        assert!(cached.iter().any(|m| m.id == "gemini-3.1-pro-low"));
    }

    #[tokio::test]
    async fn drop_aborts_live_reader_and_removes_only_owned_hook_entry() {
        use aionui_api_types::{AntigravityHookOwner, AntigravityHookRegistration, upsert_owned_hook_entry};

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        let hooks_path = dir.path().join(".agents/hooks.json");
        std::fs::write(
            &hooks_path,
            r#"{"user-precheck":{"enabled":true,"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"./user.sh"}]}]}}"#,
        )
        .unwrap();

        let owner_a = AntigravityHookOwner::new("core-inst-a", "conv-shared");
        let owner_b = AntigravityHookOwner::new("core-inst-b", "conv-shared");
        upsert_owned_hook_entry(dir.path(), std::path::Path::new("/core-b/aioncore"), &owner_b).unwrap();

        let (event_tx, _) = broadcast::channel(16);
        let mut cfg = config(&dir.path().to_string_lossy());
        cfg.mode = Some("default".into());
        let registration = AntigravityHookRegistration::new(dir.path(), "/core-a/aioncore", owner_a.clone());
        registration.upsert().unwrap();
        cfg.antigravity_hook = Some(registration);

        let parked_reader = tokio::spawn(async {
            std::future::pending::<()>().await;
        });
        let reader_abort = parked_reader.abort_handle();
        let lifecycle = Arc::new(BackendLifecycle::default());
        *lifecycle.reader_abort.lock().unwrap() = Some(reader_abort.clone());

        let backend = AntigravitySessionBackend {
            session_id: "conv-shared".into(),
            models: Arc::default(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config: cfg,
            spawner: Arc::new(FakeSpawner::new()),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(true)),
            turn_started_hooked: Arc::new(AtomicBool::new(true)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle,
        };

        // Mode switch to yolo and back only touches `owner_a`, never `user-precheck` or `owner_b`.
        backend
            .dispatch(Command::SetMode { mode: "yolo".into() })
            .await
            .unwrap();
        let mid: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(mid.get("user-precheck").is_some());
        assert!(mid.get(owner_b.entry_key()).is_some());
        assert!(mid.get(owner_a.entry_key()).is_none());

        backend
            .dispatch(Command::SetMode { mode: "default".into() })
            .await
            .unwrap();
        let restored: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(restored.get(owner_a.entry_key()).is_some());

        // Drop without calling `.terminate().await` (simulates Drop-only path):
        drop(backend);
        for _ in 0..40 {
            if reader_abort.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(reader_abort.is_finished(), "Drop must abort the detached stdout reader");

        let after_drop: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(
            after_drop.get("user-precheck").is_some(),
            "user hook must survive backend Drop"
        );
        assert!(
            after_drop.get(owner_b.entry_key()).is_some(),
            "sibling instance hook must survive backend Drop"
        );
        assert!(
            after_drop.get(owner_a.entry_key()).is_none(),
            "dropped backend's own hook entry must be removed"
        );
    }

    #[tokio::test]
    async fn terminate_marks_backend_revoked_and_prevents_subsequent_spawns() {
        let spawner = Arc::new(FakeSpawner::new());
        let backend = open(
            Arc::clone(&spawner),
            SessionSpec::Fresh {
                session_id: "conv-term".into(),
            },
        )
        .await;
        backend.terminate().await;

        let err = backend
            .dispatch(send("after terminate"))
            .await
            .expect_err("terminated backend must reject Send");
        assert!(matches!(err, BackendError::Transport(ref m) if m.contains("terminated")));
        assert_eq!(spawner.call_count(), 0, "terminated backend must never spawn a child");
    }

    #[tokio::test]
    async fn leaving_yolo_fails_closed_when_hook_is_missing_or_hooks_json_is_corrupted() {
        use aionui_api_types::{AntigravityHookOwner, AntigravityHookRegistration};

        // Case 1: session opened in `yolo` without any configured hook must reject tightening.
        let dir_no_hook = tempfile::tempdir().unwrap();
        let b_no_hook = backend_with_hook_body(dir_no_hook.path(), Some("yolo"), None);
        let err = b_no_hook
            .dispatch(Command::SetMode {
                mode: "default".to_owned(),
            })
            .await
            .expect_err("leaving yolo without configured hook must fail closed");
        assert!(matches!(err, BackendError::Transport(_)));
        assert_eq!(
            b_no_hook.effective_mode().as_deref(),
            Some("yolo"),
            "rejected SetMode must NOT mutate mode_override"
        );

        // Case 2: corrupted `.agents/hooks.json` rejects BOTH `SetMode("default")` and `start_turn`!
        let dir_corrupt = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir_corrupt.path().join(".agents")).unwrap();
        std::fs::write(dir_corrupt.path().join(".agents/hooks.json"), "{ invalid json").unwrap();

        let spawner = Arc::new(FakeSpawner::new());
        let mut cfg = config(&dir_corrupt.path().to_string_lossy());
        cfg.mode = Some("yolo".to_owned());
        cfg.antigravity_hook = Some(AntigravityHookRegistration::new(
            dir_corrupt.path(),
            "/opt/aioncore",
            AntigravityHookOwner::new("inst-1", "conv-corrupt"),
        ));
        let spawner_dyn: Arc<dyn aionui_process::Spawner> = spawner.clone();
        let b_corrupt = AntigravityConnection::new(spawner_dyn)
            .open_session(
                SessionSpec::Fresh {
                    session_id: "conv-corrupt".into(),
                },
                cfg,
            )
            .await
            .unwrap();

        //Wait briefly so initial background probes don't confuse call_count; check SetMode first:
        let err_mode = b_corrupt
            .dispatch(Command::SetMode {
                mode: "default".to_owned(),
            })
            .await
            .expect_err("corrupted hooks.json must reject tightening out of yolo");
        assert!(matches!(err_mode, BackendError::Transport(_)));

        // Case 3: non-yolo session with corrupted `hooks.json` must abort `start_turn` BEFORE spawning `agy`!
        let turn_spawner = Arc::new(FakeSpawner::new());
        let (event_tx, _) = broadcast::channel(16);
        let mut turn_cfg = config(&dir_corrupt.path().to_string_lossy());
        turn_cfg.mode = Some("default".to_owned());
        turn_cfg.antigravity_hook = Some(AntigravityHookRegistration::new(
            dir_corrupt.path(),
            "/opt/aioncore",
            AntigravityHookOwner::new("inst-1", "conv-corrupt-turn"),
        ));
        let b_turn = AntigravitySessionBackend {
            session_id: "conv-corrupt-turn".into(),
            models: Arc::default(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config: turn_cfg,
            spawner: turn_spawner.clone() as Arc<dyn aionui_process::Spawner>,
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        };
        let err_turn = b_turn
            .dispatch(send("do not run unattended"))
            .await
            .expect_err("failed hook upsert must abort start_turn");
        assert!(matches!(err_turn, BackendError::Transport(_)));
        assert_eq!(
            turn_spawner.call_count(),
            0,
            "start_turn must NEVER spawn agy when approval hook registration fails"
        );
    }

    #[tokio::test]
    async fn quoted_windows_hook_path_survives_non_yolo_start_and_generation_cleanup() {
        use aionui_api_types::{AntigravityHookOwner, AntigravityHookRegistration};

        let dir = tempfile::tempdir().unwrap();
        let binary = r"C:\Program Files (x86)\AionUi\aioncore.exe";
        let owner = AntigravityHookOwner::new("instance", "conv-quoted-hook");
        let registration = AntigravityHookRegistration::new(dir.path(), binary, owner.clone());
        registration.upsert().unwrap();
        let hooks = dir.path().join(".agents/hooks.json");
        let installed = std::fs::read(&hooks).unwrap();
        assert!(registration.remove().unwrap());

        let mut cfg = config(&dir.path().to_string_lossy());
        cfg.mode = Some("default".into());
        cfg.antigravity_hook = Some(registration);
        let backend = AntigravityConnection::new(Arc::new(FakeSpawner::new()))
            .open_legacy_session(
                SessionSpec::Fresh {
                    session_id: "conv-quoted-hook".into(),
                },
                cfg,
            )
            .await
            .unwrap();
        backend
            .lifecycle
            .test_spawn
            .set(Arc::new(|_| {
                Ok(Arc::new(crate::testing::FakeAgentIo::never_exits(Vec::new())))
            }))
            .ok()
            .unwrap();
        let receipt = backend.dispatch(send("requires approval")).await.unwrap();
        assert_eq!(receipt.admission, Admission::Started);
        assert_eq!(std::fs::read(&hooks).unwrap(), installed);

        let newer = AntigravityHookRegistration::new(dir.path(), binary, owner);
        newer.upsert().unwrap();
        let updated = std::fs::read(&hooks).unwrap();
        assert_ne!(updated, installed);
        backend.terminate_checked().await.unwrap();
        assert_eq!(std::fs::read(&hooks).unwrap(), updated);
        assert!(newer.remove().unwrap());
    }

    #[tokio::test]
    async fn unconfigured_non_yolo_start_turn_fails_closed_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let spawner = Arc::new(FakeSpawner::new());
        let (event_tx, _) = broadcast::channel(16);
        let mut cfg = config(&dir.path().to_string_lossy());
        cfg.mode = Some("default".to_owned());
        // Direct backend construction with NEITHER `antigravity_hook` NOR `permission_hook_body`:
        let backend = AntigravitySessionBackend {
            session_id: "conv-unconfigured".into(),
            models: Arc::default(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config: cfg,
            spawner: spawner.clone() as Arc<dyn aionui_process::Spawner>,
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        };

        let err = backend
            .dispatch(send("must not launch --dangerously-skip-permissions unattended"))
            .await
            .expect_err("non-yolo start_turn without configured hook must fail closed (B02)");
        assert!(matches!(err, BackendError::Transport(_)));
        assert_eq!(spawner.call_count(), 0);
    }

    #[tokio::test]
    async fn legacy_hook_body_preserves_user_hooks_and_terminated_backend_blocks_late_set_mode_and_queued_send() {
        use aionui_api_types::{AntigravityHookOwner, AntigravityHookRegistration};

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        let hooks_path = dir.path().join(".agents/hooks.json");
        std::fs::write(
            &hooks_path,
            r#"{"user-audit":{"enabled":true,"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"./audit.sh"}]}]}}"#,
        )
        .unwrap();

        // 1) `B01`: `permission_hook_body` merges non-destructively instead of overwriting `hooks.json`!
        let b_legacy = backend_with_hook_body(dir.path(), Some("yolo"), Some(TEST_LEGACY_HOOK_BODY));
        b_legacy
            .dispatch(Command::SetMode {
                mode: "default".to_owned(),
            })
            .await
            .unwrap();
        let after_restore: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(
            after_restore.get("user-audit").is_some(),
            "legacy permission_hook_body restore must preserve user hook entries (B01)"
        );
        assert!(after_restore.get("aionui-permission-bridge").is_some());

        b_legacy
            .dispatch(Command::SetMode {
                mode: "yolo".to_owned(),
            })
            .await
            .unwrap();
        let after_remove: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(after_remove.get("user-audit").is_some());
        assert!(after_remove.get("aionui-permission-bridge").is_none());

        // 2) `B04`: Once `G1` is terminated and `G2` registers for the same owner,
        //    neither a late `SetMode("default")` nor a `Send` while `in_flight=true`
        //    on `G1` can succeed or overwrite `G2`'s hook entry!
        let owner = AntigravityHookOwner::new("inst-1", "conv-b04");
        let reg_g1 = AntigravityHookRegistration::new(dir.path(), "/opt/aioncore", owner.clone());
        let reg_g2 = AntigravityHookRegistration::new(dir.path(), "/opt/aioncore", owner.clone());
        reg_g1.upsert().unwrap();

        let (event_tx, _) = broadcast::channel(16);
        let mut cfg_g1 = config(&dir.path().to_string_lossy());
        cfg_g1.mode = Some("default".to_owned());
        cfg_g1.antigravity_hook = Some(reg_g1);
        let g1 = Arc::new(AntigravitySessionBackend {
            session_id: "conv-b04".into(),
            models: Arc::default(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config: cfg_g1,
            spawner: Arc::new(FakeSpawner::new()),
            event_tx,
            turn_gen: Arc::new(AtomicU64::new(0)),
            next_turn_gen: AtomicU64::new(0),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(true)),
            turn_started_hooked: Arc::new(AtomicBool::new(true)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        });

        g1.terminate().await;
        reg_g2.upsert().unwrap();

        let err_mode = g1
            .dispatch(Command::SetMode {
                mode: "default".to_owned(),
            })
            .await
            .expect_err("terminated G1 must reject late SetMode before touching hooks.json (B04)");
        assert!(matches!(err_mode, BackendError::Transport(ref m) if m.contains("terminated")));

        // Even if `in_flight` were observed true, terminated `G1` must reject `Send` rather than queueing!
        g1.in_flight.store(true, Ordering::SeqCst);
        let err_send = g1
            .dispatch(send("late queued msg"))
            .await
            .expect_err("terminated G1 must reject Send even when in_flight is true (B04)");
        assert!(matches!(err_send, BackendError::Transport(ref m) if m.contains("terminated")));
        assert!(g1.queued.lock().await.is_empty());

        let hooks_raw = std::fs::read_to_string(&hooks_path).unwrap();
        assert!(
            hooks_raw.contains(reg_g2.generation_id()),
            "G2's active hook generation must remain untouched after late G1 commands"
        );

        // 3) `B04`: `Send` evaluates `in_flight` INSIDE `turn_gate` (never outside).
        //    If two `Send`s arrive while an earlier turn is starting under `turn_gate`
        //    and flips `in_flight = true` before releasing the gate, NEITHER late `Send`
        //    spawns a duplicate process — both observe `in_flight == true` and queue!
        let conc_spawner = Arc::new(FakeSpawner::new());
        let (conc_tx, _) = broadcast::channel(16);
        let mut conc_cfg = config(&dir.path().to_string_lossy());
        conc_cfg.mode = Some("yolo".to_owned());
        let conc = Arc::new(AntigravitySessionBackend {
            session_id: "conv-b04-conc".into(),
            models: Arc::default(),
            slash_commands: Vec::new(),
            mode_override: Arc::new(std::sync::RwLock::new(None)),
            model_override: Arc::new(std::sync::RwLock::new(None)),
            deferred_model_confirm: Arc::new(Mutex::new(None)),
            model_allows_tools: Arc::new(AtomicBool::new(true)),
            config: conc_cfg,
            spawner: conc_spawner.clone(),
            event_tx: conc_tx,
            turn_gen: Arc::new(AtomicU64::new(1)),
            next_turn_gen: AtomicU64::new(1),
            anchor: Arc::new(Mutex::new(None)),
            current: Arc::new(std::sync::Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            permission_seq: AtomicU64::new(0),
            weak_self: std::sync::OnceLock::new(),
            in_flight: Arc::new(AtomicBool::new(false)),
            turn_started_hooked: Arc::new(AtomicBool::new(false)),
            deferred_mode_confirm: Arc::new(Mutex::new(None)),
            queued: Arc::new(Mutex::new(VecDeque::new())),
            last_turn_resume_failed: Arc::new(AtomicBool::new(false)),
            resume_phase_resolved: Arc::new(AtomicBool::new(false)),
            lifecycle: Arc::default(),
        });
        let held_gate = conc.lifecycle.turn_gate.lock().await;
        let c1 = Arc::clone(&conc);
        let c2 = Arc::clone(&conc);
        let t1 = tokio::spawn(async move { c1.dispatch(send("race-1")).await });
        let t2 = tokio::spawn(async move { c2.dispatch(send("race-2")).await });
        tokio::task::yield_now().await;
        // Simulate first turn completing spawn and setting `in_flight = true` before releasing `turn_gate`:
        conc.in_flight.store(true, Ordering::SeqCst);
        drop(held_gate);
        let r1 = t1.await.unwrap().expect("send 1 queued");
        let r2 = t2.await.unwrap().expect("send 2 queued");
        assert_eq!(r1.admission, Admission::Queued);
        assert_eq!(r2.admission, Admission::Queued);
        assert_eq!(
            conc_spawner.call_count(),
            0,
            "serialized Sends must never spawn duplicate processes (B04)"
        );
        assert_eq!(conc.queued.lock().await.len(), 2);
    }

    async fn open_test_turn_backend(resume: Option<&str>) -> Arc<AntigravitySessionBackend> {
        AntigravityConnection::new(Arc::new(FakeSpawner::new()))
            .open_legacy_session(
                SessionSpec::Resume {
                    session_id: "conv-test".into(),
                    backend_session_id: resume.map(str::to_owned),
                },
                SessionConfig {
                    mode: Some("yolo".into()),
                    ..SessionConfig::default()
                },
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn antigravity_legacy_active_model_switch_confirms_after_the_old_turn() {
        use futures_util::StreamExt as _;

        let backend = open_test_turn_backend(None).await;
        backend
            .dispatch(Command::SetModel {
                model: "old-model".into(),
            })
            .await
            .unwrap();
        let first_process = Arc::new(FakeAgentIo::new(Vec::new(), None).with_gated_tail(
            b"{\"event\":\"init\",\"init\":{\"model\":\"old-model\"}}\n{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"first\"}}\n".to_vec(),
        ));
        let release = first_process.stdout_releaser();
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requested.clone();
        backend.lifecycle.test_spawn.set(Arc::new(move |spec| {
            let mut calls = recorded.lock().unwrap();
            calls.push(spec.args.windows(2).find(|pair| pair[0] == "--model").unwrap()[1].clone());
            if calls.len() == 1 {
                Ok(first_process.clone())
            } else {
                let frames = b"{\"event\":\"init\",\"init\":{\"model\":\"new-model\"}}\n{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"second\"}}\n";
                Ok(Arc::new(FakeAgentIo::new(frames.to_vec(), None)))
            }
        })).ok().unwrap();

        let mut events = backend.events();
        backend.dispatch(send("first")).await.unwrap();
        let receipt = backend
            .dispatch(Command::SetModel {
                model: "new-model".into(),
            })
            .await
            .unwrap();
        assert_eq!(receipt.admission, Admission::NoTurn);
        assert_eq!(backend.capabilities().model_switch_effect, ModeSwitchEffect::NextTurn);
        assert_eq!(requested.lock().unwrap().as_slice(), ["old-model"]);
        release();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut finished = false;
            while let Some(env) = events.next().await {
                match env.event {
                    SessionEvent::TurnResult { is_error: false, .. } => finished = true,
                    SessionEvent::ConfigChanged { model: Some(model), .. } => {
                        assert!(finished, "the old turn must end before confirming the switch");
                        assert_eq!(model, "new-model");
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        backend.dispatch(send("second")).await.unwrap();
        assert_eq!(requested.lock().unwrap().as_slice(), ["old-model", "new-model"]);
    }

    #[tokio::test]
    async fn antigravity_legacy_only_a_refreshed_catalog_can_reject_an_interactive_model() {
        let backend = backend_with_models(&["old-model"], Some("old-model"));
        let request = Command::SetModel {
            model: "uncatalogued-model".into(),
        };
        assert!(matches!(
            backend.dispatch(request.clone()).await,
            Err(BackendError::ModelRejected(_))
        ));
        backend.models.write().unwrap().0 = ModelCatalogState::Stale;
        assert_eq!(backend.dispatch(request).await.unwrap().admission, Admission::NoTurn);
        assert_eq!(
            backend.capabilities().current_model.as_deref(),
            Some("uncatalogued-model")
        );
    }

    #[tokio::test]
    async fn legacy_queued_failure_emits_terminal_error_drains_queue_and_sets_resume_error_flag_strictly() {
        use crate::testing::FakeAgentIo;
        use futures_util::StreamExt as _;
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        let backend = open_test_turn_backend(Some("dead-anchor")).await;
        let failing = Arc::new(FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            br#"{"event":"result","result":{"conversation_id":"","status":"ERROR","error":"conversation not found"}}"#.iter()
                .copied().chain([b'\n']).collect(),
        ]));
        let successor_started = Arc::new(Notify::new());
        let active = Arc::clone(&failing);
        let started = Arc::clone(&successor_started);
        let spawns = AtomicUsize::new(0);
        backend.lifecycle.test_spawn.set(Arc::new(move |_| match spawns.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(active.clone()),
            1 => Err(BackendError::Transport("scripted queued spawn failure".into())),
            2 => {
                let body = concat!(
                    r#"{"event":"init","init":{"conversation_id":"live","model":"m"}}"#, "\n",
                    r#"{"event":"result","result":{"conversation_id":"conv-res-1","status":"ERROR","error":"session not found in user prompt"}}"#, "\n",
                );
                started.notify_one();
                Ok(Arc::new(FakeAgentIo::never_exits(body.as_bytes().to_vec())))
            }
            _ => panic!("unexpected spawn"),
        })).ok().unwrap();

        let send_with_id = |id: &str| Command::Send {
            content: vec![ContentBlock::Text(id.to_owned())],
            metadata: CommandMeta {
                client_msg_id: Some(id.to_owned()),
                ..Default::default()
            },
        };
        let mut events = backend.events();
        let first = backend.dispatch(send_with_id("first")).await.unwrap();
        let second = backend.dispatch(send_with_id("second")).await.unwrap();
        let third = backend.dispatch(send_with_id("third")).await.unwrap();
        assert_eq!(first.admission, Admission::Started);
        assert_eq!(second.admission, Admission::Queued);
        assert_eq!(third.admission, Admission::Queued);
        assert!(first.turn_gen < second.turn_gen && second.turn_gen < third.turn_gen);
        assert_eq!(backend.turn_gen.load(Ordering::SeqCst), first.turn_gen);

        failing.release_next();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        tokio::time::timeout_at(deadline, successor_started.notified())
            .await
            .unwrap();
        // Let the next process start before the consumer reads the first result.
        let mut terminal = Vec::new();
        let mut prompt_accepted = Vec::new();
        let mut saw_result_anchor = false;
        while terminal.len() < 3 {
            let env = tokio::time::timeout_at(deadline, events.next()).await.unwrap().unwrap();
            match env.event {
                SessionEvent::BackendBound {
                    backend_session_id: Some(id),
                } if id == "conv-res-1" => {
                    saw_result_anchor = true;
                    assert_eq!(env.turn_gen, third.turn_gen);
                }
                SessionEvent::PromptAccepted { client_msg_id } => prompt_accepted.push((env.turn_gen, client_msg_id)),
                SessionEvent::TurnResult { is_error, outcome, .. } => {
                    assert!(is_error);
                    if env.turn_gen == third.turn_gen {
                        assert!(saw_result_anchor, "Result binding precedes its terminal");
                    }
                    terminal.push((env.turn_gen, outcome));
                }
                _ => {}
            }
        }
        assert_eq!(
            terminal,
            [
                (first.turn_gen, TurnOutcome::ResumeFailed),
                (second.turn_gen, TurnOutcome::Failed),
                (
                    third.turn_gen,
                    TurnOutcome::CountedFailure {
                        inner_attempts: aionui_api_types::InnerAttemptCount::Known(1),
                    },
                ),
            ]
        );
        assert_eq!(
            prompt_accepted,
            [(first.turn_gen, "first".into()), (third.turn_gen, "third".into())]
        );
        assert!(backend.queued.lock().await.is_empty());
        assert!(!backend.has_positive_resume_failure_proof());
        backend.terminate_checked().await.unwrap();
    }

    #[tokio::test]
    async fn legacy_concurrent_terminators_share_failure_after_initiator_cancels() {
        use crate::testing::FakeAgentIo;
        use std::sync::atomic::AtomicUsize;
        use tokio::sync::Notify;

        struct FailingOnce {
            stdio: FakeAgentIo,
            entered: Notify,
            release: Notify,
            kills: AtomicUsize,
        }
        #[async_trait::async_trait]
        impl AgentIo for FailingOnce {
            async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
                self.stdio.take_stdio().await
            }
            async fn wait_for_exit(&self) -> Option<crate::ExitStatusLite> {
                self.stdio.wait_for_exit().await
            }
            async fn terminate_checked(&self) -> Result<(), String> {
                if self.kills.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.entered.notify_one();
                    self.release.notified().await;
                    return Err("termination confirmation failed".into());
                }
                Ok(())
            }
        }
        let io = Arc::new(FailingOnce {
            stdio: FakeAgentIo::never_exits(Vec::new()),
            entered: Notify::new(),
            release: Notify::new(),
            kills: AtomicUsize::new(0),
        });
        let backend = open_test_turn_backend(None).await;
        let turn_process = Arc::clone(&io);
        backend
            .lifecycle
            .test_spawn
            .set(Arc::new(move |_| Ok(turn_process.clone())))
            .ok()
            .unwrap();
        backend.dispatch(send("turn")).await.unwrap();

        let mut first = Box::pin(backend.terminate_checked());
        assert!(futures_util::poll!(first.as_mut()).is_pending());
        tokio::time::timeout(std::time::Duration::from_secs(3), io.entered.notified())
            .await
            .unwrap();
        let mut second = Box::pin(backend.terminate_checked());
        assert!(futures_util::poll!(second.as_mut()).is_pending());
        let mut cancel = Box::pin(backend.dispatch(Command::Cancel {
            target: CancelTarget::Turn,
        }));
        assert!(futures_util::poll!(cancel.as_mut()).is_pending());
        drop(first);
        io.release.notify_one();
        assert!(
            second
                .await
                .unwrap_err()
                .to_string()
                .contains("termination confirmation failed")
        );
        assert!(
            cancel
                .await
                .unwrap_err()
                .to_string()
                .contains("termination confirmation failed")
        );
        assert_eq!(io.kills.load(Ordering::SeqCst), 1);
        assert!(backend.current.lock().unwrap().is_some());
        backend.terminate_checked().await.unwrap();
        assert_eq!(io.kills.load(Ordering::SeqCst), 2);
        assert!(backend.current.lock().unwrap().is_none());
    }
}
