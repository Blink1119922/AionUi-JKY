//! `SessionAgentTask` — adapts the clean-slate `aionui_session::SessionBackend`
//! (direct-CLI actor model for claude/codex) to origin's `IAgentTask` contract.
//!
//! Phase 1 of the session-model port (see
//! `protocols/design/session-model-port-to-origin-plan.md`). ONLY claude and codex
//! run through this; every other backend keeps the existing `AcpAgentManager` path.
//!
//! Shape: hold the `SessionBackend`, spawn one translator task that drains its
//! `events()` (`SessionEnvelope` → `SessionEvent`) and re-broadcasts as
//! `AgentStreamEvent` on the channel `subscribe()` hands out. Commands lower to
//! `SessionBackend::dispatch`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use aionui_api_types::{AgentErrorCode, AgentErrorOwnership};
use aionui_common::{AgentKillReason, ConversationStatus, TimestampMs, now_ms};
use aionui_session::{
    BackendError, Command, CommandMeta, ContentBlock, ModeInfo, ModelInfo, SessionBackend, SessionEnvelope,
    SessionEvent, ToolResultContent,
};
use futures_util::stream::BoxStream;
use tokio::sync::broadcast;

use crate::agent_task::IAgentTask;
use crate::anchor_binding::{BindingPublication, commit_anchor_write};
use crate::error::AgentError;
use crate::idle_scanner::{AntigravityIdentityProbe, probe_antigravity_identity_fingerprint};
use crate::protocol::events::session_updates::AvailableCommandsEventData;
use crate::protocol::events::session_updates::ThinkingEventData;
use crate::protocol::events::tool_call::{ToolCallEventData, ToolCallStatus};
use crate::protocol::events::{
    AgentStreamEvent, ContextCompactedEventData, FinishEventData, StartEventData, TextEventData, TipType, TipsEventData,
};
use crate::protocol::send_error::AgentSendError;
use crate::shared_kernel::PersistedSessionState;
use crate::types::{PromptMediaCaps, SendMessageData};
use crate::{AnchorBindingError, AnchorBindingResult, BoundSessionInfo};
use aionui_api_types::{AcpBuildExtra, AntigravityAttemptFailure, InnerAttemptCount, TEAM_MCP_SERVER_NAME};
use aionui_common::{AgentType, ModelSelectionKind};
use aionui_db::{
    AcpAnchorControl, AcpAnchorTicket, AcpAnchorWrite, IAcpSessionRepository, IMcpServerRepository,
    SaveRuntimeStateParams, lock_acp_session_anchor,
};
use aionui_realtime::EventBroadcaster;

const EVENT_CHANNEL_CAPACITY: usize = 4_096;

// Option ids for the generic tool-approval card. `confirm()` maps the incoming
// `data` string against these to pick the PermissionDecision; anything else is
// treated as an AskUserQuestion answer label (Approved + `selected`).
const PERM_ALLOW: &str = "allow";
const PERM_ALLOW_ALWAYS: &str = "allow_always";
const PERM_REJECT: &str = "reject";

/// The `config_selections` key under which a claude session's chosen reasoning-effort
/// level is persisted. claude emits NO `ConfigChanged` for effort (only mode/model), so
/// `set_config_option` persists it here directly and `build_session_instance` re-applies
/// it after open (there is no spawn-time effort flag; it rides a post-open
/// control_request). The three accepted incoming option ids (`effort`/`reasoning_effort`/
/// `thought_level`) all normalize to this one storage key.
use aionui_common::thought_level::EFFORT_CONFIG_KEY;

pub const DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT: &str = "原会话恢复记录缺失，后续使用新会话";

pub fn dead_resume_anchor_cleared_tip() -> TipsEventData {
    TipsEventData {
        content: DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT.to_owned(),
        tip_type: TipType::Warning,
        code: None,
        params: None,
        supersedes_key: None,
    }
}

/// Resolve the reasoning-effort catalog to surface for the effort picker, mirroring the
/// backend's `effort_is_supported` current-model precedence: the efforts of the resolved
/// current model if it can be pinned, else the union across all advertised models (so we
/// don't hide a level some selectable model supports when the current model is ambiguous /
/// not-yet-known). Empty result = no effort axis → the caller omits the option entirely.
fn resolve_current_model_efforts(models: &[aionui_session::ModelInfo], current_model: Option<&str>) -> Vec<String> {
    if let Some(model) = current_model.and_then(|id| models.iter().find(|m| m.id == id)) {
        return model.reasoning_efforts.clone();
    }
    let mut union: Vec<String> = Vec::new();
    for m in models {
        for e in &m.reasoning_efforts {
            if !union.contains(e) {
                union.push(e.clone());
            }
        }
    }
    union
}

/// Shared, cheaply-cloneable runtime state for a session task: the broadcast sender
/// the translator writes and `subscribe()` reads, plus liveness bookkeeping.
struct SessionRuntime {
    activity: std::sync::Mutex<crate::activity::ActivityLedger>,
    tx: broadcast::Sender<AgentStreamEvent>,
    last_activity_ms: AtomicI64,
    /// Live (declared, not yet terminal) background containers — the pump's
    /// `workflow_cards` ledger size, mirrored here so the idle scanner can see
    /// that background work outlives the turn (status=Finished + no frames
    /// otherwise reads as idle and gets the agent killed mid-flight).
    /// Coarse status derived from the FSM edge the translator observes.
    status: std::sync::Mutex<Option<ConversationStatus>>,
    /// The CLI-assigned backend session id, learned from `BackendBound`. The ACP
    /// path stamps every Start/Finish with its session id; we mirror that so the
    /// frontend + resume-anchor consumer see the same id. `None` until the backend
    /// binds (first turn); a resume seeds it via the first BackendBound echo.
    binding: BindingPublication,
    /// Optimistic mode/model selections set via `set_config_option`. The frontend's
    /// `hasObservedValue` contract requires set_config_option to return
    /// `confirmation: Observed` AND the option's `current_value == requested` — but
    /// claude's `capabilities()` does NOT reflect an in-band switch synchronously
    /// (set_model has NO confirmation wire at all; set_permission_mode confirms only
    /// asynchronously via a later `system/status`). So we cache the requested value
    /// here at dispatch time and have `get_config_options`/`mode`/`get_model` prefer
    /// it over the (stale) capabilities snapshot — the same optimistic-override the
    /// clean-slate runtime applies. Cleared/overwritten on the next switch.
    mode_override: std::sync::Mutex<Option<String>>,
    model_override: std::sync::Mutex<Option<String>>,
    /// Optimistic reasoning-effort ("thought level") selection, symmetric with
    /// mode/model. claude emits NO `ConfigChanged`/echo for effort (unlike model/mode),
    /// so the streaming catalog push — which runs in the backend-Arc-free event pump and
    /// cannot read `capabilities().current_effort` — reads the highlight from here. REST
    /// (`get_config_options`) prefers this over the (synchronously-seeded) caps value so
    /// the observed re-read confirms the switch. `None` until the user picks a level.
    effort_override: std::sync::Mutex<Option<String>>,
    /// Raw material from the last `CatalogUpdated`, kept so a later `ConfigChanged`
    /// can re-project the WHOLE options snapshot.
    ///
    /// Needed because the two constraints collide: the frontend REPLACES its whole
    /// snapshot on every `acp_config_option` frame (`useAcpConfigOptions` ->
    /// `replaceSnapshot`), so a confirmation frame must carry every category or it
    /// wipes the sibling pickers — yet the pump deliberately holds no backend Arc
    /// (see `spawn_event_pump`) and therefore cannot rebuild the catalog itself.
    /// Empty until the first catalog lands; a confirmation arriving before that
    /// degrades to "update the override, emit nothing" (REST re-read still corrects).
    last_catalog: std::sync::Mutex<Option<(Vec<ModeInfo>, Vec<ModelInfo>)>>,
    caps_fallback: std::sync::Mutex<CapsFallback>,
    /// Set irreversibly when `kill` / `kill_and_wait` is invoked on this task (`🔴 #9`).
    revoked: std::sync::atomic::AtomicBool,
    idle_detached: AtomicBool,
    reap_on_turn_end: std::sync::atomic::AtomicBool,
    reap_ready_notify: tokio::sync::Notify,
    provider_identity_fingerprint: Option<String>,
    identity_probe: Option<AntigravityIdentityProbe>,
    identity_reap_callback: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Sends and event frames can still be settling after the coarse status becomes idle.
    idle_reap_work: AtomicU64,
    /// Mutual-exclusion gate between `send_message`/`deliver_midturn` and
    /// `kill_if_still_idle`/team idle stop (`B11`).
    idle_gate: crate::agent_runtime::IdleAdmissionGate,
    /// True once at least one turn has completed without error on this session (`🔴 #12`),
    /// scoping dead-resume-anchor self-heal strictly to startup/resume before any turn succeeds.
    any_turn_completed: std::sync::atomic::AtomicBool,
    turn_finished_normally: std::sync::atomic::AtomicBool,
    /// Monotonic id generator for pre-dispatch `Admission::NoTurn` terminal re-arm guards.
    next_noturn_rearm_id: AtomicU64,
    /// Armed pre-dispatch `(rearm_id, pre_dispatch_terminal_seq, stream_gen)` guard for
    /// `send_message` on folding backends with an active turn, allowing `spawn_event_pump`
    /// to re-arm `terminal_result_seen` and bind `stream_gen` even if `TurnResult` arrives
    /// before `dispatch().await` resumes while expiring harmlessly if a terminal already fired.
    pending_noturn_rearm: std::sync::Mutex<Option<(u64, u64, u64)>>,
    /// Monotonic per-`send_message` stream generation used to isolate retiring vs active
    /// `StreamRelay` subscribers without globally dropping a retiring turn's terminal.
    stream_gen: AtomicU64,
    /// Bounded mapping from backend `turn_gen` to the latest `runtime_stream_gen` bound
    /// by `send_message` (`Admission::Started` or merged `Admission::NoTurn`).
    turn_stream_gens: std::sync::Mutex<std::collections::HashMap<u64, u64>>,
    /// Fast-path wait budget (ms) in `deliver_midturn` when `"no active turn to steer"`
    /// races an in-flight terminal flush in `spawn_event_pump` (5,000ms in production).
    midturn_settle_wait_ms: AtomicU64,
    /// True while `spawn_event_pump` is translating/persisting an unsuppressed terminal
    /// before `send_terminal` broadcasts it onto `tx`.
    terminal_flush_pending: std::sync::atomic::AtomicBool,
    /// Notified whenever a terminal settles onto `tx`, status flips to `Finished`, or
    /// the session task is killed.
    turn_settled_notify: tokio::sync::Notify,
    /// Monotonic counter incremented on every terminal (`Finish` / `Error`) sent on `tx`.
    terminal_seq: AtomicU64,
    /// Sticky record of the most recent terminal (`Finish` / `Error`) paired with its
    /// monotonic `terminal_seq`, allowing lagging `StreamRelay` subscribers to recover
    /// a terminal dropped during a high-frequency broadcast burst without replaying
    /// terminals from earlier turns.
    last_terminal: std::sync::Mutex<Option<(u64, AgentStreamEvent)>>,
}

/// How a [`SessionAgentTask`] obtained its initial backend session anchor (`B13` + `B15`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAnchorOrigin {
    /// Session opened via `SessionSpec::Fresh`: turn-1 errors MUST NEVER clear a newly
    /// bound `acp_session.session_id` (`B15`).
    Fresh,
    /// Session opened via `SessionSpec::Resume { backend_session_id: Some(sid) }`:
    /// dead-anchor self-heal may clear `acp_session.session_id` ONLY while no turn has
    /// completed AND the stored value in SQLite still equals `sid` (`B13` + `B15`).
    Resume(String),
    /// Direct `SessionAgentTask::new` / `new_with_preload` call without `SessionSpec`:
    /// snapshots the DB row's initial `session_id` once and uses CAS updates/clears.
    LegacySnapshot,
    Captured {
        ticket: AcpAnchorTicket,
        resume_session_id: Option<String>,
        requires_first_turn: bool,
    },
}

impl SessionAnchorOrigin {
    fn captured(
        spec: &aionui_session::SessionSpec,
        ticket: Option<AcpAnchorTicket>,
        requires_first_turn: bool,
    ) -> Self {
        let resume_session_id = match Self::from_spec(spec) {
            Self::Resume(sid) => Some(sid),
            _ => None,
        };
        let ticket = ticket.unwrap_or_else(|| AcpAnchorTicket {
            expected_prev_session_id: resume_session_id.clone(),
            ..Default::default()
        });
        Self::Captured {
            ticket,
            resume_session_id,
            requires_first_turn,
        }
    }

    fn resume_session_id(&self) -> Option<&str> {
        match self {
            Self::Resume(sid) => Some(sid),
            Self::Captured { resume_session_id, .. } => resume_session_id.as_deref(),
            _ => None,
        }
    }

    pub fn from_spec(spec: &aionui_session::SessionSpec) -> Self {
        match spec {
            aionui_session::SessionSpec::Resume {
                backend_session_id: Some(sid),
                ..
            } => Self::Resume(sid.clone()),
            _ => Self::Fresh,
        }
    }
}

struct SessionAnchorState {
    origin: SessionAnchorOrigin,
    ticket: Option<AcpAnchorTicket>,
    resume_anchor_to_clear: Option<String>,
}

pub(crate) struct SessionAnchorGuard {
    attempt_revoked: Option<Arc<std::sync::atomic::AtomicBool>>,
    revoked_atomic: std::sync::atomic::AtomicBool,
    state: tokio::sync::Mutex<SessionAnchorState>,
}

impl SessionAnchorGuard {
    #[cfg(test)]
    fn new(origin: SessionAnchorOrigin) -> Self {
        Self::new_for_conversation("", origin)
    }

    pub(crate) fn new_for_conversation(conversation_id: &str, origin: SessionAnchorOrigin) -> Self {
        let resume_anchor_to_clear = origin.resume_session_id().map(str::to_owned);
        let ticket = match &origin {
            SessionAnchorOrigin::Captured { ticket, .. } => Some(ticket.clone()),
            SessionAnchorOrigin::LegacySnapshot => None,
            _ => Some(AcpAnchorTicket {
                expected_prev_session_id: resume_anchor_to_clear.clone(),
                ..Default::default()
            }),
        };
        let attempt_revoked = ticket
            .as_ref()
            .and_then(|ticket| aionui_db::acp_attach_attempt_flag(conversation_id, ticket));
        Self {
            attempt_revoked,
            revoked_atomic: std::sync::atomic::AtomicBool::new(false),
            state: tokio::sync::Mutex::new(SessionAnchorState {
                origin,
                ticket,
                resume_anchor_to_clear,
            }),
        }
    }

    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked_atomic.load(Ordering::SeqCst)
            || self
                .attempt_revoked
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    pub(crate) async fn matches_attempt(&self, expected: &AcpAnchorTicket) -> bool {
        !self.is_revoked() && self.ticket().await.is_some_and(|ticket| ticket.same_attempt(expected))
    }

    pub(crate) async fn ticket(&self) -> Option<AcpAnchorTicket> {
        self.state.lock().await.ticket.clone()
    }

    pub(crate) async fn matches_attempt_with_repo(
        &self,
        repo: Option<&dyn IAcpSessionRepository>,
        user_id: &str,
        conversation_id: &str,
        expected: &AcpAnchorTicket,
    ) -> bool {
        !self.is_revoked()
            && self
                .initialized_ticket(repo, user_id, conversation_id)
                .await
                .is_some_and(|ticket| ticket.same_attempt(expected))
    }

    pub(crate) async fn initialized_ticket(
        &self,
        repo: Option<&dyn IAcpSessionRepository>,
        user_id: &str,
        conversation_id: &str,
    ) -> Option<AcpAnchorTicket> {
        if self.is_revoked() {
            return None;
        }
        if let Some(ticket) = self.state.lock().await.ticket.clone() {
            return Some(ticket);
        }
        repo?;
        self.lock_initialized(repo, user_id, conversation_id)
            .await
            .ok()
            .and_then(|guard| guard.ticket.clone())
    }

    async fn check_current_attempt_locked(
        &self,
        repo: &dyn IAcpSessionRepository,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<(), AnchorBindingError> {
        let guard = self.lock_initialized(Some(repo), user_id, conversation_id).await?;
        let expected = guard.ticket.as_ref().expect("initialized anchor ticket");
        let row = repo
            .get_for_user(user_id, conversation_id)
            .await
            .map_err(|_| AnchorBindingError::Persistence)?
            .ok_or(AnchorBindingError::AnchorCasConflict)?;
        let control = AcpAnchorControl::decode(&row.session_config).map_err(|_| AnchorBindingError::Persistence)?;
        if !expected.same_attempt(&control.ticket(row.session_id)) {
            return Err(AnchorBindingError::AnchorCasConflict);
        }
        Ok(())
    }

    fn reject_config_conflict(&self, binding: &BindingPublication, error: AnchorBindingError) {
        if error == AnchorBindingError::AnchorCasConflict {
            self.mark_revoked_sync();
            binding.reject(error);
        }
    }

    pub(crate) fn mark_revoked_sync(&self) {
        self.revoked_atomic.store(true, Ordering::SeqCst);
    }

    async fn drain_and_revoke(&self) {
        self.mark_revoked_sync();
        let _drained = self.state.lock().await;
    }

    async fn lock_initialized(
        &self,
        repo: Option<&dyn IAcpSessionRepository>,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<tokio::sync::MutexGuard<'_, SessionAnchorState>, AnchorBindingError> {
        let mut guard = self.state.lock().await;
        if self.is_revoked() {
            return Err(AnchorBindingError::AnchorCasConflict);
        }
        if guard.ticket.is_none() {
            // The normal build path always captures a ticket before open_session.
            // This branch supports standalone tasks built without SessionSpec.
            let ticket = if let Some(repo) = repo {
                let row = repo
                    .get_for_user(user_id, conversation_id)
                    .await
                    .map_err(|_| AnchorBindingError::Persistence)?
                    .ok_or(AnchorBindingError::AnchorCasConflict)?;
                let control =
                    AcpAnchorControl::decode(&row.session_config).map_err(|_| AnchorBindingError::Persistence)?;
                if control != AcpAnchorControl::default() {
                    return Err(AnchorBindingError::AnchorCasConflict);
                }
                control.ticket(row.session_id)
            } else {
                AcpAnchorTicket::default()
            };
            guard
                .resume_anchor_to_clear
                .clone_from(&ticket.expected_prev_session_id);
            guard.ticket = Some(ticket);
        }
        Ok(guard)
    }

    pub(crate) async fn try_bind_session_id(
        &self,
        repo: Option<&dyn IAcpSessionRepository>,
        user_id: &str,
        conversation_id: &str,
        sid: &str,
        binding: Option<&BindingPublication>,
    ) -> Result<(), AnchorBindingError> {
        let _commit = lock_acp_session_anchor(conversation_id).await;
        let result = async {
            let mut guard = self.lock_initialized(repo, user_id, conversation_id).await?;
            if guard.origin.resume_session_id().is_some() && guard.resume_anchor_to_clear.is_none() {
                return Err(AnchorBindingError::AnchorCasConflict);
            }
            let ticket = guard.ticket.as_mut().expect("initialized anchor ticket");
            if let Some(repo) = repo {
                commit_anchor_write(repo, user_id, conversation_id, ticket, AcpAnchorWrite::Bind(sid)).await?;
            }
            ticket.expected_prev_session_id = Some(sid.to_owned());
            if let Some(binding) = binding {
                binding.publish(sid, ticket, repo.is_some());
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            if error == AnchorBindingError::AnchorCasConflict {
                self.mark_revoked_sync();
            }
            if let Some(binding) = binding {
                binding.reject(error);
            }
        }
        result
    }

    pub(crate) async fn try_clear_dead_anchor(
        &self,
        repo: &dyn IAcpSessionRepository,
        user_id: &str,
        conversation_id: &str,
        binding: Option<&BindingPublication>,
    ) -> Result<bool, AnchorBindingError> {
        let _commit = lock_acp_session_anchor(conversation_id).await;
        let mut guard = self.lock_initialized(Some(repo), user_id, conversation_id).await?;
        let expected = guard.resume_anchor_to_clear.as_deref();
        let ticket = guard.ticket.as_ref().expect("initialized anchor ticket");
        if expected.is_none() || expected != ticket.expected_prev_session_id.as_deref() {
            return Ok(false);
        }
        commit_anchor_write(repo, user_id, conversation_id, ticket, AcpAnchorWrite::ClearDeadAnchor).await?;
        guard.ticket = Some(AcpAnchorTicket {
            anchor_epoch: ticket.anchor_epoch,
            ..Default::default()
        });
        guard.resume_anchor_to_clear = None;
        if let Some(binding) = binding {
            binding.clear();
        }
        tracing::info!(conversation_id, "Cleared disowned ACP resume anchor");
        Ok(true)
    }

    pub(crate) async fn save_runtime_state(
        &self,
        repo: &dyn IAcpSessionRepository,
        user_id: &str,
        conversation_id: &str,
        params: SaveRuntimeStateParams<'_>,
    ) -> Result<(), AnchorBindingError> {
        let _commit = lock_acp_session_anchor(conversation_id).await;
        self.save_runtime_state_locked(repo, user_id, conversation_id, params)
            .await
    }

    async fn save_runtime_state_locked(
        &self,
        repo: &dyn IAcpSessionRepository,
        user_id: &str,
        conversation_id: &str,
        params: SaveRuntimeStateParams<'_>,
    ) -> Result<(), AnchorBindingError> {
        let guard = self.lock_initialized(Some(repo), user_id, conversation_id).await?;
        let ticket = guard.ticket.as_ref().expect("initialized anchor ticket");
        commit_anchor_write(
            repo,
            user_id,
            conversation_id,
            ticket,
            AcpAnchorWrite::SaveRuntime(params),
        )
        .await
    }
}

struct PreparedAnchor {
    guard: Arc<SessionAnchorGuard>,
    binding: BindingPublication,
    requires_first_turn: bool,
}

impl PreparedAnchor {
    fn new(conversation_id: &str, origin: SessionAnchorOrigin) -> Self {
        let requires_first_turn = matches!(
            &origin,
            SessionAnchorOrigin::Captured {
                requires_first_turn: true,
                ..
            }
        );
        Self {
            guard: Arc::new(SessionAnchorGuard::new_for_conversation(conversation_id, origin)),
            binding: BindingPublication::default(),
            requires_first_turn,
        }
    }
}

/// Backend-reported current values, mirrored out of `capabilities()` so the
/// backend-Arc-free event pump can apply the same fallback REST applies.
#[derive(Debug, Clone, Default)]
struct CapsFallback {
    mode: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

struct IdleReapWorkGuard<'a>(&'a SessionRuntime);

impl Drop for IdleReapWorkGuard<'_> {
    fn drop(&mut self) {
        if self.0.idle_reap_work.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.notify_reap_if_idle();
        }
    }
}

impl SessionRuntime {
    pub(crate) fn is_idle_detached(&self) -> bool {
        self.idle_detached.load(Ordering::SeqCst)
    }

    fn begin_idle_reap_work(&self) -> IdleReapWorkGuard<'_> {
        self.idle_reap_work.fetch_add(1, Ordering::SeqCst);
        IdleReapWorkGuard(self)
    }

    fn idle_reap_work_pending(&self) -> bool {
        self.idle_reap_work.load(Ordering::SeqCst) != 0
    }

    fn reap_ready(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
            || (matches!(self.status(), None | Some(ConversationStatus::Finished))
                && self.idle_gate.live_background_tasks() == 0
                && !self.idle_reap_work_pending())
    }

    fn provider_identity_mismatched(&self) -> bool {
        self.provider_identity_fingerprint.as_ref().is_some_and(|birth| {
            self.identity_probe
                .as_ref()
                .and_then(|probe| probe())
                .is_some_and(|current| current != *birth)
        })
    }

    fn refresh_provider_identity_reap(&self) -> bool {
        if !self.reap_on_turn_end.load(Ordering::Acquire) && self.provider_identity_mismatched() {
            self.mark_reap_on_turn_end();
        }
        self.reap_on_turn_end.load(Ordering::Acquire)
    }

    fn mark_reap_on_turn_end(&self) {
        self.reap_on_turn_end.store(true, Ordering::Release);
        self.notify_reap_if_idle();
    }

    fn notify_reap_if_idle(&self) {
        if self.reap_on_turn_end.load(Ordering::Acquire) && self.reap_ready() {
            self.reap_ready_notify.notify_waiters();
            let callback = self
                .identity_reap_callback
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            if let Some(callback) = callback {
                callback();
            }
        }
    }

    fn touch(&self) {
        self.last_activity_ms.store(now_ms(), Ordering::Relaxed);
    }
    fn set_live_background_tasks(&self, count: usize) {
        if count == 0
            && self.idle_gate.live_background_tasks() > 0
            && matches!(self.status(), None | Some(ConversationStatus::Finished))
        {
            self.refresh_provider_identity_reap();
        }
        self.idle_gate.set_live_background_tasks(count);
    }
    fn set_status(&self, s: ConversationStatus) {
        if s == ConversationStatus::Finished {
            self.refresh_provider_identity_reap();
        }
        if let Ok(mut g) = self.status.lock() {
            *g = Some(s);
        }
        if s == ConversationStatus::Finished {
            self.turn_settled_notify.notify_waiters();
        }
    }
    fn status(&self) -> Option<ConversationStatus> {
        *self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn arm_pending_noturn_rearm(&self, stream_gen: u64) -> (u64, u64) {
        let mut guard = self.pending_noturn_rearm.lock().unwrap_or_else(|e| e.into_inner());
        let pre_term_seq = self.terminal_seq();
        let rearm_id = self.next_noturn_rearm_id.fetch_add(1, Ordering::SeqCst) + 1;
        *guard = Some((rearm_id, pre_term_seq, stream_gen));
        (rearm_id, pre_term_seq)
    }
    fn disarm_pending_noturn_rearm(&self, rearm_id: u64) {
        let mut guard = self.pending_noturn_rearm.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(*guard, Some((armed_id, _, _)) if armed_id == rearm_id) {
            *guard = None;
        }
    }
    fn current_stream_gen(&self) -> u64 {
        self.stream_gen.load(Ordering::SeqCst)
    }
    fn next_stream_gen_floor(&self) -> u64 {
        self.stream_gen.load(Ordering::SeqCst).saturating_add(1)
    }
    fn mint_stream_gen(&self) -> u64 {
        self.stream_gen.fetch_add(1, Ordering::SeqCst) + 1
    }
    fn bind_turn_stream_gen(&self, turn_gen: u64, stream_gen: u64) {
        if turn_gen == 0 || stream_gen == 0 {
            return;
        }
        let mut map = self.turn_stream_gens.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(turn_gen, stream_gen);
        while map.len() > 64 {
            let Some(&oldest) = map.keys().min() else { break };
            if oldest >= turn_gen {
                break;
            }
            map.remove(&oldest);
        }
    }
    fn stream_gen_for_turn_gen(&self, turn_gen: u64) -> u64 {
        if turn_gen == 0 {
            return 0;
        }
        self.turn_stream_gens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&turn_gen)
            .copied()
            .unwrap_or(0)
    }
    fn stamp_event_stream_gen(event: &mut AgentStreamEvent, stream_gen: u64) {
        if stream_gen == 0 {
            return;
        }
        match event {
            AgentStreamEvent::Start(data) => data.runtime_stream_gen = stream_gen,
            AgentStreamEvent::Finish(data) => data.runtime_stream_gen = stream_gen,
            AgentStreamEvent::Error(data) => data.runtime_stream_gen = stream_gen,
            _ => {}
        }
    }
    fn event_matches_min_stream_gen(event: &AgentStreamEvent, min_stream_gen: u64) -> bool {
        if min_stream_gen == 0 {
            return true;
        }
        let stream_gen = match event {
            AgentStreamEvent::Finish(data) => data.runtime_stream_gen,
            AgentStreamEvent::Error(data) => data.runtime_stream_gen,
            _ => 0,
        };
        stream_gen == 0 || stream_gen >= min_stream_gen
    }
    fn terminal_seq(&self) -> u64 {
        self.terminal_seq.load(Ordering::SeqCst)
    }
    fn send_terminal(&self, mut event: AgentStreamEvent) {
        debug_assert!(matches!(
            event,
            AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_)
        ));
        let mut last = self.last_terminal.lock().unwrap_or_else(|e| e.into_inner());
        // A stalled process is retired permanently. Its trailing disconnect or
        // result cannot supersede the already published error, even for lag probes.
        if matches!(last.as_ref(),Some((_, AgentStreamEvent::Error(e))) if e.code==Some(aionui_api_types::AgentErrorCode::UserAgentTurnStalled))
        {
            return;
        }
        let seq = self.terminal_seq.fetch_add(1, Ordering::SeqCst) + 1;
        match &mut event {
            AgentStreamEvent::Finish(data) => data.runtime_terminal_seq = seq,
            AgentStreamEvent::Error(data) => data.runtime_terminal_seq = seq,
            _ => {}
        }
        *last = Some((seq, event.clone()));
        drop(last);
        let _ = self.tx.send(event);
        self.turn_settled_notify.notify_waiters();
    }
    fn session_id(&self) -> Option<String> {
        self.binding.session_id()
    }
    fn set_mode_override(&self, mode: String) {
        if let Ok(mut g) = self.mode_override.lock() {
            *g = Some(mode);
        }
    }
    fn mode_override(&self) -> Option<String> {
        self.mode_override.lock().ok().and_then(|g| g.clone())
    }
    fn set_model_override(&self, model: String) {
        if let Ok(mut g) = self.model_override.lock() {
            *g = Some(model);
        }
    }
    fn model_override(&self) -> Option<String> {
        self.model_override.lock().ok().and_then(|g| g.clone())
    }
    fn set_effort_override(&self, effort: String) {
        if let Ok(mut g) = self.effort_override.lock() {
            *g = Some(effort);
        }
    }
    fn effort_override(&self) -> Option<String> {
        self.effort_override.lock().ok().and_then(|g| g.clone())
    }
    fn set_last_catalog(&self, modes: Vec<ModeInfo>, models: Vec<ModelInfo>) {
        if let Ok(mut g) = self.last_catalog.lock() {
            *g = Some((modes, models));
        }
    }
    fn last_catalog(&self) -> Option<(Vec<ModeInfo>, Vec<ModelInfo>)> {
        self.last_catalog.lock().ok().and_then(|g| g.clone())
    }
    fn set_caps_fallback(&self, fallback: CapsFallback) {
        if let Ok(mut g) = self.caps_fallback.lock() {
            *g = fallback;
        }
    }
    fn caps_fallback(&self) -> CapsFallback {
        self.caps_fallback.lock().ok().map(|g| g.clone()).unwrap_or_default()
    }

    /// Atomic clean-converge frame: if not already `Finished`, set status ←
    /// `Finished` AND broadcast a clean `Finish` on `tx`. Idempotent in the
    /// `Finished` absorbing state (a repeat cancel / a late real Finish is a
    /// no-op — no second broadcast). This is the precise isomorph of the ACP
    /// path's `AgentRuntime::emit_finish`: it drives the SAME convergence chain
    /// (relay break → orchestrator releases the turn claim → `cancelling`
    /// cleared → `Idle`) so the gate recovers in seconds on the `UserCancel`
    /// force-kill path, WITHOUT waiting for the workflow to finish naturally.
    /// It is emitted for a `UserCancelTimeout` kill BEFORE the process is torn
    /// down, so the relay returns clean (a "cancelled", not a red crash card).
    fn emit_finish_once(&self) {
        self.emit_once(AgentStreamEvent::Finish(FinishEventData {
            session_id: self.session_id(),
            runtime_stream_gen: self.current_stream_gen(),
            runtime_terminal_seq: 0,
        }));
    }
    fn emit_error_once(&self) {
        let mut error = AgentSendError::turn_stalled().into_stream_error();
        error.runtime_stream_gen = self.current_stream_gen();
        self.emit_once(AgentStreamEvent::Error(error));
    }
    fn emit_once(&self, event: AgentStreamEvent) {
        self.refresh_provider_identity_reap();
        let already = {
            let mut g = self.status.lock().unwrap_or_else(|e| e.into_inner());
            let was = matches!(*g, Some(ConversationStatus::Finished));
            if !was {
                *g = Some(ConversationStatus::Finished);
            }
            was
        };
        if already {
            return;
        }
        self.send_terminal(event);
    }
}

/// Cold-start catalog snapshot extracted from a persisted `agent_metadata`
/// handshake, in the SAME `aionui_session` shape the getters read off live
/// `capabilities()` — so serving the preload is a drop-in fallback with no shape
/// translation at read time. Empty vectors + `None` currents = nothing persisted.
#[derive(Default, Clone)]
struct CatalogPreload {
    available_models: Vec<aionui_session::ModelInfo>,
    current_model: Option<String>,
    available_modes: Vec<aionui_session::ModeInfo>,
    current_mode: Option<String>,
}

/// Per-model reasoning efforts out of the persisted `available_models` column.
///
/// The catalog is written by `catalog_partial_from_caps` as
/// `{available_models:[{id,label,reasoning_efforts?}]}`. Rows written before
/// that field existed simply have none, so a stale catalog degrades to "no
/// effort axis" rather than failing to parse.
fn efforts_for_model(available_models: Option<&serde_json::Value>, model_id: &str) -> Vec<String> {
    let Some(list) = available_models
        .and_then(|v| v.get("available_models"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    list.iter()
        .find(|entry| entry.get("id").and_then(|v| v.as_str()) == Some(model_id))
        .and_then(|entry| entry.get("reasoning_efforts"))
        .and_then(|v| v.as_array())
        .map(|efforts| efforts.iter().filter_map(|e| e.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

impl CatalogPreload {
    /// Parse the persisted handshake's `available_models` / `available_modes`
    /// columns into the live-capabilities shape. Reuses the ACP path's
    /// `extract_models_from_value` / `extract_modes_from_value` (the same
    /// multi-shape parser that accepts both the `{available_models:[{id,label}]}`
    /// column shape `spawn_catalog_writeback` persists AND a live-claude handshake),
    /// so the two paths stay byte-compatible. `reasoning_efforts` is intentionally
    /// dropped: the handshake catalog does not carry per-model efforts, and the
    /// getters this feeds do not surface efforts.
    fn from_handshake(handshake: &aionui_api_types::AgentHandshake) -> Self {
        use crate::manager::acp::config_option_catalog::{extract_models_from_value, extract_modes_from_value};
        let (available_models, current_model) = handshake
            .available_models
            .as_ref()
            .and_then(extract_models_from_value)
            .map(|state| {
                let models = state
                    .available_models
                    .iter()
                    .map(|m| aionui_session::ModelInfo {
                        id: m.model_id.to_string(),
                        name: m.name.clone(),
                        description: m.description.clone(),
                        // Read straight from the stored JSON: the ACP
                        // `SessionModelState` this comes from has no effort
                        // axis, so the parser cannot carry it through.
                        reasoning_efforts: efforts_for_model(
                            handshake.available_models.as_ref(),
                            &m.model_id.to_string(),
                        ),
                    })
                    .collect::<Vec<_>>();
                let current = state.current_model_id.to_string();
                (models, (!current.is_empty()).then_some(current))
            })
            .unwrap_or_default();
        let (available_modes, current_mode) = handshake
            .available_modes
            .as_ref()
            .and_then(extract_modes_from_value)
            .map(|state| {
                let modes = state
                    .available_modes
                    .iter()
                    .map(|m| aionui_session::ModeInfo {
                        id: m.id.to_string(),
                        name: m.name.clone(),
                        description: m.description.clone(),
                    })
                    .collect::<Vec<_>>();
                let current = state.current_mode_id.to_string();
                (modes, (!current.is_empty()).then_some(current))
            })
            .unwrap_or_default();
        Self {
            available_models,
            current_model,
            available_modes,
            current_mode,
        }
    }
}

/// Resolved prompt-dump target for the direct-CLI (claude/codex) path.
///
/// Lifecycle: written once at task `build` time from the already-resolved
/// `<data_dir>/prompt-dumps` dir + the vendor label; read only in
/// `send_message`; never invalidated. `None` = `--dump-prompts` off (the
/// production default), in which case dumping is skipped with zero effect.
/// Carries `backend` because a `SessionBackend` exposes no vendor accessor and
/// both claude/codex present as `AgentType::Acp`, so the send-point dump could
/// not otherwise label the vendor.
#[derive(Debug, Clone)]
pub struct SessionPromptDump {
    dir: std::path::PathBuf,
    backend: &'static str,
}

/// Map the canonical multimodal block slice to raw JSON for a prompt dump.
/// Dev-only artifact: contents are kept RAW (image/audio base64 in full, text
/// verbatim) — the dump only runs under an explicit `--dump-prompts`.
fn session_content_blocks_to_json(content: &[ContentBlock]) -> Vec<serde_json::Value> {
    use base64::Engine as _;
    content
        .iter()
        .map(|b| match b {
            ContentBlock::Text(t) => serde_json::json!({ "type": "text", "text": t }),
            ContentBlock::Image { data, media_type } => serde_json::json!({
                "type": "image",
                "media_type": media_type,
                "data": base64::engine::general_purpose::STANDARD.encode(data),
            }),
            ContentBlock::Audio { data, media_type } => serde_json::json!({
                "type": "audio",
                "media_type": media_type,
                "data": base64::engine::general_purpose::STANDARD.encode(data),
            }),
            ContentBlock::ResourceLink { uri, mime_type } => serde_json::json!({
                "type": "resource_link",
                "uri": uri,
                "mime_type": mime_type,
            }),
            ContentBlock::AtMention { user_id } => serde_json::json!({
                "type": "at_mention",
                "user_id": user_id,
            }),
        })
        .collect()
}

/// One claude/codex session, presented as an `IAgentTask`.
pub struct SessionAgentTask {
    agent_type: AgentType,
    provider_label: Option<&'static str>,
    conversation_id: String,
    /// Owner Core user — every acp_session persistence write and catalog
    /// writeback is scoped to this user (multi-account boundary).
    user_id: String,
    workspace: String,
    backend: Arc<dyn SessionBackend>,
    model_dispatch_gate: tokio::sync::Mutex<()>,
    runtime: Arc<SessionRuntime>,
    /// The `acp_session` persistence sink, retained so `set_config_option` can persist
    /// the chosen EFFORT level into `config_selections` — claude does NOT emit a
    /// `ConfigChanged` for effort (only for mode/model), so the event-pump's
    /// `persist_side_effects` never sees it. Without this write, effort would be lost
    /// across a respawn/resume (unlike mode/model, which persist via ConfigChanged).
    /// `None` (tests) = no persistence. Shared with the pump (same Arc).
    session_repo: Option<Arc<dyn IAcpSessionRepository>>,
    /// Cold-start catalog preload parsed from the persisted `agent_metadata`
    /// handshake (what a PRIOR session discovered and `spawn_catalog_writeback`
    /// stored). The backend's live `capabilities()` is empty until the initialize
    /// round-trip lands (~seconds on resume); the mode/model getters serve this in
    /// the meantime so the `/api/agents` picker is populated immediately instead of
    /// blank, then the live catalog overwrites it the moment it arrives. Empty on
    /// paths with no persisted catalog (fresh agent, tests). Mirrors the ACP path's
    /// `preload_advertised_catalogs` "fill-when-empty, live-overwrites" semantics.
    catalog_preload: CatalogPreload,
    /// Command-id counter for `CommandMeta` (dispatch correlation).
    command_seq: AtomicI64,
    /// Resolved prompt-dump target (see [`SessionPromptDump`]). `None` when
    /// `--dump-prompts` is off. Read only by `send_message`.
    prompt_dump: Option<SessionPromptDump>,
    /// Shutdown signal + join handle for the background event-translation & DB
    /// persistence pump (`🔴 #11`) so `kill_and_wait` drains any in-flight SQLite
    /// `acp_sessions` write before releasing `WorkerTaskManager`'s `terminating` barrier.
    pump_shutdown_tx: tokio::sync::watch::Sender<bool>,
    pump_handle: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    anchor_guard: Arc<SessionAnchorGuard>,
    binding_requires_first_turn: bool,
    config_write_gate: tokio::sync::Mutex<()>,
}

impl SessionAgentTask {
    pub(crate) fn is_idle_detached(&self) -> bool {
        self.runtime.is_idle_detached()
    }

    pub(crate) fn provider_identity_mismatched(&self) -> bool {
        self.runtime.provider_identity_mismatched()
    }

    pub(crate) fn refresh_provider_identity_reap(&self) -> bool {
        self.runtime.refresh_provider_identity_reap()
    }

    pub(crate) fn observe_identity_reap(&self, callback: impl FnOnce() + Send + 'static) {
        *self
            .runtime
            .identity_reap_callback
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Box::new(callback));
        self.runtime.notify_reap_if_idle();
    }

    #[cfg(test)]
    pub(crate) fn new_antigravity_with_identity_probe_for_test(
        conversation_id: String,
        backend: Arc<dyn SessionBackend>,
        probe: AntigravityIdentityProbe,
    ) -> Arc<Self> {
        let anchor = PreparedAnchor::new(&conversation_id, SessionAnchorOrigin::LegacySnapshot);
        Self::build_with_anchor_and_provider(
            AgentType::Antigravity,
            None,
            conversation_id,
            "user-1".into(),
            "/test".into(),
            backend,
            None,
            CatalogPreload::default(),
            None,
            None,
            anchor,
            Some((probe(), probe)),
        )
    }

    fn identity_reap_send_error(&self) -> Option<AgentSendError> {
        (self.provider_label == Some("antigravity") && self.refresh_provider_identity_reap()).then(|| {
            AgentSendError::from_agent_error(AgentError::timeout(
                "Antigravity session is being recycled after an account change",
            ))
        })
    }

    fn idle_detached_send_error(&self) -> Option<AgentSendError> {
        self.is_idle_detached().then(|| {
            AgentSendError::new(
                "Agent process disconnected",
                AgentErrorCode::UserAgentDisconnected,
                AgentErrorOwnership::UserAgent,
                Some("Agent process exited while idle before turn started".into()),
                true,
                false,
                None,
            )
        })
    }

    pub(crate) fn idle_gate(&self) -> &crate::agent_runtime::IdleAdmissionGate {
        &self.runtime.idle_gate
    }

    pub(crate) fn idle_reap_work_pending(&self) -> bool {
        self.runtime.idle_reap_work_pending()
    }

    /// Build a task around an already-opened `SessionBackend` and start the
    /// event-translation pump. `agent_type` is `AgentType::Acp` for claude/codex
    /// (they present as the ACP family to the rest of the app).
    ///
    /// `session_repo`, when present, is the persistence sink the event pump writes
    /// on the SAME signals the legacy ACP path persisted via
    /// `AcpSessionSyncService` (which this direct-CLI path bypasses): `BackendBound`
    /// → `acp_session.session_id` (the resume anchor `build_session_instance` reads
    /// back), `ConfigChanged` → `current_mode_id`/`current_model_id` (the mode/model
    /// precedence source). `None` (tests) = no persistence.
    pub fn new(
        agent_type: AgentType,
        conversation_id: String,
        user_id: String,
        workspace: String,
        backend: Arc<dyn SessionBackend>,
        session_repo: Option<Arc<dyn IAcpSessionRepository>>,
    ) -> Arc<Self> {
        Self::build(
            agent_type,
            conversation_id,
            user_id,
            workspace,
            backend,
            session_repo,
            CatalogPreload::default(),
            None,
            // No broadcaster: this ctor is the test/simple path, which has no
            // conversation WebSocket to push a late usage frame to.
            None,
        )
    }

    /// Same as [`new`], plus a cold-start catalog preload parsed from the
    /// persisted `agent_metadata` handshake. Production resume path uses this so
    /// the model/mode picker is populated immediately from the last discovered
    /// catalog while the backend's live `capabilities()` is still empty (the
    /// initialize round-trip lands a beat later and overwrites it).
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_preload(
        agent_type: AgentType,
        conversation_id: String,
        user_id: String,
        workspace: String,
        backend: Arc<dyn SessionBackend>,
        session_repo: Option<Arc<dyn IAcpSessionRepository>>,
        handshake: &aionui_api_types::AgentHandshake,
        prompt_dump: Option<SessionPromptDump>,
        broadcaster: Option<Arc<dyn EventBroadcaster>>,
    ) -> Arc<Self> {
        Self::new_with_preload_and_origin(
            agent_type,
            conversation_id,
            user_id,
            workspace,
            backend,
            session_repo,
            handshake,
            prompt_dump,
            broadcaster,
            SessionAnchorOrigin::LegacySnapshot,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_preload_and_origin(
        agent_type: AgentType,
        conversation_id: String,
        user_id: String,
        workspace: String,
        backend: Arc<dyn SessionBackend>,
        session_repo: Option<Arc<dyn IAcpSessionRepository>>,
        handshake: &aionui_api_types::AgentHandshake,
        prompt_dump: Option<SessionPromptDump>,
        broadcaster: Option<Arc<dyn EventBroadcaster>>,
        anchor_origin: SessionAnchorOrigin,
    ) -> Arc<Self> {
        let anchor = PreparedAnchor::new(&conversation_id, anchor_origin);
        Self::build_with_anchor(
            agent_type,
            conversation_id,
            user_id,
            workspace,
            backend,
            session_repo,
            CatalogPreload::from_handshake(handshake),
            prompt_dump,
            broadcaster,
            anchor,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        agent_type: AgentType,
        conversation_id: String,
        user_id: String,
        workspace: String,
        backend: Arc<dyn SessionBackend>,
        session_repo: Option<Arc<dyn IAcpSessionRepository>>,
        catalog_preload: CatalogPreload,
        prompt_dump: Option<SessionPromptDump>,
        broadcaster: Option<Arc<dyn EventBroadcaster>>,
    ) -> Arc<Self> {
        let anchor = PreparedAnchor::new(&conversation_id, SessionAnchorOrigin::LegacySnapshot);
        Self::build_with_anchor(
            agent_type,
            conversation_id,
            user_id,
            workspace,
            backend,
            session_repo,
            catalog_preload,
            prompt_dump,
            broadcaster,
            anchor,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with_anchor(
        agent_type: AgentType,
        conversation_id: String,
        user_id: String,
        workspace: String,
        backend: Arc<dyn SessionBackend>,
        session_repo: Option<Arc<dyn IAcpSessionRepository>>,
        catalog_preload: CatalogPreload,
        prompt_dump: Option<SessionPromptDump>,
        broadcaster: Option<Arc<dyn EventBroadcaster>>,
        anchor: PreparedAnchor,
    ) -> Arc<Self> {
        Self::build_with_anchor_and_provider(
            agent_type,
            None,
            conversation_id,
            user_id,
            workspace,
            backend,
            session_repo,
            catalog_preload,
            prompt_dump,
            broadcaster,
            anchor,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_with_anchor_and_provider(
        agent_type: AgentType,
        provider_label: Option<&'static str>,
        conversation_id: String,
        user_id: String,
        workspace: String,
        backend: Arc<dyn SessionBackend>,
        session_repo: Option<Arc<dyn IAcpSessionRepository>>,
        catalog_preload: CatalogPreload,
        prompt_dump: Option<SessionPromptDump>,
        broadcaster: Option<Arc<dyn EventBroadcaster>>,
        anchor: PreparedAnchor,
        identity_at_birth: Option<(Option<String>, AntigravityIdentityProbe)>,
    ) -> Arc<Self> {
        let provider_label = provider_label.or((agent_type == AgentType::Antigravity).then_some("antigravity"));
        let (provider_identity_fingerprint, identity_probe) = match identity_at_birth {
            Some((fingerprint, probe)) => (fingerprint, Some(probe)),
            None if provider_label == Some("antigravity") => {
                let probe: AntigravityIdentityProbe = Arc::new(probe_antigravity_identity_fingerprint);
                (probe(), Some(probe))
            }
            None => (None, None),
        };
        let PreparedAnchor {
            guard: anchor_guard,
            binding,
            requires_first_turn: binding_requires_first_turn,
        } = anchor;
        let (tx, _rx) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let runtime = Arc::new(SessionRuntime {
            activity: Default::default(),
            tx,
            last_activity_ms: AtomicI64::new(now_ms()),
            status: std::sync::Mutex::new(None),
            binding,
            mode_override: std::sync::Mutex::new(None),
            model_override: std::sync::Mutex::new(None),
            effort_override: std::sync::Mutex::new(None),
            last_catalog: std::sync::Mutex::new(None),
            caps_fallback: std::sync::Mutex::new(CapsFallback::default()),
            revoked: std::sync::atomic::AtomicBool::new(false),
            idle_detached: AtomicBool::new(false),
            reap_on_turn_end: std::sync::atomic::AtomicBool::new(false),
            reap_ready_notify: tokio::sync::Notify::new(),
            provider_identity_fingerprint,
            identity_probe,
            identity_reap_callback: std::sync::Mutex::new(None),
            idle_reap_work: AtomicU64::new(0),
            idle_gate: crate::agent_runtime::IdleAdmissionGate::new(),
            any_turn_completed: std::sync::atomic::AtomicBool::new(false),
            turn_finished_normally: std::sync::atomic::AtomicBool::new(false),
            next_noturn_rearm_id: AtomicU64::new(0),
            pending_noturn_rearm: std::sync::Mutex::new(None),
            stream_gen: AtomicU64::new(0),
            turn_stream_gens: std::sync::Mutex::new(std::collections::HashMap::new()),
            midturn_settle_wait_ms: AtomicU64::new(5_000),
            terminal_flush_pending: std::sync::atomic::AtomicBool::new(false),
            turn_settled_notify: tokio::sync::Notify::new(),
            terminal_seq: AtomicU64::new(0),
            last_terminal: std::sync::Mutex::new(None),
        });
        // Subscribe to the backend's event stream HERE (sync), then snapshot any
        // `sessionId` the backend ALREADY bound during `open_session` (`🔴 #11`)
        // so `acp_sessions.session_id` is 100% persisted even if `session/new`
        // responded before `backend.events()` subscribed!
        let events = backend.events();
        let initial_bound_sid = backend.current_backend_session_id();
        let (pump_shutdown_tx, pump_shutdown_rx) = tokio::sync::watch::channel(false);
        let pump_join = spawn_event_pump(
            events,
            initial_bound_sid,
            pump_shutdown_rx,
            runtime.clone(),
            anchor_guard.clone(),
            conversation_id.clone(),
            user_id.clone(),
            session_repo.clone(),
            broadcaster,
            agent_type,
            Arc::downgrade(&backend),
        );
        Arc::new(Self {
            agent_type,
            provider_label,
            conversation_id,
            user_id,
            workspace,
            backend,
            model_dispatch_gate: tokio::sync::Mutex::new(()),
            runtime,
            session_repo,
            catalog_preload,
            command_seq: AtomicI64::new(0),
            prompt_dump,
            pump_shutdown_tx,
            pump_handle: Arc::new(tokio::sync::Mutex::new(Some(pump_join))),
            anchor_guard,
            binding_requires_first_turn,
            config_write_gate: tokio::sync::Mutex::new(()),
        })
    }

    /// Subscribe to `runtime.tx` while snapshotting `baseline_seq = runtime.terminal_seq()`
    /// BEFORE `tx.subscribe()`, returning a weak-runtime lag probe that recovers a dropped
    /// terminal (`Finish` or `Error`) iff `last_terminal` carries `seq > baseline_seq`.
    pub fn subscribe_with_lag_probe(
        &self,
    ) -> (
        broadcast::Receiver<AgentStreamEvent>,
        Option<crate::agent_task::LagTerminalProbe>,
    ) {
        let baseline_seq = self.runtime.terminal_seq();
        let rx = self.runtime.tx.subscribe();
        let weak_runtime = Arc::downgrade(&self.runtime);
        let probe: crate::agent_task::LagTerminalProbe = Arc::new(move || {
            let rt = weak_runtime.upgrade()?;
            rt.last_terminal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|(seq, ev)| (*seq > baseline_seq).then(|| ev.clone()))
        });
        (rx, Some(probe))
    }

    /// Snapshot the next `runtime_stream_gen` floor (`stream_gen + 1`) that the
    /// upcoming `send_message` will mint on this session runtime.
    pub fn next_stream_gen_floor(&self) -> u64 {
        self.runtime.next_stream_gen_floor()
    }

    /// Subscribe to `runtime.tx` for a per-turn `StreamRelay` right before spawning
    /// `send_message`, snapshotting both `min_stream_gen = runtime.next_stream_gen_floor()`
    /// and `baseline_seq = runtime.terminal_seq()` BEFORE `tx.subscribe()`.
    pub fn subscribe_for_turn_relay(
        &self,
    ) -> (
        broadcast::Receiver<AgentStreamEvent>,
        u64,
        Option<crate::agent_task::LagTerminalProbe>,
    ) {
        let min_stream_gen = self.runtime.next_stream_gen_floor();
        let baseline_seq = self.runtime.terminal_seq();
        let rx = self.runtime.tx.subscribe();
        let weak_runtime = Arc::downgrade(&self.runtime);
        let probe: crate::agent_task::LagTerminalProbe = Arc::new(move || {
            let rt = weak_runtime.upgrade()?;
            rt.last_terminal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|(seq, ev)| {
                    (*seq > baseline_seq && SessionRuntime::event_matches_min_stream_gen(ev, min_stream_gen))
                        .then(|| ev.clone())
                })
        });
        (rx, min_stream_gen, Some(probe))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_midturn_settle_wait_ms_for_test(&self, ms: u64) {
        self.runtime.midturn_settle_wait_ms.store(ms, Ordering::SeqCst);
    }

    /// Subscribe to `runtime.tx` while snapshotting `baseline_seq = runtime.terminal_seq()`
    /// BEFORE `tx.subscribe()`, returning `(rx, baseline_seq, Some(probe))` where `probe`
    /// holds only a `Weak<SessionRuntime>` and recovers `(seq, event)` iff `seq > min_exclusive_seq`.
    pub fn subscribe_with_sequenced_lag_probe(
        &self,
    ) -> (
        broadcast::Receiver<AgentStreamEvent>,
        u64,
        Option<crate::agent_task::SequencedLagTerminalProbe>,
    ) {
        let baseline_seq = self.runtime.terminal_seq();
        let rx = self.runtime.tx.subscribe();
        let weak_runtime = Arc::downgrade(&self.runtime);
        let probe: crate::agent_task::SequencedLagTerminalProbe = Arc::new(move |min_exclusive_seq| {
            let rt = weak_runtime.upgrade()?;
            rt.last_terminal
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .and_then(|(seq, ev)| (*seq > min_exclusive_seq).then(|| (*seq, ev.clone())))
        });
        (rx, baseline_seq, Some(probe))
    }

    pub(crate) async fn send_with_stable_model(
        &self,
        data: SendMessageData,
        turn_model: &std::sync::OnceLock<Option<String>>,
    ) -> Result<(), AgentSendError> {
        let _gate = self.model_dispatch_gate.lock().await;
        let current_model = self.backend.selected_model();
        let expected = turn_model.get_or_init(|| current_model.clone()).clone();
        if expected != current_model {
            return Err(AgentSendError::from_agent_error(AgentError::bad_request(
                "Invalid parameters: the selected model changed. Send a new message to use it.",
            )));
        }
        struct ExpectedModelGuard<'a>(&'a dyn aionui_session::SessionBackend);
        impl Drop for ExpectedModelGuard<'_> {
            fn drop(&mut self) {
                self.0.set_expected_turn_model(None);
            }
        }
        self.backend.set_expected_turn_model(Some(expected));
        let _expected_guard = ExpectedModelGuard(self.backend.as_ref());
        self.send_message(data).await
    }

    fn next_command_id(&self) -> u64 {
        self.command_seq.fetch_add(1, Ordering::Relaxed) as u64
    }

    /// Build the multimodal `ContentBlock` vector for a prompt: partition
    /// attachments by the backend's declared prompt blocks — capable media
    /// becomes native Image/Audio blocks; everything else keeps the
    /// pre-multimodal form (path in the [[AION_FILES]] text + resource link).
    ///
    /// A native media block carries ONLY bytes: `ContentBlock::Image` is
    /// `{data, media_type}` with no path field, and `partition_media` has
    /// already stripped that path out of the [[AION_FILES]] text. So each
    /// natively-delivered attachment is PAIRED with a resource link to the very
    /// same file — the adapters render a link as an `[Attached file: <uri>]`
    /// text element (see `adapter/claude.rs` / `backend/codex_conn.rs`), which
    /// is how every non-media attachment already travels and how images
    /// travelled before the multimodal split. Without the pair, an agent that
    /// can both see and read files gets pixels it cannot open (Sentry
    /// 7677917218). The pair is gated on the backend advertising `resource`:
    /// an un-advertised block is rejected at dispatch and would kill the whole
    /// Send (`BlockSet::allows`).
    ///
    /// A read failure degrades that attachment back to a resource link alone —
    /// the path also remains in the original text because partition already ran,
    /// which the adapters tolerate (they resolve links independently of the
    /// text). Shared by `send_message` and `deliver_midturn`.
    async fn build_prompt_blocks(&self, data: &SendMessageData) -> Vec<ContentBlock> {
        let partition = crate::media::partition_media(&data.content, &data.files, self.prompt_media_caps());
        let link_media_paths = self.backend.capabilities().prompt_blocks.resource;
        let mut content: Vec<ContentBlock> = Vec::new();
        if !partition.content.is_empty() {
            content.push(ContentBlock::Text(partition.content));
        }
        for path in partition.path_files {
            // File paths ride as resource links; the claude/codex adapters resolve
            // them (Read tool / base64) at dispatch time.
            content.push(ContentBlock::ResourceLink {
                uri: path,
                mime_type: None,
            });
        }
        let mut media_links = 0usize;
        for attachment in &partition.media {
            match crate::media::read_media_bytes(attachment).await {
                Some(bytes) => {
                    content.push(match attachment.kind {
                        crate::media::MediaKind::Image => ContentBlock::Image {
                            data: bytes,
                            media_type: attachment.mime.clone(),
                        },
                        crate::media::MediaKind::Audio => ContentBlock::Audio {
                            data: bytes,
                            media_type: attachment.mime.clone(),
                        },
                    });
                    // Pair the bytes with the path (see the fn doc): the block
                    // itself has no uri field and the text no longer lists it.
                    if link_media_paths {
                        content.push(ContentBlock::ResourceLink {
                            uri: attachment.path.clone(),
                            mime_type: Some(attachment.mime.clone()),
                        });
                        media_links += 1;
                    }
                }
                None => content.push(ContentBlock::ResourceLink {
                    uri: attachment.path.clone(),
                    mime_type: Some(attachment.mime.clone()),
                }),
            }
        }
        if !partition.media.is_empty() {
            let (images, audios) = content.iter().fold((0usize, 0usize), |(i, a), b| match b {
                ContentBlock::Image { .. } => (i + 1, a),
                ContentBlock::Audio { .. } => (i, a + 1),
                _ => (i, a),
            });
            tracing::info!(
                conversation_id = %self.conversation_id,
                msg_id = %data.msg_id,
                images,
                audios,
                media_links,
                "session prompt carries native media content blocks"
            );
        }
        content
    }

    /// B5 mid-turn delivery: hand a message to the RUNNING turn instead of
    /// opening a new one. Dispatches `Command::Steer` (codex `turn/steer`;
    /// claude direct stdin user-frame write) with `data.msg_id` as the
    /// correlation id both CLIs round-trip (claude user-frame `uuid` echoed via
    /// `command_lifecycle`; codex `clientUserMessageId`).
    ///
    /// Deliberately NOT `send_message`: no `AgentStreamEvent::Start` emit and
    /// no status flip — the message folds into the ACTIVE turn, whose relay and
    /// status are already live (a stray Start would open a phantom turn
    /// boundary mid-stream).
    pub async fn deliver_midturn(&self, data: SendMessageData) -> Result<(), AgentSendError> {
        let _reap_work = self.runtime.begin_idle_reap_work();
        let Some(_send_guard) = self.runtime.idle_gate.enter_send() else {
            return Err(AgentSendError::from_agent_error(AgentError::timeout(
                "Agent session was recycled right before mid-turn send; retrying on fresh runtime",
            )));
        };
        if self.runtime.revoked.load(Ordering::SeqCst) || self.anchor_guard.is_revoked() || self.backend.is_terminated()
        {
            return Err(AgentSendError::from_agent_error(AgentError::timeout(
                "Agent session was recycled right before mid-turn send; retrying on fresh runtime",
            )));
        }
        self.runtime.touch();
        let content = self.build_prompt_blocks(&data).await;
        self.dump_session_cli_final_input(&content, Some(data.msg_id.as_str()));
        let cmd = Command::Steer {
            content,
            client_msg_id: Some(data.msg_id),
        };
        match self.backend.dispatch(cmd).await {
            Ok(_) => Ok(()),
            Err(e) => {
                let err_msg = e.to_string();
                if err_msg.to_ascii_lowercase().contains("no active turn to steer")
                    && !self.backend.has_active_turn().await
                {
                    let wait_ms = self.runtime.midturn_settle_wait_ms.load(Ordering::SeqCst);
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(wait_ms), async {
                        loop {
                            let notified = self.runtime.turn_settled_notify.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            if (self.runtime.status() != Some(ConversationStatus::Running)
                                && !self.runtime.terminal_flush_pending.load(Ordering::SeqCst))
                                || self.runtime.revoked.load(Ordering::SeqCst)
                            {
                                break;
                            }
                            notified.await;
                        }
                    })
                    .await;
                }
                // Preserve the backend's message text: the conversation layer
                // classifies codex's "no active turn to steer" rejection to fall
                // back to the normal new-turn path.
                Err(AgentSendError::from_agent_error(AgentError::bad_gateway(err_msg)))
            }
        }
    }

    /// DEV (`--dump-prompts`): dump this turn's final input blocks as a
    /// `session-cli-final-input` JSON, symmetric with the ACP path's
    /// `acp-final-input`. Best-effort: a failure only warns and never affects
    /// the send. No-op when `--dump-prompts` is off (`prompt_dump == None`).
    fn dump_session_cli_final_input(&self, content: &[ContentBlock], client_msg_id: Option<&str>) {
        let Some(dump) = self.prompt_dump.as_ref() else {
            return;
        };
        let input = serde_json::json!({ "content": session_content_blocks_to_json(content) });
        let resolved_context = serde_json::json!({ "workspace": &self.workspace });
        match crate::dev_prompt_dump::dump_agent_final_input(
            &dump.dir,
            crate::dev_prompt_dump::AgentFinalInputDump {
                kind: "session-cli-final-input",
                backend: dump.backend,
                conversation_id: &self.conversation_id,
                session_id: self.runtime.session_id().as_deref(),
                msg_id: client_msg_id,
                turn_id: None,
                input,
                resolved_context,
            },
        ) {
            Ok(path) => tracing::debug!(
                conversation_id = %self.conversation_id,
                path = %path.display(),
                "DEV session-cli final input dump written"
            ),
            Err(error) => tracing::warn!(
                conversation_id = %self.conversation_id,
                error = %error,
                "DEV session-cli final input dump failed"
            ),
        }
    }

    // ── enum-level helpers forwarded from AgentInstance::Session ──────────
    // Backed by the backend's cheap sync `capabilities()` snapshot (reflects
    // late model/mode/config discovery) and `dispatch` for mutations.

    /// Pending confirmations, projected from the backend's live
    /// `pending_permission_requests()`. The REST `/confirmations` recovery path
    /// (frontend `usePendingConfirmationsRecovery`) calls this on mount/reconnect to
    /// rebuild permission cards that were raised while the page was away — WITHOUT
    /// this returning them, a mid-turn permission (or AskUserQuestion) raised before
    /// the client subscribed is lost and the turn hangs forever waiting for an answer
    /// that can never be given. The card id == call_id == request_id, matching the
    /// live `AcpPermission` frame so a duplicate live+recovered pair de-dups. Options
    /// mirror the live translation: AskUserQuestion → its question options, else the
    /// generic allow/deny.
    /// Raise a tool approval that came from OUTSIDE the backend's stream and
    /// block until the user answers.
    ///
    /// Only Antigravity uses this: agy cannot prompt in headless mode, so its
    /// `PreToolUse` hook calls AionUi over HTTP instead, and that request lands
    /// here. Backends that raise permissions on their own wire return `Denied`
    /// from the trait default and never reach this path.
    pub async fn request_external_permission(
        &self,
        tool_name: String,
        input: serde_json::Value,
    ) -> aionui_session::PermissionDecision {
        self.backend.request_external_permission(tool_name, input).await
    }

    pub fn get_confirmations(&self) -> Vec<aionui_common::Confirmation> {
        self.backend
            .pending_permission_requests()
            .into_iter()
            .map(|p| {
                let is_ask = p.tool_name == "AskUserQuestion";
                let options = if is_ask {
                    // `p.questions` is the bare `questions[]` ARRAY, but the
                    // projector expects the whole tool input and does its own
                    // `.get("questions")` — passing the array straight through
                    // made recovery silently degrade to the generic
                    // Allow/AllowAlways/Reject card (live e2e catch, 2026-08-04).
                    // Re-wrap to the input shape the live path uses.
                    let input = p.questions.as_ref().map(|qs| serde_json::json!({ "questions": qs }));
                    ask_user_question_options(input.as_ref())
                } else {
                    Vec::new()
                };
                let options = if options.is_empty() {
                    default_permission_options()
                } else {
                    options
                };
                aionui_common::Confirmation {
                    id: p.request_id.clone(),
                    call_id: p.request_id,
                    title: (!p.tool_name.is_empty()).then(|| p.tool_name.clone()),
                    action: None,
                    description: String::new(),
                    command_type: None,
                    // The full question payload rides along so the frontend
                    // recovery rebuilds the REAL question card; the flattened
                    // options above stay as the fallback for older frontends.
                    questions: if is_ask { p.questions.clone() } else { None },
                    options: options
                        .into_iter()
                        .map(|o| aionui_common::ConfirmationOption {
                            label: o.name,
                            value: serde_json::Value::String(o.option_id),
                            params: None,
                        })
                        .collect(),
                }
            })
            .collect()
    }

    /// Answer a pending permission. `data` is the option the user picked (the card
    /// echoes the option's `option_id` — a string, or `{option_id|value}` object).
    /// The picked id maps to the answer:
    ///   - `reject`        → Denied
    ///   - `allow_always`  → AllowAlways
    ///   - `allow`         → Approved
    ///   - anything else   → an AskUserQuestion answer LABEL → Approved + `selected`
    ///     (claude keys the AskUserQuestion answer by the chosen label — see
    ///     claude_conn `build_control_response`; single-select single-question path).
    ///
    /// Answer a structured question card (AskUserQuestion) — the DEDICATED
    /// typed channel (2026-08-05 ruling: question answers do not ride the
    /// permission confirm endpoint). `answers: None` = the user dismissed the
    /// card; the claude adapter maps that to a deny (an allow with no answers
    /// is silent data loss — claude drops unanswered questions, live 2.1.178).
    pub fn answer_ask(
        &self,
        request_id: &str,
        answers: Option<Vec<aionui_api_types::AskQuestionAnswer>>,
    ) -> Result<(), AgentError> {
        // api-types is the conversation layer's currency; convert to the
        // session command's own type at this boundary.
        let answers = answers.map(|list| {
            list.into_iter()
                .map(|a| aionui_session::QuestionAnswer {
                    question: a.question,
                    labels: a.labels,
                })
                .collect::<Vec<_>>()
        });
        let backend = self.backend.clone();
        let request_id = request_id.to_string();
        let conv_id = self.conversation_id.clone();
        // Same fire-and-forget shape as confirm(): the REST reply has already
        // returned by the time the dispatch runs, so a failure here MUST be
        // surfaced in the log or a wedged ask is undiagnosable in production.
        tokio::spawn(async move {
            let command = aionui_session::Command::AnswerAsk {
                request_id: request_id.clone(),
                answers,
            };
            match backend.dispatch(command).await {
                Ok(_) => tracing::info!(
                    conv_id = %conv_id,
                    request_id = %request_id,
                    "ask answer delivered to backend (dedicated channel)"
                ),
                Err(e) => tracing::error!(
                    conv_id = %conv_id,
                    request_id = %request_id,
                    error = %e,
                    "ask answer FAILED after REST reply already returned success — claude stays blocked on can_use_tool"
                ),
            }
        });
        Ok(())
    }

    /// `always_allow` (legacy flag) forces AllowAlways regardless.
    pub fn confirm(
        &self,
        _msg_id: &str,
        call_id: &str,
        data: serde_json::Value,
        always_allow: bool,
    ) -> Result<(), AgentError> {
        use aionui_session::PermissionDecision;
        let picked = confirm_option_id(&data);
        let (decision, selected) = if always_allow {
            (PermissionDecision::AllowAlways, None)
        } else {
            match picked.as_deref() {
                Some(PERM_REJECT) => (PermissionDecision::Denied, None),
                Some(PERM_ALLOW_ALWAYS) => (PermissionDecision::AllowAlways, None),
                Some(PERM_ALLOW) | None => (PermissionDecision::Approved, None),
                // A question answer label (AskUserQuestion): approve and forward the
                // label so claude records it as the chosen answer.
                Some(label) => (PermissionDecision::Approved, Some(label.to_owned())),
            }
        };
        let backend = self.backend.clone();
        let request_id = call_id.to_string();
        let conv_id = self.conversation_id.clone();
        // dispatch is async; confirm() is sync in IAgentTask's sibling API, so
        // fire-and-forget on the runtime (the answer rides the stdin FIFO). The
        // REST confirm has already returned success by the time this runs, so a
        // dispatch failure here is INVISIBLE to the caller — it MUST be surfaced
        // in the log or a wedged permission (claude blocked forever on
        // can_use_tool) is undiagnosable in production.
        tokio::spawn(async move {
            match backend
                .dispatch(Command::AnswerPermission {
                    request_id: request_id.clone(),
                    decision,
                    selected,
                    answers: Vec::new(),
                })
                .await
            {
                Ok(_) => tracing::info!(
                    conv_id = %conv_id,
                    request_id = %request_id,
                    "permission answer delivered to backend"
                ),
                Err(e) => tracing::error!(
                    conv_id = %conv_id,
                    request_id = %request_id,
                    error = %e,
                    "permission answer FAILED after REST confirm already returned success — claude stays blocked on can_use_tool"
                ),
            }
        });
        Ok(())
    }

    /// Resolve the catalog to serve: the backend's LIVE `capabilities()` when it has
    /// discovered models/modes, else the cold-start `catalog_preload` (last session's
    /// persisted handshake). The LIST and the CURRENT of each axis fall back
    /// INDEPENDENTLY — this matters at cold-start: the backend seeds `caps.current_model`
    /// /`caps.current_mode` from the RESOLVED snapshot at spawn (claude_conn spawn:
    /// `caps.current_model = config.model`, where config.model came from the persisted
    /// `current_model_id` column), so it is already the user's last interactive switch
    /// even before the initialize round-trip lands and fills `available_models`. The
    /// preload's current, by contrast, is frozen at the PRIOR session's write-back
    /// (`spawn_catalog_writeback` runs once at open, not on a mid-turn switch), so a
    /// list-emptiness-gated fallback would show a stale model in the pre-init window
    /// whenever the user switched mid-turn last session (backend runs the right model,
    /// picker briefly showed the old one). So: the LIST prefers live (non-empty) then
    /// preload; the CURRENT prefers `caps` (already snapshot-seeded) then preload.
    /// `None`-current + no preload = None (getters then lean on the runtime override).
    fn effective_catalog(
        &self,
    ) -> (
        Vec<aionui_session::ModelInfo>,
        Option<String>,
        Vec<aionui_session::ModeInfo>,
        Option<String>,
    ) {
        let caps = self.backend.capabilities();
        let models = if caps.available_models.is_empty() {
            self.catalog_preload.available_models.clone()
        } else {
            caps.available_models
        };
        let current_model = caps
            .current_model
            .or_else(|| self.catalog_preload.current_model.clone());
        let modes = if caps.available_modes.is_empty() {
            self.catalog_preload.available_modes.clone()
        } else {
            caps.available_modes
        };
        let current_mode = caps.current_mode.or_else(|| self.catalog_preload.current_mode.clone());
        (models, current_model, modes, current_mode)
    }

    /// Current mode: the optimistic override (last `set_config_option("mode")`) wins
    /// over the capabilities snapshot, which lags an in-band switch.
    pub async fn mode(&self) -> Result<aionui_api_types::AgentModeResponse, AgentError> {
        let caps = self.backend.capabilities();
        // Preload fallback: on cold-start resume the live catalog is empty until the
        // initialize round-trip lands, so serve the last-discovered current_mode
        // until then (override still wins; live current_mode overwrites once present).
        let current_mode = caps.current_mode.or_else(|| self.catalog_preload.current_mode.clone());
        Ok(aionui_api_types::AgentModeResponse {
            mode: self.runtime.mode_override().or(current_mode).unwrap_or_default(),
            initialized: true,
        })
    }

    /// Current model + catalog. The optimistic override (last set_config_option
    /// "model") wins over the capabilities snapshot (claude gives set_model no
    /// confirmation wire, so caps.current_model never reflects the switch).
    pub async fn get_model(&self) -> Result<aionui_api_types::GetModelInfoResponse, AgentError> {
        // Live catalog wins; cold-start resume falls back to the persisted-handshake
        // preload so the picker is populated before the initialize round-trip lands.
        let (models, current_model, _modes, _mode) = self.effective_catalog();
        let override_model = self.runtime.model_override();
        if models.is_empty() && current_model.is_none() && override_model.is_none() {
            return Ok(aionui_api_types::GetModelInfoResponse { model_info: None });
        }
        let available_models: Vec<aionui_api_types::ModelInfoEntry> = models
            .iter()
            .map(|m| aionui_api_types::ModelInfoEntry {
                id: m.id.clone(),
                label: m.name.clone(),
            })
            .collect();
        let current_id = override_model.or(current_model);
        let current_label = current_id
            .as_ref()
            .and_then(|id| available_models.iter().find(|e| &e.id == id).map(|e| e.label.clone()));
        Ok(aionui_api_types::GetModelInfoResponse {
            model_info: Some(aionui_api_types::ModelInfoPayload {
                current_model_id: current_id.clone(),
                current_model_label: current_label.or(current_id),
                available_models,
            }),
        })
    }

    /// The session runtime, for tests that need to drive the pump's projection directly
    /// (the pump is spawned internally and holds the only other handle).
    #[cfg(test)]
    fn runtime_for_test(&self) -> &SessionRuntime {
        &self.runtime
    }

    /// Config-options (mode + model selects). For each select the optimistic override
    /// (last set_config_option) wins over the capabilities snapshot's current_value —
    /// this is what makes set_config_option's observed re-read succeed (the snapshot
    /// lags an in-band claude switch).
    pub async fn get_config_options(&self) -> Result<aionui_api_types::GetConfigOptionsResponse, AgentError> {
        // Live catalog wins; cold-start resume falls back to the persisted-handshake
        // preload (per-axis) so the picker renders before the initialize round-trip lands.
        let (models, current_model, modes, current_mode) = self.effective_catalog();
        // The effort catalog depends on the EFFECTIVE current model (override wins over the
        // snapshot's current_model), resolved before the model option consumes it below.
        let effective_model = self.runtime.model_override().or_else(|| current_model.clone());
        // Mirror what the BACKEND reports into the runtime so the event pump can apply the
        // same `override → caps` fallback when it re-projects this snapshot. The pump holds
        // no backend Arc and would otherwise send `None` for every axis the user never
        // picked — and since the frontend REPLACES its whole snapshot on that frame, those
        // pickers would go blank (this is the one path that sees both sides).
        self.runtime.set_caps_fallback(CapsFallback {
            mode: current_mode.clone(),
            model: current_model.clone(),
            effort: self.backend.capabilities().current_effort,
        });
        // Same reason, for the catalog itself: a later confirmation has to re-project the
        // WHOLE snapshot, and the pump can only do that from a catalog it was handed.
        // `CatalogUpdated` is not a reliable supply — agy emits none at all (its modes are
        // static), so gating on it left agy's picker stuck on "switching…" with no signal
        // that could ever clear it. This path always runs first: the frontend reads
        // config-options on mount, before any switch is possible.
        if !modes.is_empty() || !models.is_empty() {
            self.runtime.set_last_catalog(modes.clone(), models.clone());
        }
        let mut config_options = Vec::new();
        if !modes.is_empty() {
            config_options.push(aionui_api_types::AcpConfigOptionDto {
                id: "mode".into(),
                name: Some("Mode".into()),
                label: None,
                description: None,
                category: Some("mode".into()),
                option_type: "select".into(),
                current_value: self.runtime.mode_override().or(current_mode),
                options: modes
                    .iter()
                    .map(|m| aionui_api_types::AcpConfigSelectOptionDto {
                        value: m.id.clone(),
                        name: Some(m.name.clone()),
                        label: None,
                        description: m.description.clone(),
                    })
                    .collect(),
            });
        }
        if !models.is_empty() || (self.agent_type == AgentType::Antigravity && effective_model.is_some()) {
            config_options.push(aionui_api_types::AcpConfigOptionDto {
                id: "model".into(),
                name: Some("Model".into()),
                label: None,
                description: None,
                category: Some("model".into()),
                option_type: "select".into(),
                current_value: self.runtime.model_override().or(current_model),
                options: models
                    .iter()
                    .map(|m| aionui_api_types::AcpConfigSelectOptionDto {
                        value: m.id.clone(),
                        name: Some(m.name.clone()),
                        label: None,
                        description: m.description.clone(),
                    })
                    .collect(),
            });
        }
        // Reasoning-effort ("thought level") axis — the direct-CLI analogue of the ACP
        // path's `thought_level` config option (category-keyed so AionUi's
        // `deriveSelectOption(..., 'thought_level', ['reasoning_effort'])` lights the
        // picker's effort group). Only claude advertises per-model `supportedEffortLevels`;
        // the option is emitted only when the resolved current model actually offers
        // efforts. `current_value` prefers the optimistic override (claude emits no echo
        // for effort) then the backend's synchronously-seeded `current_effort`.
        let caps = self.backend.capabilities();
        let efforts = resolve_current_model_efforts(&models, effective_model.as_deref());
        if !efforts.is_empty() {
            config_options.push(aionui_api_types::AcpConfigOptionDto {
                id: "reasoning_effort".into(),
                name: Some("Thinking".into()),
                label: None,
                description: None,
                category: Some("thought_level".into()),
                option_type: "select".into(),
                current_value: self.runtime.effort_override().or(caps.current_effort),
                options: efforts
                    .iter()
                    .map(|e| aionui_api_types::AcpConfigSelectOptionDto {
                        value: e.clone(),
                        name: Some(e.clone()),
                        label: None,
                        description: None,
                    })
                    .collect(),
            });
        }
        Ok(aionui_api_types::GetConfigOptionsResponse { config_options })
    }

    fn has_live_resume_failure_proof(&self) -> bool {
        !self.runtime.revoked.load(Ordering::SeqCst)
            && !self.anchor_guard.is_revoked()
            && !self.backend.is_terminated()
            && !self.runtime.any_turn_completed.load(Ordering::Relaxed)
            && self.backend.has_positive_resume_failure_proof()
    }

    fn has_eager_resume_failure_proof(&self) -> bool {
        // The ACP-family direct CLI task that binds without a first turn is
        // Codex. First-turn binding backends need a matching error as well as
        // the stage proof before a caller can conclude the anchor is dead.
        self.agent_type == AgentType::Acp && !self.binding_requires_first_turn && self.has_live_resume_failure_proof()
    }

    pub async fn has_unrecovered_resume_failure_proof(&self) -> bool {
        if !self.has_eager_resume_failure_proof() {
            return false;
        }
        let state = self.anchor_guard.state.lock().await;
        self.has_eager_resume_failure_proof()
            && state.origin.resume_session_id().is_some()
            && state.resume_anchor_to_clear.is_some()
    }

    pub async fn clear_dead_resume_anchor_if_proven(&self) -> Result<bool, AgentError> {
        if !self.has_unrecovered_resume_failure_proof().await {
            return Ok(false);
        }
        self.clear_proven_resume_anchor().await
    }

    async fn clear_proven_resume_anchor(&self) -> Result<bool, AgentError> {
        let Some(repo) = self
            .session_repo
            .as_deref()
            .filter(|_| self.has_live_resume_failure_proof())
        else {
            return Ok(false);
        };
        match self
            .anchor_guard
            .try_clear_dead_anchor(repo, &self.user_id, &self.conversation_id, Some(&self.runtime.binding))
            .await
        {
            Ok(true) => {
                let _ = self
                    .runtime
                    .tx
                    .send(AgentStreamEvent::Tips(dead_resume_anchor_cleared_tip()));
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(AnchorBindingError::AnchorCasConflict) => {
                self.anchor_guard.mark_revoked_sync();
                self.runtime.binding.reject(AnchorBindingError::AnchorCasConflict);
                Err(AgentError::AnchorCasConflict)
            }
            Err(other) => Err(AgentError::internal(other.to_string())),
        }
    }

    /// Apply a config option (mode/model/other) via dispatch.
    pub async fn set_config_option(
        &self,
        option_id: &str,
        value: &str,
    ) -> Result<aionui_api_types::SetConfigOptionResponse, AgentError> {
        self.set_config_option_inner(option_id, value, false).await
    }

    pub(crate) async fn set_config_option_inner(
        &self,
        option_id: &str,
        value: &str,
        required: bool,
    ) -> Result<aionui_api_types::SetConfigOptionResponse, AgentError> {
        let antigravity_model = self.agent_type == AgentType::Antigravity && option_id == "model";
        let _gate = if antigravity_model {
            Some(self.model_dispatch_gate.lock().await)
        } else {
            None
        };
        let value = if antigravity_model {
            ModelSelectionKind::explicit(Some(value))
                .ok_or_else(|| AgentError::bad_request("Select a concrete Antigravity model"))?
        } else {
            value
        };
        // Validate a runtime mode/model switch against the advertised catalog BEFORE
        // dispatch — the ACP `clear_invalid_desired_*` semantic, but as REJECT+report
        // (not silent-drop) since this is an explicit user action at the single runtime
        // chokepoint. An EMPTY / not-yet-discovered catalog is permissive (matches ACP
        // `is_mode_valid`/`is_model_valid`: an absent catalog cannot invalidate — the
        // capabilities snapshot may simply not have the list yet). Only a NON-empty
        // catalog that omits `value` rejects. Other option ids (effort/thought_level)
        // are validated by the backend itself (claude effort catalog check).
        let caps = self.backend.capabilities();
        let model_catalog_state = match caps.model_catalog_state {
            aionui_session::ModelCatalogState::Unknown if !self.catalog_preload.available_models.is_empty() => {
                aionui_session::ModelCatalogState::Stale
            }
            live_state => live_state,
        };
        // A NON-empty catalog that omits `value` is the only rejection case (empty
        // catalog = permissive, per the comment above). `known` = catalog carries value.
        let invalid = |catalog_has_value: bool, catalog_empty: bool| !catalog_empty && !catalog_has_value;
        match option_id {
            "mode"
                if invalid(
                    caps.available_modes.iter().any(|m| m.id == value),
                    caps.available_modes.is_empty(),
                ) =>
            {
                return Err(AgentError::bad_request(format!(
                    "mode '{value}' is not one of the available modes"
                )));
            }
            "model"
                if (!antigravity_model || model_catalog_state == aionui_session::ModelCatalogState::Refreshed)
                    && invalid(
                        caps.available_models.iter().any(|m| m.id == value),
                        caps.available_models.is_empty(),
                    ) =>
            {
                let message = format!("model '{value}' is not one of the available models");
                return Err(if antigravity_model {
                    AgentError::model_not_found(message)
                } else {
                    AgentError::bad_request(message)
                });
            }
            _ => {}
        }
        let cmd = match option_id {
            "mode" => Command::SetMode {
                mode: value.to_string(),
            },
            "model" => Command::SetModel {
                model: value.to_string(),
            },
            other => Command::SetConfigOption {
                option_id: other.to_string(),
                value: value.to_string(),
            },
        };
        let _config = self.config_write_gate.lock().await;
        if self.anchor_guard.is_revoked() {
            return Err(AgentError::AnchorCasConflict);
        }
        let receipt = if required {
            self.backend.dispatch_required_config(cmd).await
        } else {
            self.backend.dispatch(cmd).await
        }
        .map_err(|e| match e {
            BackendError::SessionNotFound(detail) if self.has_eager_resume_failure_proof() => {
                AgentError::not_found(format!("Session not found: {detail}"))
            }
            aionui_session::BackendError::ModelRejected(detail) => AgentError::model_not_found(detail),
            other => AgentError::bad_request(other.to_string()),
        })?;
        if !receipt.accepted {
            return Err(AgentError::bad_request("The backend rejected the configuration change"));
        }
        // Where does this switch actually land? Asked of the LIVE backend rather than
        // assumed, because the answer moves: claude queues a control frame raised
        // mid-turn but writes an idle one straight out, so the same backend answers
        // differently second to second. Read right after dispatch, the closest we can get
        // to the instant the backend decided (the alternative, threading the verdict back
        // through `CommandReceipt`, would touch ~58 construction sites for one bit).
        let caps = self.backend.capabilities();
        let deferred = (option_id == "mode" && caps.mode_switch_effect == aionui_session::ModeSwitchEffect::NextTurn)
            || (antigravity_model && caps.model_switch_effect == aionui_session::ModeSwitchEffect::NextTurn);
        // Cache the requested value as an optimistic override for mode/model, then
        // re-read the config-options snapshot so the response satisfies the frontend's
        // `hasObservedValue` contract (confirmation == Observed AND the option's
        // current_value == requested). This is required because claude's own
        // `capabilities()` does NOT reflect an in-band switch synchronously (set_model
        // has no confirmation wire; set_permission_mode confirms only via a later
        // async system/status), so without the override the option would never read
        // back as observed and the frontend would reject the switch as `command_ack`.
        // Mirrors the clean-slate runtime's optimistic override + observed re-read.
        // effort/thought_level is now a surfaced picker option too (id `reasoning_effort`,
        // category `thought_level`), so it also caches an override + falls through to the
        // observed re-read — the frontend's `hasObservedValue` requires Observed AND the
        // option's current_value == requested, same as mode/model.
        if !deferred || antigravity_model {
            self.persist_confirmed_config(option_id, value).await?;
        }
        match option_id {
            // Adopt the value as the picker highlight ONLY when it is really in force.
            // Writing the override for a deferred switch is exactly what made the old
            // response self-fulfilling — it read straight back and reported Observed
            // while the agent still enforced the previous mode. Left unwritten, the
            // snapshot keeps reporting the mode actually governing tool approvals, and
            // the event pump adopts the new one when the agent confirms it.
            "mode" => {
                if !deferred {
                    self.runtime.set_mode_override(value.to_string());
                }
            }
            "model" => self.runtime.set_model_override(value.to_string()),
            "effort" | "reasoning_effort" | "thought_level" => {
                // Optimistic highlight: claude emits no effort echo, so the streaming
                // catalog push reads the current level from this override.
                self.runtime.set_effort_override(value.to_string());
            }
            _ => {
                return Ok(aionui_api_types::SetConfigOptionResponse {
                    confirmation: aionui_api_types::ConfigOptionConfirmation::CommandAck,
                    config_options: None,
                });
            }
        }
        let snapshot = self.get_config_options().await?;
        // Effort is emitted under the canonical id `reasoning_effort` (category
        // `thought_level`); a caller may address it via any of its aliases, so match by
        // category for the effort axis and by id otherwise.
        let is_effort_alias = matches!(option_id, "effort" | "reasoning_effort" | "thought_level");
        let observed = snapshot
            .config_options
            .iter()
            .find(|o| {
                if is_effort_alias {
                    o.category.as_deref() == Some("thought_level")
                } else {
                    o.id == option_id
                }
            })
            .and_then(|o| o.current_value.as_deref())
            == Some(value);
        Ok(aionui_api_types::SetConfigOptionResponse {
            // `deferred` first: a deferred switch deliberately leaves `current_value` on
            // the old mode, so `observed` is false for the honest reason and must not be
            // downgraded to the ambiguous `CommandAck`.
            confirmation: if deferred {
                aionui_api_types::ConfigOptionConfirmation::PendingNextTurn
            } else if observed || antigravity_model || required {
                aionui_api_types::ConfigOptionConfirmation::Observed
            } else {
                aionui_api_types::ConfigOptionConfirmation::CommandAck
            },
            config_options: Some(snapshot.config_options),
        })
    }

    async fn persist_confirmed_config(&self, option_id: &str, value: &str) -> Result<(), AgentError> {
        let Some(repo) = self.session_repo.as_deref() else {
            return Ok(());
        };
        let key = if is_effort_option(option_id) {
            EFFORT_CONFIG_KEY
        } else {
            option_id
        };
        let params = SaveRuntimeStateParams {
            current_mode_id: (key == "mode").then_some(Some(value)),
            current_model_id: (key == "model").then_some(Some(value)),
            config_selection: Some((key, value)),
            ..Default::default()
        };
        self.anchor_guard
            .save_runtime_state(repo, &self.user_id, &self.conversation_id, params)
            .await
            .map_err(|error| {
                if error == AnchorBindingError::AnchorCasConflict {
                    self.anchor_guard.mark_revoked_sync();
                    self.runtime.binding.reject(error);
                    AgentError::AnchorCasConflict
                } else {
                    AgentError::internal(error.to_string())
                }
            })
    }

    /// Session usage snapshot, served from the persisted `context_usage` runtime
    /// state that the event pump writes on every `UsageDelta`.
    ///
    /// Reading through the repo (rather than an in-memory field) is what makes the
    /// figure survive a conversation switch: the task is dropped when the session
    /// is reaped, so anything held only in memory would be gone and the indicator
    /// would sit blank until the next turn produced fresh usage. Without a repo
    /// (tests) or with no row yet, `None` — the indicator simply stays empty.
    pub async fn get_usage(&self) -> Result<Option<serde_json::Value>, AgentError> {
        let Some(repo) = self.session_repo.as_ref() else {
            return Ok(None);
        };
        let state = repo
            .load_runtime_state_for_user(&self.user_id, &self.conversation_id)
            .await
            .map_err(|e| AgentError::internal(format!("Failed to load usage state: {e}")))?;
        Ok(state
            .and_then(|s| s.context_usage_json)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok()))
    }

    /// Slash commands from the live capabilities snapshot.
    pub async fn get_slash_commands(&self) -> Result<Vec<aionui_api_types::SlashCommandItem>, AgentError> {
        let caps = self.backend.capabilities();
        Ok(caps
            .slash_commands
            .iter()
            .map(|c| aionui_api_types::SlashCommandItem {
                command: c.name.clone(),
                description: c.description.clone().unwrap_or_default(),
                completion_behavior: None,
                empty_turn_tip_code: None,
                empty_turn_tip_params: None,
            })
            .collect())
    }
}

#[async_trait::async_trait]
impl IAgentTask for SessionAgentTask {
    fn is_antigravity_acp(&self) -> bool {
        self.backend.antigravity_acp_pending_prompts().is_some()
    }
    fn turn_activity(&self) -> Option<crate::TurnActivity> {
        let pending = self.backend.antigravity_acp_pending_prompts()?;
        (self.runtime.status() == Some(ConversationStatus::Running)).then(|| {
            self.runtime
                .activity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot(pending)
        })
    }

    fn agent_type(&self) -> AgentType {
        self.agent_type
    }

    fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    fn workspace(&self) -> &str {
        &self.workspace
    }

    fn status(&self) -> Option<ConversationStatus> {
        self.runtime.status.lock().ok().and_then(|g| *g)
    }

    fn last_activity_at(&self) -> TimestampMs {
        self.runtime.last_activity_ms.load(Ordering::Relaxed)
    }

    fn live_background_tasks(&self) -> usize {
        self.runtime.idle_gate.live_background_tasks()
    }

    fn runtime_provider_label(&self) -> Option<&str> {
        self.provider_label
    }

    fn provider_identity_fingerprint(&self) -> Option<String> {
        self.runtime.provider_identity_fingerprint.clone()
    }

    fn reap_on_turn_end(&self) -> bool {
        self.runtime.reap_on_turn_end.load(Ordering::Acquire)
    }

    fn mark_reap_on_turn_end(&self) {
        self.runtime.mark_reap_on_turn_end();
    }

    fn wait_reap_ready(&self) -> Option<futures_util::future::BoxFuture<'static, ()>> {
        let runtime = Arc::clone(&self.runtime);
        Some(Box::pin(async move {
            loop {
                let notified = runtime.reap_ready_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if runtime.reap_ready() {
                    return;
                }
                notified.await;
            }
        }))
    }

    fn has_positive_resume_failure_proof(&self, expected_session_id: &str) -> bool {
        !self.runtime.any_turn_completed.load(Ordering::Relaxed)
            && self.backend.has_positive_resume_failure_proof()
            && self
                .anchor_guard
                .state
                .try_lock()
                .is_ok_and(|state| state.origin.resume_session_id() == Some(expected_session_id))
    }

    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.runtime.tx.subscribe()
    }

    fn subscribe_with_lag_probe(
        &self,
    ) -> (
        broadcast::Receiver<AgentStreamEvent>,
        Option<crate::agent_task::LagTerminalProbe>,
    ) {
        SessionAgentTask::subscribe_with_lag_probe(self)
    }

    fn subscribe_with_sequenced_lag_probe(
        &self,
    ) -> (
        broadcast::Receiver<AgentStreamEvent>,
        u64,
        Option<crate::agent_task::SequencedLagTerminalProbe>,
    ) {
        SessionAgentTask::subscribe_with_sequenced_lag_probe(self)
    }

    fn bound_session_watch(&self) -> tokio::sync::watch::Receiver<Option<BoundSessionInfo>> {
        self.runtime.binding.bound_watch()
    }

    fn binding_result_watch(&self) -> tokio::sync::watch::Receiver<Option<AnchorBindingResult>> {
        self.runtime.binding.result_watch()
    }

    async fn matches_anchor_attempt(&self, ticket: &AcpAnchorTicket) -> bool {
        self.anchor_guard
            .matches_attempt_with_repo(
                self.session_repo.as_deref(),
                &self.user_id,
                &self.conversation_id,
                ticket,
            )
            .await
    }

    async fn acp_anchor_ticket(&self) -> Option<AcpAnchorTicket> {
        self.anchor_guard
            .initialized_ticket(self.session_repo.as_deref(), &self.user_id, &self.conversation_id)
            .await
    }

    fn binding_requires_first_turn(&self) -> bool {
        self.binding_requires_first_turn
    }

    fn turn_finished_normally(&self) -> bool {
        self.runtime.turn_finished_normally.load(Ordering::SeqCst)
    }

    fn supports_midturn_delivery(&self) -> bool {
        self.backend.capabilities().supports_midturn_delivery
    }

    fn prompt_media_caps(&self) -> PromptMediaCaps {
        let blocks = self.backend.capabilities().prompt_blocks;
        PromptMediaCaps {
            image: blocks.image,
            audio: blocks.audio,
        }
    }

    async fn send_message(&self, data: SendMessageData) -> Result<(), AgentSendError> {
        // `B11` + `🔴 #9`: acquire the idle-admission send lease FIRST so any
        // concurrent `kill_if_still_idle` / team idle reaper is guaranteed to
        // either see `active_sends > 0` (and abort idle stop) or have already
        // claimed stop (causing `enter_send()` to return `None` for clean retry).
        // Drop the reap guard after the send gate, including on dispatch errors.
        let _reap_work = self.runtime.begin_idle_reap_work();
        let send_guard = self.runtime.idle_gate.enter_send();
        // A stale reference can outlive teardown of an already detached session.
        if let Some(error) = self.idle_detached_send_error() {
            return Err(error);
        }
        let Some(_send_guard) = send_guard else {
            return Err(AgentSendError::from_agent_error(AgentError::timeout(
                "Agent session was recycled right before send; retrying on fresh runtime",
            )));
        };
        self.runtime.touch();
        if self.runtime.revoked.load(Ordering::SeqCst) || self.anchor_guard.is_revoked() || self.backend.is_terminated()
        {
            return Err(AgentSendError::from_agent_error(AgentError::timeout(
                "Agent session was recycled right before send; retrying on fresh runtime",
            )));
        }
        if self
            .clear_dead_resume_anchor_if_proven()
            .await
            .map_err(AgentSendError::from_agent_error)?
        {
            return Err(AgentSendError::from_agent_error(AgentError::not_found(
                "Session not found: the backend rejected the persisted resume anchor",
            )));
        }
        if let Some(error) = self.identity_reap_send_error() {
            return Err(error);
        }
        // A folded ACP Send is a steer in the same turn, not a new ledger.
        if self.runtime.status() != Some(ConversationStatus::Running) {
            *self.runtime.activity.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
        }
        self.runtime.turn_finished_normally.store(false, Ordering::SeqCst);
        self.runtime.set_status(ConversationStatus::Running);

        let content = self.build_prompt_blocks(&data).await;
        // DEV (`--dump-prompts`): borrow the final blocks BEFORE they move into
        // Command::Send. No-op / best-effort — never affects the dispatch.
        self.dump_session_cli_final_input(&content, Some(data.msg_id.as_str()));

        let cmd = Command::Send {
            content,
            metadata: CommandMeta {
                command_id: self.next_command_id(),
                cwd: None,
                extra_args: Vec::new(),
                client_msg_id: Some(data.msg_id),
            },
        };
        let my_stream_gen = self.runtime.mint_stream_gen();
        let _ = self.runtime.tx.send(AgentStreamEvent::Start(StartEventData {
            session_id: self.runtime.session_id(),
            runtime_stream_gen: my_stream_gen,
        }));

        struct PendingNoTurnRearmGuard<'a> {
            runtime: &'a SessionRuntime,
            rearm_id: u64,
            pre_term_seq: u64,
            committed: bool,
        }
        impl<'a> PendingNoTurnRearmGuard<'a> {
            fn arm(runtime: &'a SessionRuntime, stream_gen: u64) -> Self {
                let (rearm_id, pre_term_seq) = runtime.arm_pending_noturn_rearm(stream_gen);
                Self {
                    runtime,
                    rearm_id,
                    pre_term_seq,
                    committed: false,
                }
            }
            fn commit(&mut self) -> (u64, u64) {
                self.committed = true;
                (self.rearm_id, self.pre_term_seq)
            }
            fn disarm(&mut self) {
                if !self.committed {
                    self.committed = true;
                    self.runtime.disarm_pending_noturn_rearm(self.rearm_id);
                }
            }
        }
        impl Drop for PendingNoTurnRearmGuard<'_> {
            fn drop(&mut self) {
                if !self.committed {
                    self.runtime.disarm_pending_noturn_rearm(self.rearm_id);
                }
            }
        }

        let mut noturn_rearm_guard =
            if self.backend.can_fold_send_into_active_turn() && self.backend.has_active_turn().await {
                Some(PendingNoTurnRearmGuard::arm(&self.runtime, my_stream_gen))
            } else {
                None
            };
        let disarm_noturn_guard = |guard: &mut Option<PendingNoTurnRearmGuard<'_>>| {
            if let Some(g) = guard.as_mut() {
                g.disarm();
            }
        };
        // Attachment preparation and backend admission checks can yield.
        if let Some(error) = self
            .idle_detached_send_error()
            .or_else(|| self.identity_reap_send_error())
        {
            disarm_noturn_guard(&mut noturn_rearm_guard);
            if !self.backend.has_active_turn().await && self.runtime.current_stream_gen() == my_stream_gen {
                self.runtime.set_status(ConversationStatus::Finished);
            }
            return Err(error);
        }
        match self.backend.dispatch(cmd).await {
            Ok(receipt) => {
                if receipt.accepted && receipt.admission == aionui_session::Admission::Started && receipt.turn_gen > 0 {
                    self.runtime.bind_turn_stream_gen(receipt.turn_gen, my_stream_gen);
                }
                if receipt.accepted && receipt.admission == aionui_session::Admission::NoTurn {
                    if receipt.turn_gen > 0 {
                        self.runtime.bind_turn_stream_gen(receipt.turn_gen, my_stream_gen);
                    }
                    if let Some(guard) = noturn_rearm_guard.as_mut() {
                        let (rearm_id, pre_term_seq) = guard.commit();
                        let reemit = self
                            .runtime
                            .last_terminal
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                            .and_then(|(seq, ev)| {
                                let stream_gen = match ev {
                                    AgentStreamEvent::Finish(d) => d.runtime_stream_gen,
                                    AgentStreamEvent::Error(d) => d.runtime_stream_gen,
                                    _ => 0,
                                };
                                (*seq > pre_term_seq && stream_gen > 0 && stream_gen < my_stream_gen)
                                    .then(|| ev.clone())
                            });
                        if let Some(mut restamped) = reemit {
                            SessionRuntime::stamp_event_stream_gen(&mut restamped, my_stream_gen);
                            self.runtime.send_terminal(restamped);
                        }
                        tracing::info!(
                            conversation_id = %self.conversation_id,
                            turn_gen = receipt.turn_gen,
                            stream_gen = my_stream_gen,
                            rearm_id,
                            pre_term_seq,
                            "session send_message: folded into active turn_gen (NoTurn); committed pre-dispatch terminal guard"
                        );
                    }
                } else {
                    disarm_noturn_guard(&mut noturn_rearm_guard);
                }
                Ok(())
            }
            Err(BackendError::SessionNotFound(detail)) => {
                disarm_noturn_guard(&mut noturn_rearm_guard);
                if self.runtime.current_stream_gen() == my_stream_gen {
                    self.runtime.set_status(ConversationStatus::Finished);
                }
                self.clear_proven_resume_anchor()
                    .await
                    .map_err(AgentSendError::from_agent_error)?;
                Err(AgentSendError::from_agent_error(AgentError::not_found(format!(
                    "Session not found: {detail}"
                ))))
            }
            Err(BackendError::HandshakeTimeout(detail)) => {
                disarm_noturn_guard(&mut noturn_rearm_guard);
                if self.runtime.current_stream_gen() == my_stream_gen {
                    self.runtime.set_status(ConversationStatus::Finished);
                }
                let err = if crate::protocol::send_error::is_startup_handshake_timeout_detail(&detail) {
                    crate::protocol::send_error::agent_handshake_timeout("send", detail)
                } else {
                    AgentError::timeout(detail)
                };
                Err(AgentSendError::from_agent_error(err))
            }
            Err(BackendError::ModelRejected(detail)) => {
                disarm_noturn_guard(&mut noturn_rearm_guard);
                if self.runtime.current_stream_gen() == my_stream_gen {
                    self.runtime.set_status(ConversationStatus::Finished);
                }
                Err(AgentSendError::model_rejected(detail))
            }
            Err(BackendError::UpstreamUnavailable {
                message,
                inner_attempts,
            }) => {
                disarm_noturn_guard(&mut noturn_rearm_guard);
                if self.runtime.current_stream_gen() == my_stream_gen {
                    self.runtime.set_status(ConversationStatus::Finished);
                }
                Err(AgentSendError::antigravity_503(message, inner_attempts))
            }
            Err(BackendError::SetupRejected(detail))
                if detail.starts_with("Invalid parameters: the selected model changed.") =>
            {
                disarm_noturn_guard(&mut noturn_rearm_guard);
                if self.runtime.current_stream_gen() == my_stream_gen {
                    self.runtime.set_status(ConversationStatus::Finished);
                }
                Err(AgentSendError::from_agent_error(AgentError::bad_request(detail)))
            }
            Err(e) => {
                disarm_noturn_guard(&mut noturn_rearm_guard);
                if self.runtime.current_stream_gen() == my_stream_gen {
                    self.runtime.set_status(ConversationStatus::Finished);
                }
                Err(AgentSendError::from_agent_error(AgentError::bad_gateway(e.to_string())))
            }
        }
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        self.runtime.touch();
        self.backend
            .dispatch(Command::Cancel {
                target: aionui_session::CancelTarget::Turn,
            })
            .await
            .map_err(|e| AgentError::internal(e.to_string()))?;
        if self.runtime.status() == Some(ConversationStatus::Running)
            && !self.backend.has_active_turn().await
            && self.runtime.status() == Some(ConversationStatus::Running)
        {
            tracing::info!(
                conversation_id = %self.conversation_id,
                "session cancel: backend has no active turn; converging orphaned running turn immediately"
            );
            let _reap_work = self.runtime.begin_idle_reap_work();
            self.runtime.emit_finish_once();
        }
        Ok(())
    }

    fn kill(&self, reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.runtime.idle_gate.revoke();
        self.runtime.revoked.store(true, Ordering::SeqCst);
        self.runtime.turn_settled_notify.notify_waiters();
        self.anchor_guard.mark_revoked_sync();
        if reason == Some(AgentKillReason::TurnStalled) {
            self.runtime.emit_error_once();
        } else if self.should_converge_turn_on_kill(reason) {
            self.runtime.emit_finish_once();
        }
        self.runtime.notify_reap_if_idle();
        tracing::info!(
            conversation_id = %self.conversation_id,
            ?reason,
            "session kill: delegated explicit backend termination"
        );
        let backend = self.backend.clone();
        let pump_shutdown_tx = self.pump_shutdown_tx.clone();
        let pump_handle = self.pump_handle.clone();
        let anchor_guard = self.anchor_guard.clone();
        tokio::spawn(async move {
            backend.terminate().await;
            let _ = pump_shutdown_tx.send(true);
            if let Some(handle) = pump_handle.lock().await.take() {
                let _ = handle.await;
            }
            anchor_guard.drain_and_revoke().await;
        });
        Ok(())
    }
}

impl SessionAgentTask {
    fn should_converge_turn_on_kill(&self, reason: Option<AgentKillReason>) -> bool {
        matches!(
            reason,
            Some(
                AgentKillReason::UserCancelTimeout
                    | AgentKillReason::RuntimeRestart
                    | AgentKillReason::TeamContextReset
                    | AgentKillReason::ConversationContextReset
            )
        ) || matches!(
            self.runtime.status.lock().ok().and_then(|g| *g),
            Some(ConversationStatus::Running)
        )
    }

    /// Awaitable force-kill (aligns with `AcpAgentManager::kill_and_wait`):
    /// converges any active turn / reset gate synchronously FIRST, then returns a
    /// future that awaits BOTH the backend's explicit process + JobObject teardown
    /// AND the event pump's in-flight DB persistence drain (`🔴 #11` / `B13`) across ALL
    /// `AgentKillReason`s and shutdown `None` (closed-loop R6 / 23 `P-2`).
    pub fn kill_and_wait(
        &self,
        reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let checked = self.kill_and_wait_checked(reason);
        Box::pin(async move {
            let _ = checked.await;
        })
    }

    /// Checked variant (`B07`): propagates teardown errors when the underlying
    /// OS process / JobObject termination could not be confirmed, retaining the
    /// backend's process handle for subsequent retry while blocking `G2` creation.
    pub fn kill_and_wait_checked(
        &self,
        reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>> {
        self.runtime.idle_gate.revoke();
        self.runtime.revoked.store(true, Ordering::SeqCst);
        self.runtime.turn_settled_notify.notify_waiters();
        self.anchor_guard.mark_revoked_sync();
        if reason == Some(AgentKillReason::TurnStalled) {
            self.runtime.emit_error_once();
        } else if self.should_converge_turn_on_kill(reason) {
            self.runtime.emit_finish_once(); // clean converge FIRST (sync)
        }
        self.runtime.notify_reap_if_idle();
        tracing::info!(
            conversation_id = %self.conversation_id,
            ?reason,
            "session kill_and_wait_checked: awaiting explicit backend termination and pump drain"
        );
        let backend = self.backend.clone();
        let pump_shutdown_tx = self.pump_shutdown_tx.clone();
        let pump_handle = self.pump_handle.clone();
        let anchor_guard = self.anchor_guard.clone();
        Box::pin(async move {
            let term_res = backend.terminate_checked().await.map_err(|e| e.to_string());
            if term_res.is_ok() {
                let _ = pump_shutdown_tx.send(true);
                if let Some(handle) = pump_handle.lock().await.take() {
                    let _ = handle.await;
                }
                anchor_guard.drain_and_revoke().await;
            }
            term_res
        })
    }
}

/// Open a claude/codex `SessionBackend` via the clean-slate connection and wrap it
/// as an `AgentInstance::Session`. Called from the ACP factory when the resolved
/// backend is claude/codex and a spawner is available. `backend_label` is the
/// authoritative vendor ("claude"/"codex"); other labels return `None` so the caller
/// falls back to the ACP manager path.
/// Everything the caller (`factory::acp::build`) already resolved and that the
/// session assembly needs. Bundled so `build_session_instance` is the SINGLE
/// place that maps an ACP build request → the clean-slate `SessionSpec`/
/// `SessionConfig`, mirroring clean-slate's `build_runtime` (spec_and_config +
/// resolve_session_init + the per-backend spawn_env/sandbox/approval seams). Every
/// field here has a 1:1 counterpart in that path.
pub struct SessionBuildInputs<'a> {
    pub dynamic_mcp_server: Option<aionui_session::DynamicMcpServer>,
    /// The conversation this session belongs to (the clean-slate `session_id`).
    pub conversation_id: String,
    /// Owner Core user. Scopes every acp_session persistence write, the MCP
    /// server resolution, and the catalog writeback (multi-account boundary).
    pub user_id: String,
    /// The resolved workspace path (`SessionConfig.cwd`).
    pub workspace: String,
    /// The conversation's persisted build `extra` (mode/model/mcp/preset/skills).
    pub config: &'a AcpBuildExtra,
    /// The resolved catalog row. Used to normalize the persisted/requested mode
    /// alias (`yolo`/`yoloNoSandbox` → the row's `yolo_id`; codex `default`/`autoEdit`
    /// → `auto`) into the backend-native mode id, exactly as the ACP path does via
    /// `initial_mode_from_params`. Without this a conversation persisted with a
    /// generic alias resumes by handing the raw alias to the backend (claude rejects
    /// an unknown permission-mode id; codex gets a non-native mode → wrong policy).
    pub metadata: &'a aionui_api_types::AgentMetadata,
    /// This conversation's resolved skill delivery: the already-substituted
    /// launch flags for an `argv` vendor, the skills root for a `protocol` one,
    /// and the real skill source dirs. Resolved by the factory so this function
    /// stays free of skill-resolution I/O.
    pub skill_delivery: crate::factory::ResolvedSkillDelivery,
    /// The persisted runtime snapshot, when present. Its `current_mode_id` /
    /// `current_model_id` are the interactive-switch-persisted selections and take
    /// precedence over the create-time `config` values — the same precedence
    /// clean-slate's `spec_and_config` applies (`current_mode_id` ⟶ `session_mode`).
    pub session_snapshot: Option<&'a PersistedSessionState>,
    /// The CLI-assigned backend session id anchor. `Some` ⇒ `SessionSpec::Resume`
    /// (the same signal clean-slate's `spec_and_config` uses); `None` ⇒ `Fresh`.
    pub backend_session_id: Option<String>,
    pub anchor_ticket: Option<AcpAnchorTicket>,
    /// User-configured MCP server repository (feature ELECTRON-1JG). `None` on
    /// paths that never inject MCP (tests) ⇒ no injection.
    pub mcp_server_repo: Option<&'a Arc<dyn IMcpServerRepository>>,
    /// The conversation runtime context env (`AIONUI_USER_ID` /
    /// `AIONUI_CONVERSATION_ID` / `AIONUI_HELPER_BIN` / `AIONUI_BASE_URL` /
    /// `AIONUI_RUNTIME_TOKEN`, filled by `apply_conversation_runtime_context`).
    /// The legacy ACP path injects these into every agent spawn via
    /// `apply_acp_launch_policy`; the direct-CLI path forwards them through
    /// `SessionConfig.spawn_env` so team/helper tooling inside the agent process
    /// keeps working. Empty ⇒ nothing injected.
    pub runtime_env: &'a [(String, String)],
    /// Broadcaster forwarded to the MCP resolver for runtime-resolution reporting
    /// parity with the legacy ACP path.
    pub broadcaster: Arc<dyn EventBroadcaster>,
    /// The resolved catalog row id + the registry's catalog sender, used to write
    /// the backend's discovered modes/models/commands back into `agent_metadata`
    /// (GAP #7 / G5) so the `/api/agents` picker stays fresh. `None` on paths that
    /// have no catalog row to refresh.
    pub catalog_writeback: Option<(String, crate::registry::CatalogSender)>,
    /// The `acp_session` persistence sink. The event pump writes the resume anchor
    /// (`BackendBound` → `session_id`) + observed mode/model (`ConfigChanged`) here —
    /// the writes the legacy ACP path performed via `AcpSessionSyncService`, which
    /// this direct-CLI path bypasses. `None` (tests) = no persistence.
    pub acp_session_repo: Option<Arc<dyn IAcpSessionRepository>>,
    /// DEV (`--dump-prompts`): the already-resolved `<data_dir>/prompt-dumps`
    /// dir, or `None` when off. `build_session_instance` uses it for the
    /// spawn-time `session-cli-config` dump AND threads it (with the vendor
    /// label) into the `SessionAgentTask` for the send-time dump.
    pub prompt_dump_dir: Option<std::path::PathBuf>,
    /// Antigravity only: the prepared `.agents/hooks.json` body, so a session
    /// switched out of full auto can restore its approval gate.
    pub permission_hook_body: Option<String>,
    /// Antigravity legacy direct-CLI only: ownership-scoped `.agents/hooks.json`
    /// registration handle (`R7`).
    pub antigravity_hook: Option<aionui_api_types::AntigravityHookRegistration>,
}

/// The mode a session actually starts on.
///
/// The persisted snapshot wins over the create-time seed: it is where a runtime
/// switch lands (`save_acp_runtime_mode`) and where a scheduled run records the
/// full-auto mode it resolved. Reading only `config.session_mode` would see the
/// value the conversation was created with and miss both.
///
/// Aliases are normalized to the backend-native id here, so callers compare
/// against catalog values rather than whatever spelling reached the API.
/// The reasoning effort a session should open with: what `set_config_option`
/// persisted, else the create-time seed.
///
/// Mirrors the `mode`/`model` precedence — snapshot over seed — and is a free
/// function so the precedence is testable without standing up a backend.
///
/// NOT claude-scoped. It was, on the grounds that "codex effort rides
/// collaborationMode via SetMode"; measured false — codex accepts
/// `SetConfigOption{effort|reasoning_effort|thought_level}` and writes
/// `thread/settings/update {"effort":…}`. The gate meant a codex conversation
/// persisted its effort and lost it on every rebuild.
fn is_effort_option(key: &str) -> bool {
    matches!(key, "effort" | "thought_level" | "reasoning_effort")
}

pub(crate) fn resolved_effort(
    config: &aionui_api_types::AcpBuildExtra,
    session_snapshot: Option<&PersistedSessionState>,
) -> Option<String> {
    session_snapshot
        .and_then(|snapshot| {
            [EFFORT_CONFIG_KEY, "thought_level", "reasoning_effort"]
                .into_iter()
                .find_map(|key| {
                    snapshot
                        .config_selections
                        .get(&crate::shared_kernel::ConfigKey::new(key))
                        .map(|value| value.as_str())
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
        })
        .or_else(|| config.thought_level.clone())
        .filter(|value| !value.is_empty())
}

/// The persisted session-cumulative cost (USD) that seeds the claude backend's
/// cost ledger (`SessionConfig.initial_cost_usd`) on a rebuild. USD only:
/// claude's own `total_cost_usd` counter is USD, and silently adding a
/// foreign-currency figure to it would corrupt both.
pub(crate) fn initial_cost_usd_from_snapshot(session_snapshot: Option<&PersistedSessionState>) -> Option<f64> {
    let cost = session_snapshot?.context_usage.as_ref()?.cost.as_ref()?;
    (cost.currency.eq_ignore_ascii_case("usd") && cost.amount > 0.0).then_some(cost.amount)
}

pub(crate) fn resolved_session_mode(
    config: &AcpBuildExtra,
    session_snapshot: Option<&PersistedSessionState>,
    metadata: &aionui_api_types::AgentMetadata,
) -> Option<String> {
    session_snapshot
        .and_then(|s| s.current_mode_id.as_ref().map(|m| m.as_str().to_owned()))
        .or_else(|| config.session_mode.clone())
        .map(|m| crate::manager::acp::mode_normalize::normalize_requested_mode(metadata, &m))
        .filter(|s| !s.is_empty())
}

/// The pure spec + mode/model mapping — the sibling of clean-slate's
/// `spec_and_config`. Extracted from `build_session_instance` so it is unit-testable
/// without spawning a backend.
///
/// - Resume when the row carries a `backend_session_id` anchor, else Fresh (both key
///   on the conversation id).
/// - `mode`: the interactive-switch-persisted `snapshot.current_mode_id` wins over the
///   create-time `config.session_mode`; empty-filtered; NO default minted (each backend
///   safe-defaults).
/// - `model`: symmetric — `snapshot.current_model_id` wins over `config.current_model_id`.
///   A BARE runtime model id (never the JSON `ProviderWithModel` blob — clean-slate #7).
fn session_spec(
    conversation_id: &str,
    backend_session_id: Option<String>,
    config: &AcpBuildExtra,
) -> aionui_session::SessionSpec {
    use aionui_session::SessionSpec;
    match &backend_session_id {
        // A bound session ALWAYS resumes — even on a forked conversation
        // (its fork completed; the spec is now pure lineage data).
        Some(_) => SessionSpec::Resume {
            session_id: conversation_id.to_owned(),
            backend_session_id,
        },
        // Unbound + fork spec = the fork has not materialized yet → open in
        // Fork mode against the parent's snapshotted sid. This also makes a
        // post-fork dead-anchor self-heal (clear_session_id) RE-FORK back to
        // the fork point instead of silently opening Fresh — strictly better
        // than the plain conversation's lost-anchor behavior.
        None => match &config.fork {
            Some(fork) => SessionSpec::Fork {
                session_id: conversation_id.to_owned(),
                parent_backend_session_id: fork.parent_session_id.clone(),
                at_turn_id: fork.last_turn_id.clone(),
            },
            None => SessionSpec::Fresh {
                session_id: conversation_id.to_owned(),
            },
        },
    }
}

fn spec_mode_model(
    conversation_id: &str,
    backend_session_id: Option<String>,
    config: &AcpBuildExtra,
    session_snapshot: Option<&PersistedSessionState>,
    metadata: &aionui_api_types::AgentMetadata,
) -> (aionui_session::SessionSpec, Option<String>, Option<String>) {
    let spec = session_spec(conversation_id, backend_session_id, config);
    // Normalize the resolved mode alias into the backend-native id — the SAME
    // transform the ACP path applies in `initial_mode_from_params`. AionUi persists
    // generic aliases (`yolo`/`yoloNoSandbox`; codex `default`/`autoEdit`); handing
    // those raw to the backend on resume rejects (claude unknown permission-mode) or
    // mis-policies (codex non-native mode). `normalize_requested_mode` maps them via
    // the catalog row's `yolo_id` / backend label; a mode without an alias passes
    // through unchanged. Runs BEFORE the codex sandbox/approval derivation downstream
    // (which matches both the alias and the native id, so ordering is safe).
    let mode = resolved_session_mode(config, session_snapshot, metadata);
    // Same drop-if-not-in-catalog discipline the mode path applies: a persisted
    // selection outlives the catalog it came from, and no backend validates a model id
    // at spawn — claude in particular ACCEPTS a bogus id and only fails once the user
    // sends a message (LIVE-PROBED 2.1.231: both `--model <bogus>` and
    // `set_model{<bogus>}` echo the id into `system.init.model`, then the turn dies with
    // `result{is_error:true}`). Dropping it here turns that into a silent fall back to
    // the agent's default, which is the difference between "my old pick quietly stopped
    // applying" and "every message errors".
    let model = clear_stale_model(
        metadata,
        session_snapshot
            .and_then(|s| s.current_model_id.as_ref().map(|m| m.as_str().to_owned()))
            .or_else(|| config.current_model_id.clone())
            .filter(|s| !s.is_empty()),
        conversation_id,
    );
    (spec, mode, model)
}

/// Drop a model selection the agent's advertised catalog does not contain.
///
/// Pass-through when the catalog is absent or empty — that is the first-ever open of an
/// agent (nothing handshaked yet), NOT evidence that the selection is invalid. Only a
/// non-empty catalog that lacks the id is proof, and the id can legitimately go stale:
/// the concrete rows depend on the user's `ANTHROPIC_DEFAULT_*` / provider env and on
/// the CLI version, so an id stored months ago may simply no longer exist.
fn clear_stale_model(
    metadata: &aionui_api_types::AgentMetadata,
    model: Option<String>,
    conversation_id: &str,
) -> Option<String> {
    use crate::manager::acp::config_option_catalog::extract_models_from_value;
    let model = model?;
    let Some(catalog) = metadata
        .handshake
        .available_models
        .as_ref()
        .and_then(extract_models_from_value)
    else {
        return Some(model);
    };
    if catalog.available_models.is_empty() || catalog.available_models.iter().any(|entry| entry.model_id == model) {
        return Some(model);
    }
    tracing::warn!(
        conversation_id,
        agent_id = %metadata.id,
        requested_model = %model,
        "persisted model selection is absent from the agent's catalog — falling back to \
         the agent default for this session"
    );
    None
}

/// Build a claude/codex `SessionAgentTask` (the session-model port's `IAgentTask`)
/// from a resolved ACP build request, or `Ok(None)` for a non-session backend.
///
/// This is the faithful port of clean-slate `build_runtime`'s per-conversation
/// assembly (`crates/aionui-app/src/session_runtime/mod.rs`): it resolves the
/// resume spec, the mode/model precedence, the MCP + preset + skills init surface,
/// the claude cc-switch provider env, and the codex sandbox/approval policy — so a
/// Ticket 19/20/21 pure assembly helper for Antigravity:
/// 1. Preserves explicit model selections for both transports. A bare runtime
///    observation never overrides the conversation's configured seed.
/// 2. Filters the reserved `aionui-team` name from user/persisted MCP snapshots;
///    trusted Team MCP injection is owned exclusively by the runtime seat provider.
///
/// Resolve the effective Antigravity explicit model across both `agy acp` and
/// direct CLI transports:
/// 1. `config_selections["model"]` (explicit runtime switch on `v2.2.3+`)
/// 2. `config.legacy_snapshot_model_id` (`conversation_assistant_snapshots.resolved_model_id`
///    populated ONLY for standalone non-team conversations so `v2.2.2` / `15A`
///    mid-conversation switches survive upgrade without letting stale snapshots
///    override team member slots)
/// 3. `config.current_model_id` (`conversations.extra.current_model_id` seed)
pub fn resolve_antigravity_model_selection(
    config: &AcpBuildExtra,
    session_snapshot: Option<&PersistedSessionState>,
) -> Option<String> {
    session_snapshot
        .and_then(|state| {
            state
                .config_selections
                .get(&crate::shared_kernel::ConfigKey::new("model"))
        })
        .and_then(|value| ModelSelectionKind::explicit(Some(value.as_str())))
        .or_else(|| ModelSelectionKind::explicit(config.legacy_snapshot_model_id.as_deref()))
        .or_else(|| ModelSelectionKind::explicit(config.current_model_id.as_deref()))
        .map(str::to_owned)
}
fn resolve_antigravity_model_and_mcp_specs(
    config: &AcpBuildExtra,
    session_snapshot: Option<&PersistedSessionState>,
    mut repo_servers: Vec<aionui_api_types::SessionMcpServer>,
) -> (Option<String>, Vec<aionui_session::McpServerSpec>) {
    let model = resolve_antigravity_model_selection(config, session_snapshot);
    repo_servers.retain(|server| server.name != TEAM_MCP_SERVER_NAME);
    repo_servers.extend(
        config
            .session_mcp_servers
            .iter()
            .filter(|server| server.name != TEAM_MCP_SERVER_NAME)
            .cloned(),
    );
    let mcp_servers = repo_servers.iter().map(session_server_to_spec).collect();
    (model, mcp_servers)
}
///
/// Deliberately SEPARATE from [`build_session_instance`]: that function carries
/// claude/codex-private assembly — cc-switch provider env, the codex
/// sandbox/approval derivation, persisted-effort replay, and a binary
/// `if claude { "claude" } else { "codex" }` label that would silently
/// mislabel any third backend. Antigravity needs none of it, so it shares this
/// module's helpers (`spec_mode_model`, the MCP fold, `assemble_spawn_env`,
/// `spawn_catalog_writeback`) without entering that path.
pub async fn build_antigravity_instance(
    inputs: SessionBuildInputs<'_>,
    spawner: Arc<dyn aionui_process::Spawner>,
) -> Result<crate::agent_task::AgentInstance, AgentError> {
    build_antigravity_instance_with_transport(inputs, spawner, false, false).await
}

/// Build an Antigravity (`agy` CLI) `SessionAgentTask` using either the native
/// persistent `agy acp` stdio server (`use_acp = true`, `agy >= 1.5.1`) or the
/// legacy direct-CLI `AntigravityConnection` fallback (`use_acp = false`).
pub async fn build_antigravity_instance_with_transport(
    inputs: SessionBuildInputs<'_>,
    spawner: Arc<dyn aionui_process::Spawner>,
    use_acp: bool,
    full_auto: bool,
) -> Result<crate::agent_task::AgentInstance, AgentError> {
    use aionui_session::{AntigravityConnection, BackendConnection, SessionConfig, SessionInit};

    let SessionBuildInputs {
        dynamic_mcp_server,
        conversation_id,
        user_id,
        workspace,
        config,
        metadata,
        skill_delivery,
        session_snapshot,
        backend_session_id,
        anchor_ticket,
        mcp_server_repo,
        runtime_env,
        broadcaster,
        catalog_writeback,
        acp_session_repo,
        // agy has no prompt-dump lane yet (the dev dump is keyed by a
        // claude/codex label); skip it rather than mislabel the dump.
        prompt_dump_dir: _,
        permission_hook_body,
        antigravity_hook,
    } = inputs;

    let spec = session_spec(&conversation_id, backend_session_id, config);
    let mode = resolved_session_mode(config, session_snapshot, metadata);
    let persisted_effort = resolved_effort(config, session_snapshot);
    let is_post_reset_reattach = matches!(spec, aionui_session::SessionSpec::Fresh { .. })
        && anchor_ticket.as_ref().is_some_and(|ticket| ticket.request_id.is_some());
    if !use_acp
        && is_post_reset_reattach
        && session_snapshot.is_some_and(|snapshot| {
            has_legacy_unsupported_config(
                snapshot
                    .config_selections
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
        })
    {
        return Err(AgentError::bad_request(
            aionui_api_types::ContextResetDiagnostic::LegacyFallbackUnsupportedConfig.as_str(),
        ));
    }

    let repo_servers = match mcp_server_repo {
        Some(repo) => {
            crate::mcp_resolve::resolve_session_mcp_servers(
                repo.as_ref(),
                &user_id,
                config.mcp_server_ids.as_deref(),
                &conversation_id,
                broadcaster.clone(),
            )
            .await
        }
        None => Vec::new(),
    };
    let (model, mcp_servers) = resolve_antigravity_model_and_mcp_specs(config, session_snapshot, repo_servers);

    let init = SessionInit {
        mcp_servers,
        skills: config.skills.clone(),
        // The COMPOSED block (preset context + skills index + dual-channel
        // instructions), not the raw preset context: agy has no prompt pipeline,
        // so this is its only injection channel. Falls back to the raw context so
        // a layer-1 agy (should one ever exist) still gets its assistant rules.
        preset_context: skill_delivery
            .injected_prefix
            .clone()
            .or_else(|| config.preset_context.clone()),
        // agy is a layer-2 vendor, so no protocol root. The skill dirs still
        // travel: agy needs name+path to build its slash-command list, which it
        // used to get by scanning the workspace.
        skill_view_skills_dir: None,
        skill_dirs: skill_delivery.skill_dirs.clone(),
        session_snapshot: None,
        resume: matches!(spec, aionui_session::SessionSpec::Resume { .. }),
    };

    let cli_program = resolve_session_cli_program("agy", metadata);
    let mut session_config = SessionConfig {
        dynamic_mcp_server: dynamic_mcp_server.filter(|_| use_acp).map(|provider| {
            aionui_session::DynamicMcpServer::new(move || {
                let legacy = std::env::var(aionui_session::ENV_ANTIGRAVITY_LEGACY_CLI).ok();
                if aionui_session::antigravity_team_mcp_enabled()
                    && !aionui_session::antigravity_legacy_override_enabled(legacy.as_deref())
                {
                    provider.resolve()
                } else {
                    None
                }
            })
        }),
        cwd: Some(workspace.clone()),
        model,
        mode,
        // Closed-loop R10: pass persisted `thought_level` directly on `SessionConfig`
        // so `AcpSessionBackend`'s `calibration_gate` calibrates mode, model, AND
        // effort before the first `session/prompt` (both on open and idle-wake).
        effort: persisted_effort,
        init,
        permission_hook_body,
        antigravity_hook,
        cli_program: cli_program.clone(),
        // agy is layer 2, so this carries only the allow-list entries (one
        // `--add-dir` per enabled skill) and never a plugin flag.
        extra_args: skill_delivery.plan.extra_args.clone(),
        ..Default::default()
    };
    session_config.spawn_env = assemble_spawn_env(&metadata.env, runtime_env);
    aionui_session::prepare_antigravity_spawn_env(&mut session_config.spawn_env, session_config.cwd.as_deref());

    let connection: Box<dyn BackendConnection> = if use_acp {
        Box::new(aionui_session::antigravity_acp_connection(
            spawner,
            cli_program,
            Some(&workspace),
            full_auto,
        ))
    } else {
        Box::new(AntigravityConnection::new(spawner))
    };

    let requires_first_turn = !use_acp && matches!(spec, aionui_session::SessionSpec::Fresh { .. });
    let anchor_origin = SessionAnchorOrigin::captured(&spec, anchor_ticket, requires_first_turn);
    let anchor = PreparedAnchor::new(&conversation_id, anchor_origin.clone());
    // Sample before opening the backend so a switch during startup cannot
    // overwrite the identity of the process being opened.
    let probe: AntigravityIdentityProbe = Arc::new(probe_antigravity_identity_fingerprint);
    let identity_at_birth = (probe(), probe);
    let backend = connection
        .open_session(spec, session_config)
        .await
        .map_err(|e| match e {
            aionui_session::BackendError::WorkspaceUnavailable(path) => {
                AgentError::workspace_path_runtime_unavailable(path)
            }
            aionui_session::BackendError::SessionNotFound(detail) => match anchor_origin.resume_session_id() {
                Some(sid) => crate::AcpError::SessionNotFound {
                    session_id: sid.to_owned(),
                }
                .into(),
                _ => AgentError::not_found(format!("Session not found: {detail}")),
            },
            aionui_session::BackendError::HandshakeTimeout(detail) => {
                crate::protocol::send_error::agent_handshake_timeout("open antigravity session", detail)
            }
            aionui_session::BackendError::ModelRejected(detail) => AgentError::model_not_found(detail),
            BackendError::UpstreamUnavailable {
                message,
                inner_attempts,
            } => AgentError::AntigravityUnavailable {
                message,
                inner_attempts,
            },
            e => AgentError::bad_gateway(format!("open antigravity session: {e}")),
        })?;

    if use_acp {
        restore_acp_config_options(backend.as_ref(), session_snapshot).await?;
    }

    if let Some((agent_id, catalog_tx)) = catalog_writeback {
        spawn_catalog_writeback_for_conversation(
            agent_id,
            user_id.clone(),
            Some(conversation_id.clone()),
            backend.clone(),
            catalog_tx,
        );
    }

    let task = SessionAgentTask::build_with_anchor_and_provider(
        AgentType::Antigravity,
        Some("antigravity"),
        conversation_id,
        user_id,
        workspace,
        backend,
        acp_session_repo,
        CatalogPreload::from_handshake(&metadata.handshake),
        None,
        Some(broadcaster),
        anchor,
        Some(identity_at_birth),
    );
    Ok(crate::agent_task::AgentInstance::Session(task))
}

pub fn has_legacy_unsupported_config<'a>(choices: impl IntoIterator<Item = (&'a str, &'a str)>) -> bool {
    choices
        .into_iter()
        .any(|(key, value)| !matches!(key, "model" | "mode") && !value.trim().is_empty())
}

async fn restore_acp_config_options(
    backend: &dyn SessionBackend,
    snapshot: Option<&PersistedSessionState>,
) -> Result<(), AgentError> {
    let Some(snapshot) = snapshot else {
        return Ok(());
    };
    let mut options: Vec<_> = snapshot
        .config_selections
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "model" | "mode") && !is_effort_option(key.as_str()))
        .collect();
    options.sort_unstable_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));
    for (key, value) in options {
        let result = backend
            .dispatch(Command::SetConfigOption {
                option_id: key.as_str().to_owned(),
                value: value.as_str().to_owned(),
            })
            .await;
        if !matches!(result, Ok(receipt) if receipt.accepted) {
            backend.terminate().await;
            tracing::warn!(
                option_id = key.as_str(),
                "Could not restore a confirmed ACP configuration option"
            );
            return Err(AgentError::bad_gateway(
                "Could not restore a confirmed ACP configuration option",
            ));
        }
    }
    Ok(())
}

/// claude/codex session started through the ACP factory is byte-equivalent to one
/// started through the clean-slate registry.
pub async fn build_session_instance(
    backend_label: &str,
    inputs: SessionBuildInputs<'_>,
    spawner: Arc<dyn aionui_process::Spawner>,
) -> Result<Option<crate::agent_task::AgentInstance>, AgentError> {
    use aionui_session::{
        BackendConnection, ClaudeConnection, CodexConnection, McpServerSpec, SessionConfig, SessionInit, SessionSpec,
    };

    let connection: Box<dyn BackendConnection> = match backend_label {
        "claude" => Box::new(ClaudeConnection::new(spawner)),
        "codex" => Box::new(CodexConnection::new(spawner)),
        _ => return Ok(None),
    };

    let SessionBuildInputs {
        dynamic_mcp_server,
        conversation_id,
        user_id,
        workspace,
        config,
        metadata,
        skill_delivery,
        session_snapshot,
        backend_session_id,
        anchor_ticket,
        mcp_server_repo,
        runtime_env,
        broadcaster,
        catalog_writeback,
        acp_session_repo,
        prompt_dump_dir,
        // claude/codex gate through CLI flags, not an installed hook file.
        permission_hook_body: _,
        antigravity_hook: _,
    } = inputs;

    // GAP #1/#2 — the pure spec + mode/model mapping (resume anchor → Resume/Fresh,
    // snapshot-wins precedence). Extracted so it is unit-testable in isolation, the
    // exact sibling of clean-slate's `spec_and_config`.
    let (spec, mode, model) = spec_mode_model(&conversation_id, backend_session_id, config, session_snapshot, metadata);

    // GAP #3 — MCP init surface: resolve user-configured servers to the neutral
    // spec (clean-slate resolve_session_init), fold in the inline snapshot, then
    // prepend the team coordination MCP. Same order as the app boundary. The
    // reserved name `aionui-team` is filtered from BOTH sources so the team
    // coordination MCP (prepended last, below) always wins.
    let mut neutral = match mcp_server_repo {
        Some(repo) => {
            crate::mcp_resolve::resolve_session_mcp_servers(
                repo.as_ref(),
                &user_id,
                config.mcp_server_ids.as_deref(),
                &conversation_id,
                broadcaster.clone(),
            )
            .await
        }
        None => Vec::new(),
    };
    neutral.retain(|server| server.name != TEAM_MCP_SERVER_NAME);
    neutral.extend(
        config
            .session_mcp_servers
            .iter()
            .filter(|server| server.name != TEAM_MCP_SERVER_NAME)
            .cloned(),
    );
    let mcp_servers: Vec<McpServerSpec> = neutral
        .iter()
        .filter(|server| server.name != TEAM_MCP_SERVER_NAME)
        .map(session_server_to_spec)
        .collect();

    let init = SessionInit {
        mcp_servers,
        skills: config.skills.clone(),
        preset_context: config.preset_context.clone(),
        // Layer 1. `Some` only for a protocol vendor (codex): the backend has to
        // send the skills root itself. An argv vendor (claude) gets its flags
        // through `extra_args` below instead.
        skill_view_skills_dir: skill_delivery.plan.protocol_skills_root.clone(),
        skill_dirs: skill_delivery.skill_dirs.clone(),
        // acp/codex resume via SessionSpec::Resume; no in-band snapshot needed.
        session_snapshot: None,
        resume: matches!(spec, SessionSpec::Resume { .. }),
    };

    let mut session_config = SessionConfig {
        dynamic_mcp_server,
        cwd: Some(workspace.clone()),
        model,
        mode,
        init,
        // A user-selected launch path wins so the process uses the same binary
        // that the registry health check accepted. Otherwise the packaged app
        // resolves the bundled claude/codex binary and forwards its absolute
        // path. Bundled-missing / dev falls back to a PATH lookup via
        // `resolve_command_path` (NOT the bare name): on Windows, npm installs
        // ship `claude.cmd`/`codex.cmd` shims which `CreateProcess` does not
        // find from a bare name (#299 parity; Rust std runs `.cmd` via
        // `cmd.exe` since the BatBadBut fix). `None` (nothing on PATH either)
        // keeps the bare name so the spawn error stays diagnosable. Detection
        // (cli_probe) stays PATH-only and is unaffected.
        cli_program: resolve_session_cli_program(backend_label, metadata),
        // Layer 1 (argv). `--plugin-dir <view>` plus one `--add-dir <source>` per
        // enabled skill, already substituted by the delivery plan. Empty for a
        // non-argv vendor or an empty snapshot.
        //
        // Deliberately routed through `extra_args` rather than hard-coded in
        // `build_claude_init_args`: that makes claude's layer-1 delivery
        // DATA-driven like every ACP vendor's, so a flag change is a registry
        // row rather than a code change. claude's builder positions its own init
        // flags first and appends these after, with no de-duplication, so the
        // repeated `--add-dir` survives intact (probe-verified).
        extra_args: skill_delivery.plan.extra_args.clone(),
        ..Default::default()
    };

    // Ask claude for PLAINTEXT thinking. Current models resolve the thinking
    // display to `omitted`, which streams signature-only thinking blocks whose
    // text is empty — the reasoning then never reaches the UI at all. `summarized`
    // is the only other value the CLI accepts (verified:
    // @anthropic-ai/claude-agent-sdk 0.3.220 `sdk.d.ts` ThinkingEnabled /
    // ThinkingAdaptive `display?: 'summarized' | 'omitted'`, serialized as
    // `--thinking-display <value>`), and it yields a SUMMARY of the reasoning
    // rather than raw chain-of-thought.
    //
    // Version-gated on the binary we actually resolved above: the flag is hidden
    // (absent from `--help`) and older builds reject it at argument-parse time, so
    // an ungated flag would make every session unspawnable. See `claude_flags`.
    // Cost-ledger seed (claude only): claude's `total_cost_usd` is
    // process-cumulative, so a rebuilt backend (app restart / conversation
    // reopen) must start its ledger from the conversation's persisted
    // cumulative cost — otherwise the "session cost" falls back to the new
    // process's own spend. codex reports no cost; other backends ignore it.
    if backend_label == "claude" {
        session_config.initial_cost_usd = initial_cost_usd_from_snapshot(session_snapshot);
    }

    if backend_label == "claude"
        && let Some(program) = session_config.cli_program.clone()
        && crate::claude_flags::supports_thinking_display(&program).await
    {
        session_config
            .extra_args
            .extend(["--thinking-display".to_string(), "summarized".to_string()]);
        tracing::info!(conv_id = %conversation_id, "claude: requesting summarized thinking display");
    }

    // Spawn env (legacy spawn-surface parity, claude AND codex).
    session_config.spawn_env = assemble_spawn_env(&metadata.env, runtime_env);
    if !session_config.spawn_env.is_empty() {
        let keys: Vec<&str> = session_config.spawn_env.iter().map(|e| e.name.as_str()).collect();
        tracing::info!(conv_id = %conversation_id, ?keys, "session spawn env: agent overrides + runtime context");
    }

    // GAP #5 — claude cc-switch provider env: inject ANTHROPIC_BASE_URL /
    // ANTHROPIC_AUTH_TOKEN (third-party relay creds) into the spawn, mirroring the
    // legacy ACP-claude path. Empty (no cc-switch config) = byte-identical spawn.
    if backend_label == "claude" {
        let provider_env = crate::cc_switch::read_claude_provider_env();
        if !provider_env.is_empty() {
            let keys: Vec<String> = provider_env.keys().cloned().collect();
            session_config.spawn_env.extend(
                provider_env
                    .into_iter()
                    .map(|(name, value)| aionui_common::EnvVar { name, value }),
            );
            tracing::info!(conv_id = %conversation_id, ?keys, "cc-switch: provider env injected into claude spawn");
        }
    }

    // GAP #6 — codex sandbox + approval policy resolved from the requested mode
    // (clean-slate codex_sandbox_for_mode / codex_approval_for_mode). A full-access
    // / yolo mode escalates the sandbox and drops approval prompts; everything else
    // (incl. None) leaves these None so the backend safe-defaults
    // (workspace-write / on-request).
    if backend_label == "codex" {
        if let Some(sandbox) = codex_sandbox_for_mode(session_config.mode.as_deref()) {
            tracing::info!(conv_id = %conversation_id, sandbox, "codex: sandbox policy resolved from requested mode");
            session_config.sandbox_mode = Some(sandbox.to_string());
        }
        if let Some(approval) = codex_approval_for_mode(session_config.mode.as_deref()) {
            tracing::info!(conv_id = %conversation_id, approval, "codex: approval policy resolved from requested mode");
            session_config.approval_policy = Some(approval.to_string());
        }
    }

    // #4 — the persisted reasoning-effort level (claude only). There is no spawn-time
    // effort flag (effort rides a post-open control_request, NOT `--`args like
    // model/mode), so it cannot go into `SessionConfig`; instead we re-apply it AFTER
    // open. Snapshot first (what `set_config_option` persisted under
    // EFFORT_CONFIG_KEY), then the create-time seed — the same precedence
    // `mode` and `model` above already use.
    //
    // NOT claude-scoped. It was, on the grounds that "codex effort rides
    // collaborationMode via SetMode" — measured false: codex accepts
    // `SetConfigOption{effort|reasoning_effort|thought_level}` and writes
    // `thread/settings/update {"effort":"high"}` (codex_conn.rs, and confirmed
    // live through the HTTP config-options endpoint). The gate meant a codex
    // conversation persisted its effort and then silently lost it on every
    // rebuild.
    //
    // The seed leg closes the other half: `extra.thought_level` has been
    // carried from the new-conversation screen all along and nothing ever read
    // it, so an effort chosen before the first turn was dropped.
    let persisted_effort = resolved_effort(config, session_snapshot);

    // DEV (`--dump-prompts`): dump the resolved SessionConfig BEFORE it moves
    // into open_session. Best-effort — a failure only warns, never fails open.
    // Borrows `prompt_dump_dir`; the send-side `SessionPromptDump` consumes it
    // (via `.map`) later, after open_session (which only moves `session_config`).
    if let Some(dir) = prompt_dump_dir.as_ref() {
        let backend_static: &'static str = if backend_label == "claude" { "claude" } else { "codex" };
        let value = build_session_cli_config_dump_value(backend_static, &session_config);
        let input = value.get("input").cloned().unwrap_or(serde_json::Value::Null);
        let resolved_context = value
            .get("resolved_context")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        match crate::dev_prompt_dump::dump_agent_final_input(
            dir,
            crate::dev_prompt_dump::AgentFinalInputDump {
                kind: "session-cli-config",
                backend: backend_static,
                conversation_id: &conversation_id,
                session_id: None,
                msg_id: None,
                turn_id: None,
                input,
                resolved_context,
            },
        ) {
            Ok(path) => tracing::debug!(
                conversation_id = %conversation_id,
                path = %path.display(),
                "DEV session-cli config dump written"
            ),
            Err(error) => tracing::warn!(
                conversation_id = %conversation_id,
                error = %error,
                "DEV session-cli config dump failed"
            ),
        }
    }

    // The Claude adapter publishes the verified ID from system/init on
    // the prompt stream. A caller arranging that first turn cannot wait here.
    let anchor_origin = SessionAnchorOrigin::captured(&spec, anchor_ticket, backend_label == "claude");
    let anchor = PreparedAnchor::new(&conversation_id, anchor_origin.clone());
    let backend = connection
        .open_session(spec, session_config)
        .await
        .map_err(|e| match e {
            // #410 parity: a missing/non-directory workspace keeps its dedicated
            // error class end-to-end (ProcessError::WorkspaceUnavailable →
            // BackendError::WorkspaceUnavailable → here), so the frontend gets
            // WORKSPACE_PATH_RUNTIME_UNAVAILABLE exactly like the legacy spawn
            // path — not an opaque 502.
            aionui_session::BackendError::WorkspaceUnavailable(path) => {
                AgentError::workspace_path_runtime_unavailable(path)
            }
            aionui_session::BackendError::SessionNotFound(detail) => match anchor_origin.resume_session_id() {
                Some(sid) => crate::AcpError::SessionNotFound {
                    session_id: sid.to_owned(),
                }
                .into(),
                _ => AgentError::not_found(format!("Session not found: {detail}")),
            },
            aionui_session::BackendError::HandshakeTimeout(detail) => {
                crate::protocol::send_error::agent_handshake_timeout(
                    format_args!("open {backend_label} session"),
                    detail,
                )
            }
            e => AgentError::bad_gateway(format!("open {backend_label} session: {e}")),
        })?;

    // Re-apply the persisted effort now that the session is open. The backend validates
    // it against the current model's advertised catalog (permissive until the catalog
    // is discovered) and drops it if unsupported — the same clear_invalid_desired_*
    // semantics as the codex model/mode reconcile. Best-effort: a dispatch failure must
    // not fail the open (the session is usable; only the persisted effort is lost).
    if let Some(effort) = persisted_effort {
        if let Err(e) = backend
            .dispatch(Command::SetConfigOption {
                option_id: EFFORT_CONFIG_KEY.to_owned(),
                value: effort.clone(),
            })
            .await
        {
            tracing::warn!(conv_id = %conversation_id, effort = %effort, error = %e, "session-port: re-applying persisted effort failed (session usable, effort not restored)");
        } else {
            tracing::info!(conv_id = %conversation_id, effort = %effort, "session-port: re-applied persisted reasoning effort after open");
        }
    }

    // GAP #7 (G5): project the backend's discovered catalog back into agent_metadata
    // so the cold-start picker stays fresh. Best-effort, detached, off the open path.
    if let Some((agent_id, catalog_tx)) = catalog_writeback {
        spawn_catalog_writeback_for_conversation(
            agent_id,
            user_id.clone(),
            Some(conversation_id.clone()),
            backend.clone(),
            catalog_tx,
        );
    }

    let prompt_dump = prompt_dump_dir.map(|dir| SessionPromptDump {
        dir,
        // Only "claude"/"codex" reach here (the caller guards the match; other
        // labels returned None above), so this binary choice is total.
        backend: if backend_label == "claude" { "claude" } else { "codex" },
    });

    let task = SessionAgentTask::build_with_anchor_and_provider(
        AgentType::Acp,
        Some(if backend_label == "claude" { "claude" } else { "codex" }),
        conversation_id,
        user_id,
        workspace,
        backend,
        acp_session_repo,
        CatalogPreload::from_handshake(&metadata.handshake),
        prompt_dump,
        // Lets the pump push a usage frame that arrives after the turn's relay has
        // already stopped listening — the claude case (usage rides `result`).
        Some(broadcaster),
        anchor,
        None,
    );
    Ok(Some(crate::agent_task::AgentInstance::Session(task)))
}

pub(crate) fn resolve_session_cli_program(
    backend_label: &str,
    metadata: &aionui_api_types::AgentMetadata,
) -> Option<std::path::PathBuf> {
    if metadata.has_command_override {
        return metadata.resolved_command.clone().or_else(|| {
            metadata
                .command
                .as_deref()
                .map(str::trim)
                .filter(|command| !command.is_empty())
                .map(std::path::PathBuf::from)
        });
    }

    // PATH only. claude/codex used to prefer a bundled, version-pinned copy,
    // which silently diverged from whatever the user had installed: the same
    // prompt behaved differently in AionUi and in the user's terminal, with
    // nothing on screen explaining why. They are now treated exactly like agy —
    // the user's own install is the one that runs, and a drift from the version
    // this integration was verified against is reported rather than hidden.
    aionui_runtime::resolve_command_path(backend_label)
}

/// Resolve the effective `agy` CLI executable path from persisted `agent_metadata`
/// rows (honouring `command_override` on the matching row, else resolving `"agy"`
/// on `PATH`), shared by cold-start `ConversationService` and `TeamCapabilityResolver`
/// so every layer probes the exact same binary as `factory::antigravity` (`R5`).
pub fn resolve_antigravity_cli_program_from_rows(
    rows: &[aionui_db::models::AgentMetadataRow],
    agent_id: Option<&str>,
) -> Option<std::path::PathBuf> {
    let matched_row = agent_id
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|id| {
            rows.iter()
                .find(|r| r.id == id && (r.backend.as_deref() == Some("antigravity") || r.agent_type == "antigravity"))
        })
        .or_else(|| {
            aionui_db::resolve_agent_binding_from_rows(rows, "antigravity")
                .and_then(|b| rows.iter().find(|r| r.id == b.agent_id))
        });
    let override_cmd = matched_row
        .and_then(|r| r.command_override.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(cmd) = override_cmd {
        return aionui_runtime::resolve_command_path(cmd).or_else(|| Some(std::path::PathBuf::from(cmd)));
    }
    aionui_runtime::resolve_command_path("agy")
}

/// Assemble the direct-CLI spawn env (legacy spawn-surface parity; order
/// matters — later entries win in `ManagedProcess::spawn`):
///  1. per-agent env overrides (`AgentMetadata.env`, repair panel) — the legacy
///     path injected these via `resolve_agent_command_spec`; `AIONUI_*`/`PATH`/…
///     keys are already filtered at the registry (`is_blocked_override_env_key`),
///     so they cannot shadow the runtime context below.
///  2. the `AIONUI_*` conversation runtime context (`AIONUI_USER_ID` /
///     `AIONUI_CONVERSATION_ID` / `AIONUI_HELPER_BIN` / `AIONUI_BASE_URL` /
///     `AIONUI_RUNTIME_TOKEN`) — the legacy path appended these via
///     `apply_acp_launch_policy` for every agent spawn.
fn assemble_spawn_env(
    agent_env: &[aionui_api_types::AgentEnvEntry],
    runtime_env: &[(String, String)],
) -> Vec<aionui_common::EnvVar> {
    let mut env: Vec<aionui_common::EnvVar> = agent_env
        .iter()
        .map(|entry| aionui_common::EnvVar {
            name: entry.name.clone(),
            value: entry.value.clone(),
        })
        .collect();
    env.extend(runtime_env.iter().map(|(name, value)| aionui_common::EnvVar {
        name: name.clone(),
        value: value.clone(),
    }));
    env
}

/// Build the `session-cli-config` dump payload from the resolved `SessionConfig`
/// captured just before `open_session`. Symmetric with the ACP path's
/// `build_acp_final_input_dump_value`: returns `{ "input", "resolved_context" }`.
/// `SessionConfig` has no `Serialize`, so fields are mapped by hand. Contents
/// Build the `--dump-prompts` JSON payload for a CLI session, preserving key and
/// header names while redacting replayable credentials (`AIONUI_RUNTIME_TOKEN`,
/// `TEAM_MCP_*` secrets/tickets, auth tokens, API keys, and `Authorization` headers).
fn is_sensitive_dump_entry(name: &str, value: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "aionui_runtime_token"
            | "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-aionui-runtime-token"
    ) {
        return true;
    }
    if [
        "token",
        "ticket",
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "private_key",
        "access_key",
        "credential",
        "auth",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return true;
    }
    let trimmed = value.trim_start().as_bytes();
    trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"bearer "))
        || trimmed
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"basic "))
        || trimmed.starts_with(b"sk-")
}

fn redact_dump_kv(name: &str, value: &str) -> serde_json::Value {
    let rendered = if is_sensitive_dump_entry(name, value) {
        "[REDACTED]"
    } else {
        value
    };
    serde_json::json!({ "name": name, "value": rendered })
}

fn build_session_cli_config_dump_value(backend: &str, cfg: &aionui_session::SessionConfig) -> serde_json::Value {
    use aionui_session::McpTransport;
    let mcp_servers: Vec<serde_json::Value> = cfg
        .init
        .mcp_servers
        .iter()
        .map(|s| {
            let transport = match &s.transport {
                McpTransport::Stdio { command, args, env } => serde_json::json!({
                    "type": "stdio",
                    "command": command,
                    "args": args,
                    "env": env.iter().map(|(k, v)| redact_dump_kv(k, v)).collect::<Vec<_>>(),
                }),
                McpTransport::Http { url, headers } => serde_json::json!({
                    "type": "http",
                    "url": url,
                    "headers": headers.iter().map(|(k, v)| redact_dump_kv(k, v)).collect::<Vec<_>>(),
                }),
                McpTransport::Sse { url, headers } => serde_json::json!({
                    "type": "sse",
                    "url": url,
                    "headers": headers.iter().map(|(k, v)| redact_dump_kv(k, v)).collect::<Vec<_>>(),
                }),
            };
            serde_json::json!({ "name": s.name, "transport": transport })
        })
        .collect();

    let spawn_env: Vec<serde_json::Value> = cfg
        .spawn_env
        .iter()
        .map(|e| redact_dump_kv(&e.name, &e.value))
        .collect();

    serde_json::json!({
        "input": {
            "backend": backend,
            "mode": cfg.mode,
            "model": cfg.model,
            "cli_program": cfg.cli_program.as_ref().map(|p| p.to_string_lossy()),
            "sandbox_mode": cfg.sandbox_mode,
            "approval_policy": cfg.approval_policy,
            "resume": cfg.init.resume,
        },
        "resolved_context": {
            "preset_context": cfg.init.preset_context,
            "skills": cfg.init.skills,
            "mcp_servers": mcp_servers,
            "spawn_env": spawn_env,
            "extra_args": cfg.extra_args,
        }
    })
}

/// Convert a neutral `SessionMcpServer` (already stdio-launch-resolved by
/// `mcp_resolve`) into the crate-local `McpServerSpec`. Verbatim port of
/// clean-slate `session_runtime::session_server_to_spec`.
fn session_server_to_spec(server: &aionui_api_types::SessionMcpServer) -> aionui_session::McpServerSpec {
    use aionui_api_types::SessionMcpTransport as T;
    use aionui_session::{McpServerSpec, McpTransport};
    let sorted = |m: &std::collections::HashMap<String, String>| -> Vec<(String, String)> {
        let mut v: Vec<(String, String)> = m.iter().map(|(k, val)| (k.clone(), val.clone())).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    };
    let transport = match &server.transport {
        T::Stdio { command, args, env } => McpTransport::Stdio {
            command: command.clone(),
            args: args.clone(),
            env: sorted(env),
        },
        T::Http { url, headers } | T::StreamableHttp { url, headers } => McpTransport::Http {
            url: url.clone(),
            headers: sorted(headers),
        },
        T::Sse { url, headers } => McpTransport::Sse {
            url: url.clone(),
            headers: sorted(headers),
        },
    };
    McpServerSpec {
        name: server.name.clone(),
        transport,
    }
}

/// The team coordination MCP server as a neutral stdio spec. Verbatim port of
/// clean-slate `session_runtime::team_mcp_server_spec` (name = TEAM_MCP_SERVER_NAME,
/// arg `mcp-team-stdio`, env PORT/TOKEN/SLOT_ID) so a session-model teammate joins
/// the SAME per-team TCP bridge the ACP path used.
pub(crate) fn team_mcp_server_spec(
    cfg: &aionui_api_types::TeamMcpStdioConfig,
    private_claim: bool,
) -> aionui_session::McpServerSpec {
    use aionui_api_types::TeamMcpStdioConfig as C;
    aionui_session::McpServerSpec {
        name: aionui_api_types::TEAM_MCP_SERVER_NAME.to_owned(),
        transport: aionui_session::McpTransport::Stdio {
            command: cfg.binary_path.clone(),
            args: vec!["mcp-team-stdio".to_owned()],
            env: vec![
                (C::ENV_PORT.to_owned(), cfg.port.to_string()),
                (
                    if private_claim {
                        C::ENV_CLAIM_TICKET
                    } else {
                        C::ENV_TOKEN
                    }
                    .to_owned(),
                    cfg.token.clone(),
                ),
                (C::ENV_SLOT_ID.to_owned(), cfg.slot_id.clone()),
            ],
        },
    }
}

/// GAP #7 (G5): spawn the one-shot catalog write-back for a session-model
/// (claude/codex) backend. The ACP catalog (modes/models/commands) lands a beat
/// AFTER `open_session` returns (the session/new|load response is parsed
/// asynchronously by the reader), so this waits for a discovery (bounded to ~5s),
/// then forwards the projected partial via the registry's `CatalogSender`
/// (best-effort — re-discovery on the next open is the idempotent fallback). Off
/// the open hot path. Without this the `/api/agents` model/mode picker never
/// refreshes for claude/codex sessions (the exact "codex 无法选择模型" regression).
///
/// Verbatim port of clean-slate `session_runtime::spawn_catalog_writeback`: wait
/// for MODELS specifically before committing (codex answers modes before models),
/// forwarding the best model-less partial only if the window elapses.
/// How often the write-back re-reads `capabilities()`.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
/// When to publish modes/commands even though no models have shown up (5s).
/// A backend that never reports models must not be held back by the longer
/// window below.
const INTERIM_PUBLISH_TICKS: usize = 100;
/// How long to keep watching for a LATE model list (35s). agy discovers models
/// by running `agy models` off the open path — ~3s cold and slower on a bad
/// network, which the 5s deadline alone could not cover.
const MODEL_WINDOW_TICKS: usize = 700;

pub fn spawn_catalog_writeback(
    agent_id: String,
    user_id: String,
    backend: Arc<dyn aionui_session::SessionBackend>,
    catalog_tx: crate::registry::CatalogSender,
) {
    spawn_catalog_writeback_for_conversation(agent_id, user_id, None, backend, catalog_tx);
}

pub fn spawn_catalog_writeback_for_conversation(
    agent_id: String,
    user_id: String,
    conversation_id: Option<String>,
    backend: Arc<dyn aionui_session::SessionBackend>,
    catalog_tx: crate::registry::CatalogSender,
) {
    let source_epoch = crate::registry::next_catalog_source_epoch();
    tokio::spawn(async move {
        let make_source = || {
            let b = backend.clone();
            crate::registry::CatalogSource::session(
                conversation_id.clone(),
                source_epoch,
                Arc::new(move || b.is_terminated()),
            )
        };
        let mut best_partial = None;
        let mut interim_sent = false;
        for tick in 0..MODEL_WINDOW_TICKS {
            if backend.is_terminated() {
                return;
            }
            let caps = backend.capabilities();
            if let Some(partial) = catalog_partial_from_caps(&caps) {
                if !caps.available_models.is_empty() {
                    if !backend.is_terminated() {
                        catalog_tx.send_partial_with_source(user_id.clone(), agent_id, partial, make_source());
                    }
                    return;
                }
                // Modes/commands only so far — remember it, keep waiting for models.
                best_partial = Some(partial);
            }
            // Publish what we have at the original deadline so a backend that
            // legitimately has no model list (claude/codex fill capabilities
            // from the handshake) is not held back by the longer model window.
            if tick + 1 == INTERIM_PUBLISH_TICKS
                && !backend.is_terminated()
                && let Some(partial) = best_partial.clone()
            {
                catalog_tx.send_partial_with_source(user_id.clone(), agent_id.clone(), partial, make_source());
                interim_sent = true;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        if !interim_sent
            && !backend.is_terminated()
            && let Some(partial) = best_partial
        {
            catalog_tx.send_partial_with_source(user_id, agent_id, partial, make_source());
        }
    });
}

/// Project a backend's discovered `Capabilities` (modes / models / slash commands)
/// into an `AgentHandshake` partial for the `agent_metadata` catalog. Verbatim port
/// of clean-slate `session_runtime::catalog_partial_from_caps`: emits both the ACP
/// `config_options[]` wire shape AND the top-level `available_modes`/`available_models`
/// columns directly (the shape-stable path that keeps the codex model picker from
/// going empty).
pub(crate) fn catalog_partial_from_caps(
    caps: &aionui_session::Capabilities,
) -> Option<aionui_api_types::AgentHandshake> {
    let mut config_options = Vec::new();
    if !caps.available_modes.is_empty() {
        config_options.push(serde_json::json!({
            "id": "mode",
            "category": "mode",
            "type": "select",
            "currentValue": caps.current_mode,
            "options": caps.available_modes.iter().map(|m| serde_json::json!({
                "value": m.id, "name": m.name, "description": m.description,
            })).collect::<Vec<_>>(),
        }));
    }
    if !caps.available_models.is_empty() {
        config_options.push(serde_json::json!({
            "id": "model",
            "category": "model",
            "type": "select",
            "currentValue": caps.current_model,
            "options": caps.available_models.iter().map(|m| serde_json::json!({
                "value": m.id, "name": m.name, "description": m.description,
            })).collect::<Vec<_>>(),
        }));
    }
    // Reasoning-effort ("thought level") select. The new-conversation screen
    // builds its effort picker from `config_options` ALONE —
    // `buildAgentRuntimeThoughtLevelOption` looks up category `thought_level`
    // and, unlike mode, has no fallback to a top-level column. Without this the
    // control is simply absent exactly where the choice is made.
    //
    // Offered for any backend whose models advertise efforts: claude and codex
    // both do, and both accept `SetConfigOption{reasoning_effort}` (verified
    // live). A backend with no effort axis — agy folds it into the model id —
    // yields an empty list and no option, rather than a dead control.
    let efforts = resolve_current_model_efforts(&caps.available_models, caps.current_model.as_deref());
    if !efforts.is_empty() {
        config_options.push(serde_json::json!({
            "id": "reasoning_effort",
            "category": "thought_level",
            "type": "select",
            // Deliberately NOT `caps.current_effort`. That field means "the
            // level THIS session last set" — claude remembers it because the
            // CLI never echoes effort back (capability.rs), and codex does not
            // track it at all. This catalog is agent-level and shared by every
            // conversation, so writing a session's level here would make one
            // conversation's choice the default for all of them. The picker
            // offers the levels; the chosen one travels per-conversation via
            // `extra.thought_level`.
            "currentValue": serde_json::Value::Null,
            "options": efforts.iter().map(|e| serde_json::json!({
                "value": e, "name": e,
            })).collect::<Vec<_>>(),
        }));
    }
    let available_commands = if caps.slash_commands.is_empty() {
        None
    } else {
        Some(serde_json::json!(
            caps.slash_commands
                .iter()
                .map(|c| serde_json::json!({
                    "name": c.name, "description": c.description,
                }))
                .collect::<Vec<_>>()
        ))
    };
    if config_options.is_empty() && available_commands.is_none() {
        return None;
    }
    let config_options = if config_options.is_empty() {
        None
    } else {
        Some(serde_json::Value::Array(config_options))
    };
    // Also project the top-level `available_modes`/`available_models` fields directly
    // (shape: `{available_models:[{id,label}]}`), which `apply_handshake` persists to
    // the catalog columns VERBATIM — the authoritative, shape-stable path (matches what
    // a live claude handshake stores), so the codex model picker never goes empty.
    let available_modes = (!caps.available_modes.is_empty()).then(|| {
        serde_json::json!({
            "available_modes": caps.available_modes.iter().map(|m| serde_json::json!({
                "id": m.id, "name": m.name, "description": m.description,
            })).collect::<Vec<_>>(),
            "current_mode_id": caps.current_mode,
        })
    });
    let available_models = (!caps.available_models.is_empty()).then(|| {
        serde_json::json!({
            "available_models": caps.available_models.iter().map(|m| {
                let mut entry = serde_json::json!({ "id": m.id, "label": m.name });
                // Per-model reasoning efforts (claude's `supportedEffortLevels`).
                // Dropped here until now, so the persisted catalog carried only
                // {id,label} and the thought-level picker could not be rebuilt
                // from it — see `CatalogPreload::from_handshake`. Omitted rather
                // than written empty for models that have none, keeping the
                // column byte-identical for every backend that has no effort
                // axis (agy folds effort into the model id; codex has none).
                if !m.reasoning_efforts.is_empty() {
                    entry["reasoning_efforts"] = serde_json::json!(m.reasoning_efforts);
                }
                entry
            }).collect::<Vec<_>>(),
            "current_model_id": caps.current_model,
        })
    });
    Some(aionui_api_types::AgentHandshake {
        config_options,
        available_modes,
        available_models,
        available_commands,
        ..Default::default()
    })
}

/// Map a conversation's requested mode → the codex `thread/start.sandbox` string
/// (`SandboxMode`: `read-only` / `workspace-write` / `danger-full-access`, verified
/// `codex-cli/0.137.0/schema-full/ClientRequest.json` §SandboxMode), or `None` to keep
/// the backend's safe default (`unwrap_or("workspace-write")`).
///
/// This runs at OPEN time and pre-seeds `thread/start.sandbox` — the sandbox axis the
/// tier reaches the FIRST turn through, since `thread/start` carries no `permissions`
/// field and `permissions` is mutually exclusive with `sandbox` (U1). The post-open
/// `reconcile_codex_mode` only applies the matching permission profile via SetMode, and
/// that `thread/settings/update{permissions}` write "applies to the NEXT turn"
/// (codex_conn `Command::SetMode`) — so WITHOUT seeding the restrictive sandbox here, a
/// read-only conversation's first turn would run under the permissive `workspace-write`
/// default and a write would succeed before the profile lands. We therefore seed BOTH
/// escalation (`full-access` → `danger-full-access`) AND restriction (`read-only` →
/// `read-only`) at the sandbox axis; the middle `workspace`/`auto` tier keeps the
/// `workspace-write` default (returned as `None`).
///
/// The mode value reaching this boot helper is the persisted/config selection, which
/// under feature 012 "Plan B" is the LEGACY bare token (`full-access` / `read-only`);
/// the colon profile id (`:danger-full-access` / `:read-only`, e.g. from a readback that
/// skipped bare-mapping) and the legacy `yoloNoSandbox` alias stay recognized for
/// robustness. Kept in lockstep with `codex_conn::codex_perm::{normalize_to_profile_id,
/// profile_id_to_legacy_value}`.
fn codex_sandbox_for_mode(mode: Option<&str>) -> Option<&'static str> {
    match mode.map(str::trim) {
        // `agent-full-access` is the canonical codex full-access mode id since #608
        // (migration 021 rewrote builtin `yolo_id` `full-access`→`agent-full-access`, and
        // `normalize_requested_mode` now resolves yolo aliases to it). The legacy
        // `full-access` / `:danger-full-access` / `yoloNoSandbox` stay recognized for
        // pre-021 persisted data — all four are the same danger-full-access tier.
        Some(":danger-full-access" | "agent-full-access" | "full-access" | "yoloNoSandbox") => {
            Some("danger-full-access")
        }
        Some(":read-only" | "read-only") => Some("read-only"),
        _ => None,
    }
}

/// Map a conversation's requested mode → the codex `approvalPolicy` string, or
/// `None` to keep the default (`on-request`). Sibling of `codex_sandbox_for_mode`:
/// a full-access / yolo agent runs unattended → `"never"`. Recognizes the legacy bare
/// token `full-access` (the Plan B canonical value), the colon id `:danger-full-access`,
/// and the legacy `yoloNoSandbox` alias. Verbatim port of clean-slate
/// `session_runtime::codex_approval_for_mode`.
fn codex_approval_for_mode(mode: Option<&str>) -> Option<&'static str> {
    match mode.map(str::trim) {
        // Recognizes the #608 canonical `agent-full-access` alongside the legacy
        // `full-access` / `:danger-full-access` / `yoloNoSandbox` (see codex_sandbox_for_mode).
        Some(":danger-full-access" | "agent-full-access" | "full-access" | "yoloNoSandbox") => Some("never"),
        _ => None,
    }
}

/// Discriminant name of a `SessionEvent`, for the pump's diagnostic debug log
/// (no payload — safe at debug; used to confirm which backend events actually
/// arrive when comparing the session path against the legacy ACP path).
fn session_event_name(e: &SessionEvent) -> &'static str {
    match e {
        SessionEvent::TurnStarted { .. } => "TurnStarted",
        SessionEvent::MessageDelta { .. } => "MessageDelta",
        SessionEvent::ThoughtDelta { .. } => "ThoughtDelta",
        SessionEvent::ToolCall { .. } => "ToolCall",
        SessionEvent::ToolProgress { .. } => "ToolProgress",
        SessionEvent::ToolResult { .. } => "ToolResult",
        SessionEvent::TurnResult { .. } => "TurnResult",
        SessionEvent::Detached { .. } => "Detached",
        SessionEvent::Permission { .. } => "Permission",
        SessionEvent::PermissionResolved { .. } => "PermissionResolved",
        SessionEvent::Ask { .. } => "Ask",
        SessionEvent::AskResolved { .. } => "AskResolved",
        SessionEvent::UsageDelta { .. } => "UsageDelta",
        SessionEvent::ContextCompacted { .. } => "ContextCompacted",
        SessionEvent::SessionInfo { .. } => "SessionInfo",
        SessionEvent::ConfigChanged { .. } => "ConfigChanged",
        SessionEvent::BackendBound { .. } => "BackendBound",
        SessionEvent::PromptAccepted { .. } => "PromptAccepted",
        SessionEvent::Snapshot { .. } => "Snapshot",
        other => {
            // Fallback for the many additive variants the pump drops; a leaked
            // debug string is fine (no payload).
            let s: &'static str = match other {
                SessionEvent::Plan { .. } => "Plan",
                SessionEvent::Rewound { .. } => "Rewound",
                SessionEvent::SubagentUpdate { .. } => "SubagentUpdate",
                SessionEvent::SubagentDetail { .. } => "SubagentDetail",
                SessionEvent::Notice { .. } => "Notice",
                SessionEvent::ToolOutputDelta { .. } => "ToolOutputDelta",
                SessionEvent::TurnDiffUpdated { .. } => "TurnDiffUpdated",
                SessionEvent::Provisioning { .. } => "Provisioning",
                _ => "Other",
            };
            s
        }
    }
}

/// Drain the backend's `events()` and re-broadcast each as an `AgentStreamEvent`.
/// Project the direct-CLI catalog into a WHOLE `acp_config_option` snapshot and
/// broadcast it.
///
/// Emitted whole (mode + model + effort together) because the frontend REPLACES its
/// entire snapshot on this frame (`useAcpConfigOptions` -> `replaceSnapshot`) — a
/// partial frame would wipe the sibling pickers. Built here rather than in the
/// stateless `translate_event` because every current-value highlight comes from the
/// runtime's overrides.
///
/// Two callers, deliberately sharing one projection: the catalog arrival itself, and a
/// later `ConfigChanged` confirming an agent-applied mode/model.
fn emit_config_options_snapshot(modes: &[ModeInfo], models: &[ModelInfo], runtime: &SessionRuntime) {
    // Same fallback order REST uses (`override → backend-reported`). Without the second
    // half, every axis the user never picked would go out as `None` and blank that picker,
    // because the frontend replaces its whole snapshot on this frame.
    let fallback = runtime.caps_fallback();
    let mut config_options: Vec<aionui_api_types::AcpConfigOptionDto> = Vec::new();
    if !modes.is_empty() {
        config_options.push(aionui_api_types::AcpConfigOptionDto {
            id: "mode".into(),
            name: Some("Mode".into()),
            label: None,
            description: None,
            category: Some("mode".into()),
            option_type: "select".into(),
            current_value: runtime.mode_override().or_else(|| fallback.mode.clone()),
            options: modes
                .iter()
                .map(|m| aionui_api_types::AcpConfigSelectOptionDto {
                    value: m.id.clone(),
                    name: Some(m.name.clone()),
                    label: None,
                    description: m.description.clone(),
                })
                .collect(),
        });
    }
    if !models.is_empty() {
        config_options.push(aionui_api_types::AcpConfigOptionDto {
            id: "model".into(),
            name: Some("Model".into()),
            label: None,
            description: None,
            category: Some("model".into()),
            option_type: "select".into(),
            current_value: runtime.model_override().or_else(|| fallback.model.clone()),
            options: models
                .iter()
                .map(|m| aionui_api_types::AcpConfigSelectOptionDto {
                    value: m.id.clone(),
                    name: Some(m.name.clone()),
                    label: None,
                    description: m.description.clone(),
                })
                .collect(),
        });
    }
    // Reasoning-effort axis (claude per-model `supportedEffortLevels`). Re-emitted here
    // too — otherwise a push would wipe the effort option that `get_config_options`
    // (REST) surfaced. The pump has no backend Arc, so the current model is resolved
    // from the pushed catalog and the highlight comes from the runtime's optimistic
    // effort override (claude emits no effort echo). Emitted only when the current model
    // advertises efforts (union fallback when the current model is unknown).
    let efforts = resolve_current_model_efforts(models, runtime.model_override().as_deref());
    if !efforts.is_empty() {
        config_options.push(aionui_api_types::AcpConfigOptionDto {
            id: "reasoning_effort".into(),
            name: Some("Thinking".into()),
            label: None,
            description: None,
            category: Some("thought_level".into()),
            option_type: "select".into(),
            current_value: runtime.effort_override().or_else(|| fallback.effort.clone()),
            options: efforts
                .iter()
                .map(|e| aionui_api_types::AcpConfigSelectOptionDto {
                    value: e.clone(),
                    name: Some(e.clone()),
                    label: None,
                    description: None,
                })
                .collect(),
        });
    }
    // No categories → nothing to re-project; a spurious empty-snapshot frame would only
    // clobber the frontend's picker.
    if !config_options.is_empty()
        && let Ok(v) = serde_json::to_value(serde_json::json!({ "config_options": config_options }))
    {
        let _ = runtime.tx.send(AgentStreamEvent::AcpConfigOption(v));
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_event_pump(
    mut events: BoxStream<'static, SessionEnvelope>,
    initial_bound_sid: Option<String>,
    mut pump_shutdown_rx: tokio::sync::watch::Receiver<bool>,
    runtime: Arc<SessionRuntime>,
    anchor_guard: Arc<SessionAnchorGuard>,
    conversation_id: String,
    user_id: String,
    session_repo: Option<Arc<dyn IAcpSessionRepository>>,
    broadcaster: Option<Arc<dyn EventBroadcaster>>,
    agent_type: AgentType,
    backend: std::sync::Weak<dyn SessionBackend>,
) -> tokio::task::JoinHandle<()> {
    use futures_util::StreamExt as _;
    tokio::spawn(async move {
        // `🔴 #11` + `B13`: if the backend already bound its `sessionId` during `open_session`
        // before `backend.events()` subscribed, seed `runtime.session_id` and persist
        // `acp_sessions.session_id` via CAS so stale generations never clobber newer ones!
        if let Some(bid) = initial_bound_sid
            && !*pump_shutdown_rx.borrow()
            && !runtime.revoked.load(Ordering::SeqCst)
        {
            let _ = anchor_guard
                .try_bind_session_id(
                    session_repo.as_deref(),
                    &user_id,
                    &conversation_id,
                    &bid,
                    Some(&runtime.binding),
                )
                .await;
        }
        // Per-tool accumulated live output for codex `ToolOutputDelta` (streamed
        // command stdout). The frontend merges `tool_call` frames by call_id with a
        // shallow REPLACE of `output` (hooks.ts: `{...existing, ...new}`), so we must
        // send the CUMULATIVE text each time, not the delta — otherwise each chunk
        // overwrites the last and only the final chunk shows. Keyed by item_id (==
        // the ToolCall tool_use_id). The authoritative full output still arrives on
        // the completed ToolResult, which harmlessly replaces this live view.
        let mut tool_output: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        // In-flight workflow/subagent refs, mirroring `state::background_active`
        // (any non-terminal roster entry ⇒ in-flight). claude's non-blocking
        // Workflow turn emits MULTIPLE `result` frames: the LAUNCH result arrives
        // while subagents are still running, and the TERMINAL result arrives only
        // AFTER every `task_notification{completed}` (fixture 2.1.176 invariant:
        // all completed precede all result). Forwarding the launch result's Finish
        // would terminate the relay and drop the workflow's completion message, so
        // we suppress the intermediate Finish until this set drains.
        let mut workflow_inflight: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Is a suppressed launch Finish still OWED for the current turn? While true,
        // the relay is held open on credit: the turn's real Finish was swallowed
        // (branch below), betting on the 2.1.176 invariant that a terminal `result`
        // follows natural workflow completion. The bet only pays on NATURAL
        // completion — an interrupt kills the workflow with task frames and NO
        // result frame (verified: samples/claude-cli/2.1.220/
        // _all_workflow_interrupt.jsonl, scenario A), so the `Interrupted` drain
        // below must settle the debt itself or the turn never drains and the 15s
        // UserCancelTimeout watchdog force-kills a healthy session (ELECTRON-3RP).
        // Settled by the drain, by a real (unsuppressed) terminal, or when the
        // envelope `turn_gen` advances (see `last_seen_turn_gen`).
        let mut finish_suppressed_pending = false;
        // Did the pump already close the current turn with a synthetic Finish (the
        // cancel-drain settlement below)? A real terminal `result` can still trail
        // it in an interrupt-vs-natural-completion race; its Finish must then be
        // swallowed — the relay/persistence contract is ONE Finish per turn.
        // Reset when `turn_gen` advances: the trailing-result window is bounded by
        // the turn itself, and the next turn's real Finish must NOT be eaten.
        let mut synthetic_finish_emitted = false;
        // Remembered `tool_use_id` → tool name, learned from each `ToolCall` frame.
        // A tool's lifecycle emits SEVERAL frames sharing one call_id — the initial
        // ToolCall (name known), any codex `ToolOutputDelta` (name absent on the wire),
        // and the terminal `ToolResult` (the wire `tool_result` block carries only
        // tool_use_id, NOT the name). The frontend persists tool_call rows keyed by
        // call_id (stream_persistence::persist_tool_call, upsert), so a later frame with
        // an empty name would OVERWRITE the row's name to "" and the tool would render
        // nameless. Stamp the remembered name onto every follow-up frame so the name
        // survives — mirroring the reference `BackendOutputSink::emit_tool_result`,
        // which re-sends the name on completion. Cleared per turn with `tool_output`.
        let mut tool_name: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        // Tool calls of the CURRENT turn still awaiting their terminal `ToolResult`
        // (call_id → name). If the turn ends without one — user cancel, process
        // crash, or the CLI dropping the result — the persisted tool_call row would
        // stay status "work" FOREVER and the frontend View-Steps spinner
        // (`hasRunningToolMessages`) would never stop, surviving even reloads. The
        // terminal arm below closes every remaining entry with a `Canceled` frame
        // BEFORE the Finish (the relay stops forwarding a turn at Finish).
        let mut open_tools: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        // Live progress ledgers for running workflows (container task_id → card).
        // A Workflow's tool_result lands the instant it is LAUNCHED, so its call is
        // never in `open_tools` and the terminal arms below cannot settle it; these
        // cards are settled explicitly alongside them (search: settle_workflow_cards).
        let mut workflow_cards: std::collections::HashMap<String, crate::workflow_progress::WorkflowCard> =
            std::collections::HashMap::new();
        // Arguments of each tool call, kept so a workflow progress frame can re-send
        // them. The persisted row is merged with JSON merge-patch and `args` has no
        // `skip_serializing_if`, so emitting it as null would DELETE the stored
        // arguments; and a workflow outlives the turn whose `tool_name` map is
        // cleared at settlement, so it cannot rely on `stamp_tool_name` either.
        let mut tool_args: std::collections::HashMap<String, serde_json::Value> = std::collections::HashMap::new();
        // Did the CURRENT turn emit any user-visible output (text / thinking / tool /
        // plan / permission)? Mirrors the ACP path's `is_empty_turn` (agent_session_flow.rs):
        // a clean terminal with this still `false` is a "blank reply" (ELECTRON-1JG) and
        // gets a diagnostic Tip so the user isn't left staring at an empty bubble. Set as
        // events are observed, reset at the per-turn terminal (with `tool_output`/`tool_name`).
        let mut saw_visible_output = false;
        // Did the CURRENT turn already reach a terminal `TurnResult`? Mirrors the
        // reducer's `Running{terminal_result_seen}` flag. The pump consumes RAW
        // pre-reducer events, so to classify a `Detached` the way the reducer's
        // `crash_outcome` does — a crash mid-turn (no result yet) → Crashed, a
        // Detached AFTER the turn's result → absorbed (I10) — it must track this
        // itself. Without it, a Detached that trails a completed turn (idle-kill,
        // clean shutdown) would be misread as a mid-turn crash. Set on the terminal
        // TurnResult, reset when `turn_gen` advances (new turn).
        let mut terminal_result_seen = false;
        // The `turn_gen` of the last envelope processed. This — not `TurnStarted` —
        // is the per-turn reset boundary that actually fires on EVERY backend:
        // claude_conn never emits `TurnStarted` (only the codex/acp adapters
        // synthesize it), but its reader stamps every envelope with the current
        // turn_gen, bumping it per accepted Send and deliberately NOT bumping it
        // for a mid-turn injection. A reset keyed only on the TurnStarted arm is
        // therefore dead code on the claude stream: the swallow guard armed by a
        // cancel-drain settlement in turn N leaked into turn N+1 and ate its real
        // Finish, leaving the turn open forever (live: dev 2026-07-31, conv
        // ee61bd05, turn_7c5c89fd stuck "processing" after workflow-cancel +
        // follow-up message). Gen-advance also bounds the trailing-result swallow
        // window precisely: a trailing result rides the OLD gen (FIFO stdout), the
        // next turn's frames ride the new gen.
        let mut last_seen_turn_gen: u64 = 0;
        // A zero-generation runtime can still have processed a server-initiated turn.
        let mut any_turn_activity = false;
        let mut settled_turn_gens: std::collections::HashSet<u64> = std::collections::HashSet::new();
        // 1s heartbeat for live progress cards. A background task has NO frames
        // between task_started and its terminal notification (verified: the
        // 2.1.220 bg capture goes 27 task_started → 41 task_updated with nothing
        // in between), so without this the card's clock froze at 00:00 for the
        // whole runtime. Each tick re-renders open cards; the throttle/dedup in
        // `take_emission` keeps this to at most ~1 frame/s per card, and the
        // select arm is disabled entirely while no card is open.
        let mut progress_tick = tokio::time::interval(std::time::Duration::from_secs(1));
        progress_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if *pump_shutdown_rx.borrow() {
                break;
            }
            let env = tokio::select! {
                _ = pump_shutdown_rx.changed() => {
                    if *pump_shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                maybe_env = events.next() => match maybe_env {
                    Some(env) => env,
                    None => break,
                },
                _ = progress_tick.tick(), if !workflow_cards.is_empty() => {
                    let now = aionui_common::now_ms();
                    for card in workflow_cards.values_mut() {
                        let Some((card_frame, agents)) = card.take_emission(now, false) else {
                            continue;
                        };
                        let data = crate::protocol::events::WorkflowProgressData {
                            card: card_frame,
                            agents,
                            settle_only: false,
                        };
                        // Delivery is uniform: in-turn the per-turn relay consumes
                        // this, between turns the conversation's background stream
                        // watcher does (forward + persist). The pump no longer
                        // broadcasts directly — that produced un-persisted frames.
                        let _ = runtime.tx.send(AgentStreamEvent::WorkflowProgress(data));
                    }
                    continue;
                }
            };
            // A frame may expose Finished or zero background tasks before its final
            // output. The guard wakes reapers only after publication, including
            // branches that leave this iteration early.
            let _reap_work = runtime.begin_idle_reap_work();
            runtime.touch();
            tracing::debug!(conv_id = %conversation_id, event = session_event_name(&env.event), "session-pump: backend event");

            if env.turn_gen > 0 && env.turn_gen < last_seen_turn_gen {
                if matches!(
                    env.event,
                    SessionEvent::TurnResult { .. } | SessionEvent::Detached { .. }
                ) {
                    if settled_turn_gens.contains(&env.turn_gen) {
                        tracing::debug!(
                            conv_id = %conversation_id,
                            turn_gen = env.turn_gen,
                            last_seen_turn_gen,
                            "session-pump: swallowing duplicate terminal for already-settled prior turn_gen"
                        );
                        continue;
                    }
                    settled_turn_gens.insert(env.turn_gen);
                    settled_turn_gens.retain(|&g| g + 64 >= last_seen_turn_gen);
                    runtime.terminal_flush_pending.store(true, Ordering::SeqCst);
                    if !*pump_shutdown_rx.borrow()
                        && !runtime.revoked.load(Ordering::SeqCst)
                        && let Some(repo) = session_repo.as_deref()
                    {
                        let _ = persist_side_effects_scoped(
                            repo,
                            &user_id,
                            &conversation_id,
                            &env.event,
                            false,
                            &anchor_guard,
                            Some(&runtime.binding),
                        )
                        .await;
                    }
                    if let (Some(bus), Some(_)) = (broadcaster.as_ref(), informative_usage(&env.event)) {
                        broadcast_usage_frame(bus.as_ref(), &conversation_id, &user_id, &env.event);
                    }
                    runtime.refresh_provider_identity_reap();
                    let prior_stream_gen = runtime.stream_gen_for_turn_gen(env.turn_gen);
                    for mut ev in translate_event(env.event, &conversation_id, false) {
                        if let AgentStreamEvent::Finish(data) = &mut ev
                            && data.session_id.is_none()
                        {
                            data.session_id = runtime.session_id();
                        }
                        if matches!(ev, AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_)) {
                            SessionRuntime::stamp_event_stream_gen(&mut ev, prior_stream_gen);
                            runtime.send_terminal(ev);
                        }
                    }
                    runtime.terminal_flush_pending.store(false, Ordering::SeqCst);
                    runtime.turn_settled_notify.notify_waiters();
                } else if informative_usage(&env.event).is_some() {
                    if !*pump_shutdown_rx.borrow()
                        && !runtime.revoked.load(Ordering::SeqCst)
                        && let Some(repo) = session_repo.as_deref()
                    {
                        let _ = persist_side_effects_scoped(
                            repo,
                            &user_id,
                            &conversation_id,
                            &env.event,
                            false,
                            &anchor_guard,
                            Some(&runtime.binding),
                        )
                        .await;
                    }
                    if let Some(bus) = broadcaster.as_ref() {
                        broadcast_usage_frame(bus.as_ref(), &conversation_id, &user_id, &env.event);
                    }
                }
                continue;
            }

            if env.turn_gen > last_seen_turn_gen {
                any_turn_activity = true;
                if last_seen_turn_gen > 0 {
                    if terminal_result_seen {
                        settled_turn_gens.insert(last_seen_turn_gen);
                        settled_turn_gens.retain(|&g| g + 64 >= env.turn_gen);
                    }
                    tracing::debug!(
                        conv_id = %conversation_id,
                        from = last_seen_turn_gen,
                        to = env.turn_gen,
                        "session-pump: turn gen advanced; per-turn suppression state reset"
                    );
                }
                last_seen_turn_gen = env.turn_gen;
                runtime.set_status(ConversationStatus::Running);
                terminal_result_seen = false;
                // Per-turn workflow-suppression state must not leak across turns —
                // same rationale as the TurnStarted arm below, which claude never
                // reaches.
                workflow_inflight.clear();
                finish_suppressed_pending = false;
                synthetic_finish_emitted = false;
            } else if env.turn_gen == last_seen_turn_gen {
                enum NoTurnRearmAction {
                    None,
                    Expired {
                        rearm_id: u64,
                        pre_term_seq: u64,
                        curr_term_seq: u64,
                    },
                    Rearm {
                        rearm_id: u64,
                        pre_term_seq: u64,
                        stream_gen: u64,
                    },
                }
                let action = {
                    let mut guard = runtime.pending_noturn_rearm.lock().unwrap_or_else(|e| e.into_inner());
                    match *guard {
                        Some((rearm_id, pre_term_seq, stream_gen)) => {
                            let curr_term_seq = runtime.terminal_seq();
                            if curr_term_seq > pre_term_seq {
                                *guard = None;
                                NoTurnRearmAction::Expired {
                                    rearm_id,
                                    pre_term_seq,
                                    curr_term_seq,
                                }
                            } else if terminal_result_seen {
                                *guard = None;
                                NoTurnRearmAction::Rearm {
                                    rearm_id,
                                    pre_term_seq,
                                    stream_gen,
                                }
                            } else {
                                NoTurnRearmAction::None
                            }
                        }
                        None => NoTurnRearmAction::None,
                    }
                };
                match action {
                    NoTurnRearmAction::Expired {
                        rearm_id,
                        pre_term_seq,
                        curr_term_seq,
                    } => {
                        tracing::debug!(
                            conv_id = %conversation_id,
                            turn_gen = env.turn_gen,
                            rearm_id,
                            pre_term_seq,
                            curr_term_seq,
                            "session-pump: expiring NoTurn re-arm guard as no-op because terminal already fired"
                        );
                    }
                    NoTurnRearmAction::Rearm {
                        rearm_id,
                        pre_term_seq,
                        stream_gen,
                    } => {
                        any_turn_activity = true;
                        tracing::debug!(
                            conv_id = %conversation_id,
                            turn_gen = env.turn_gen,
                            stream_gen,
                            rearm_id,
                            pre_term_seq,
                            "session-pump: NoTurn send merged into current turn_gen; re-arming terminal guard"
                        );
                        if env.turn_gen > 0 && stream_gen > 0 {
                            runtime.bind_turn_stream_gen(env.turn_gen, stream_gen);
                            settled_turn_gens.remove(&env.turn_gen);
                        }
                        if !runtime.revoked.load(Ordering::SeqCst) {
                            runtime.set_status(ConversationStatus::Running);
                        }
                        terminal_result_seen = false;
                        synthetic_finish_emitted = false;
                    }
                    NoTurnRearmAction::None => {}
                }
            }

            // The deferred DUPLICATE terminal: claude ends a turn twice — the
            // real-time `--include-partial-messages` boundary first, then the
            // `result` frame (often ~1s later, or minutes later when background
            // tasks defer it). The first one settled the turn: per-turn
            // accumulators were reset, so processing the second would fabricate
            // an empty-turn `ACP_EMPTY_TURN` tip and a stray Finish. Before the
            // background-stream watcher those landed in a dead channel and were
            // invisible; with out-of-turn delivery they became a spurious notice
            // bubble in the conversation (live 2026-08-03, conv 0be95fea).
            // Swallow the whole envelope. `terminal_result_seen` resets on
            // turn_gen advance/TurnStarted, so a NEW turn's terminal is never
            // confused with a duplicate of the old one.
            if terminal_result_seen {
                match &env.event {
                    SessionEvent::TurnResult { .. } | SessionEvent::Detached { .. } => {
                        tracing::debug!(
                            conv_id = %conversation_id,
                            "session-pump: swallowing duplicate terminal (turn already settled)"
                        );
                        continue;
                    }
                    // CONTENT after a settled terminal means a CLI-INITIATED turn
                    // is starting (claude never sends TurnStarted and no Send
                    // bumps turn_gen for it) — re-arm so that turn's own real
                    // terminal is processed instead of being mistaken for the
                    // deferred duplicate. Bookkeeping frames (usage, task roster,
                    // BackendBound/Provisioning) deliberately do NOT re-arm: they
                    // routinely trail a settled turn.
                    SessionEvent::MessageDelta { .. }
                    | SessionEvent::ThoughtDelta { .. }
                    | SessionEvent::ToolCall { .. }
                    | SessionEvent::ToolResult { .. }
                    | SessionEvent::Permission { .. }
                    | SessionEvent::Ask { .. } => {
                        tracing::info!(
                            conv_id = %conversation_id,
                            event = session_event_name(&env.event),
                            "session-pump: content after settled terminal — CLI-initiated turn begins"
                        );
                        terminal_result_seen = false;
                        any_turn_activity = true;
                    }
                    _ => {}
                }
            }

            runtime
                .activity
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observe(&env.event);

            // Empty-turn diagnostic Tip to emit for THIS terminal, if the turn was a
            // clean blank reply. Computed in the terminal match arm below (while
            // `saw_visible_output` still reflects this turn) and drained just before the
            // Finish in the translate loop — a Tips after Finish would be dropped, since
            // the relay breaks the turn on Finish. Per-iteration, so it never leaks
            // across turns.
            let mut pending_empty_turn_tip: Option<TipsEventData> = None;

            // ToolOutputDelta needs pump-local accumulation (see above), so it is
            // handled here rather than in the stateless translate_event.
            if let SessionEvent::ToolOutputDelta { item_id, text } = &env.event {
                any_turn_activity = true;
                // Streamed tool stdout is user-visible output — this turn is not blank.
                saw_visible_output = true;
                let acc = tool_output.entry(item_id.clone()).or_default();
                acc.push_str(text);
                let _ = runtime.tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
                    started_at: None,
                    completed_at: None,
                    call_id: item_id.clone(),
                    // The wire delta carries no name; use the remembered one so this
                    // live-output frame doesn't overwrite the persisted row's name to "".
                    name: tool_name.get(item_id).cloned().unwrap_or_default(),
                    args: serde_json::Value::Null,
                    status: ToolCallStatus::Running,
                    input: None,
                    output: Some(acc.clone()),
                    description: None,
                    parent_call_id: None,
                }));
                continue;
            }

            // Async catalog discovery (claude `initialize` / codex `model/list` +
            // `collaborationMode/list` RESPONSE). Project it into an `AcpConfigOption`
            // frame — the direct-CLI analogue of the ACP path's `emit_snapshot_events`
            // catalog push. The frontend's `useAcpConfigOptions` handler REPLACES its
            // whole snapshot on this frame and re-derives the picker's `canSwitch`, so a
            // catalog that arrived ~6s after `open_session` (long after the frontend read
            // an empty `config_options`) finally lights the model/mode selector. Built
            // here, not in the stateless `translate_event`, because the current-value
            // highlight needs the runtime's optimistic overrides. Emitted whole (model +
            // mode categories together) so it never wipes a sibling category.
            if let SessionEvent::CatalogUpdated {
                models,
                modes,
                slash_commands,
            } = &env.event
            {
                let _commit = lock_acp_session_anchor(&conversation_id).await;
                if anchor_guard.is_revoked() || runtime.revoked.load(Ordering::SeqCst) {
                    continue;
                }
                if let Some(repo) = session_repo.as_deref()
                    && let Err(error) = anchor_guard
                        .check_current_attempt_locked(repo, &user_id, &conversation_id)
                        .await
                {
                    anchor_guard.reject_config_conflict(&runtime.binding, error);
                    continue;
                }
                // Retain the raw catalog so a later `ConfigChanged` can re-project the
                // WHOLE snapshot (the pump cannot rebuild it — it holds no backend Arc).
                runtime.set_last_catalog(modes.clone(), models.clone());
                emit_config_options_snapshot(modes, models, &runtime);
                // Slash-command catalog. claude advertises its command list in the
                // async `initialize` response — the same late-catalog timing that
                // strands the model/mode picker — and the frontend's mount-time REST
                // read (`fetchAcpSlashCommands`) returns empty before it lands. The
                // legacy ACP path recovers via a live `AvailableCommands` push
                // (translate.rs `AvailableCommandsUpdate` arm); this is its direct-CLI
                // analogue, so the `/` menu fills once discovery completes instead of
                // staying empty until a manual refetch.
                if !slash_commands.is_empty() {
                    let commands = slash_commands
                        .iter()
                        .map(|c| {
                            agent_client_protocol::schema::v1::AvailableCommand::new(
                                c.name.clone(),
                                c.description.clone().unwrap_or_default(),
                            )
                        })
                        .collect();
                    let _ = runtime
                        .tx
                        .send(AgentStreamEvent::AvailableCommands(AvailableCommandsEventData {
                            commands,
                        }));
                }
                continue;
            }

            // An agent-CONFIRMED mode/model switch: claude's `system/status{permissionMode}`
            // (verified: samples/claude-cli/2.1.227/set_permission_mode/) or codex's
            // `thread/settings/updated`. This is the only honest "it actually took effect"
            // signal — unlike the optimistic override `set_config_option` writes at REQUEST
            // time, which reads straight back and so always reports success. Adopt the
            // confirmed value as the authoritative highlight and re-project the whole
            // snapshot, so the picker stops showing a mode the agent has not applied (codex
            // applies a settings update only from the NEXT turn; verified:
            // samples/codex-cli/0.146.0/schema/v2/ThreadSettingsUpdateParams.json).
            if let SessionEvent::ConfigChanged { mode, model } = &env.event {
                // Hold the same barrier through publication so takeover cannot
                // happen between the successful CAS and the picker update.
                let _commit = lock_acp_session_anchor(&conversation_id).await;
                if anchor_guard.is_revoked() || runtime.revoked.load(Ordering::SeqCst) {
                    continue;
                }
                let persisted_model = model.as_deref().filter(|_| agent_type != AgentType::Antigravity);
                if let Some(repo) = session_repo.as_deref()
                    && let Some(params) = confirmed_config_params(mode.as_deref(), persisted_model)
                    && let Err(error) = anchor_guard
                        .save_runtime_state_locked(repo, &user_id, &conversation_id, params)
                        .await
                {
                    anchor_guard.reject_config_conflict(&runtime.binding, error);
                    continue;
                }
                if let Some(mode) = mode {
                    runtime.set_mode_override(mode.clone());
                }
                if let Some(model) = persisted_model {
                    runtime.set_model_override(model.to_owned());
                }
                // Nothing to re-project until a catalog has landed. The override is still
                // updated, so the next REST read reports the confirmed value.
                if let Some((modes, models)) = runtime.last_catalog() {
                    emit_config_options_snapshot(&modes, &models, &runtime);
                }
                continue;
            }

            // Project a running workflow's roster to the UI. Everything a workflow
            // does after launch arrives ONLY as these task frames, so without this
            // the conversation shows nothing at all for the whole flight.
            for data in update_workflow_cards(
                &mut workflow_cards,
                &tool_name,
                &tool_args,
                &env.event,
                aionui_common::now_ms(),
                &conversation_id,
            ) {
                // Uniform delivery: the per-turn relay consumes this in-turn; the
                // conversation's background stream watcher consumes it between
                // turns (forward + persist), so no pump-side broadcast bypass.
                let _ = runtime.tx.send(AgentStreamEvent::WorkflowProgress(data));
            }
            runtime.set_live_background_tasks(workflow_cards.len() + open_tools.len());

            // Track in-flight workflow/subagent refs so a non-blocking Workflow's
            // intermediate `result` frame does not prematurely terminate the turn.
            // Mirrors `state::background_active`: a ref is in-flight while its status
            // is non-terminal ({PendingInit, Running}); a terminal status
            // ({Interrupted, Completed, Errored, Shutdown}) removes it.
            if let SessionEvent::SubagentUpdate {
                r#ref, status, kind, ..
            } = &env.event
            {
                use aionui_session::{SubagentStatus, SubagentTaskKind};
                match status {
                    SubagentStatus::PendingInit | SubagentStatus::Running => {
                        // Suppression-roster admission is WORKFLOW-ONLY. The multi-result
                        // invariant this roster bets on (launch result suppressed, terminal
                        // result follows completion) is proven ONLY for `local_workflow`
                        // tasks. A background bash (`local_bash`) outlives its turn with NO
                        // later terminal result, so admitting it wedges the turn until the
                        // 15s watchdog (live 2026-07-30: user's `sleep 60 &` cancel hang).
                        // `kind` rides only `task_started`; a kind-less `task_updated`
                        // re-assert therefore can't insert — which also retires the
                        // "task_updated re-inserts a dead ref" oscillation by construction.
                        if matches!(kind, Some(SubagentTaskKind::WorkflowContainer)) {
                            workflow_inflight.insert(r#ref.clone());
                            tracing::debug!(
                                conv_id = %conversation_id,
                                subagent_ref = %r#ref,
                                ?status,
                                inflight = workflow_inflight.len(),
                                "session-pump: workflow container in-flight"
                            );
                        }
                    }
                    terminal @ (SubagentStatus::Interrupted
                    | SubagentStatus::Completed
                    | SubagentStatus::Errored
                    | SubagentStatus::Shutdown) => {
                        workflow_inflight.remove(r#ref);
                        tracing::debug!(
                            conv_id = %conversation_id,
                            subagent_ref = %r#ref,
                            status = ?terminal,
                            inflight = workflow_inflight.len(),
                            "session-pump: subagent terminal"
                        );
                        // The roster just drained while a launch Finish is owed: decide
                        // how the turn ends by HOW the LAST ref drained.
                        //  - `Completed`: keep waiting — after natural completion the
                        //    CLI still sends the terminal `result` (fixture invariant:
                        //    samples/claude-cli/2.1.176 + 2.1.220), and settling here
                        //    would break the relay before the completion message lands.
                        //  - `Interrupted`: the workflow was KILLED (user interrupt).
                        //    No result frame ever follows (verified: samples/claude-cli/
                        //    2.1.220/_all_workflow_interrupt.jsonl — a kill emits only
                        //    task_updated{killed}+task_notification{stopped} per task),
                        //    so the owed Finish must be paid NOW or the relay never
                        //    breaks and `cancelling` never clears.
                        //  - `Errored`/`Shutdown`: whether a result trails is UNSAMPLED;
                        //    settle like `Interrupted` (a hung turn costs more than a
                        //    raced double Finish, which the swallow guard below absorbs)
                        //    and warn so a live capture can pin the real contract.
                        // Keying on the LAST removal (not "any Interrupted seen") is
                        // deliberate: a workflow that survives one killed child still
                        // completes naturally, and its roster drains via `Completed`.
                        if workflow_inflight.is_empty()
                            && finish_suppressed_pending
                            && !matches!(terminal, SubagentStatus::Completed)
                        {
                            if matches!(terminal, SubagentStatus::Interrupted) {
                                tracing::info!(
                                    conv_id = %conversation_id,
                                    "session-pump: workflow interrupted while its launch Finish was suppressed; emitting the owed Finish (cancel drain)"
                                );
                            } else {
                                tracing::warn!(
                                    conv_id = %conversation_id,
                                    status = ?terminal,
                                    "session-pump: workflow drained via unsampled terminal while its launch Finish was suppressed; settling to avoid a hung turn"
                                );
                            }
                            finish_suppressed_pending = false;
                            synthetic_finish_emitted = true;
                            // The kill decided this turn: a later Detached is an
                            // absorbed teardown, not a mid-turn crash (see
                            // `crash_outcome`).
                            terminal_result_seen = true;
                            // The workflow was killed: close its progress card too.
                            // It is NOT in `open_tools` — a Workflow's tool_result
                            // lands at launch — so the drain below cannot reach it.
                            // keep_background=false: the interrupt kills background
                            // tasks silently (no task frames follow), so their
                            // cards must settle NOW or spin forever.
                            for data in settle_workflow_cards(
                                &mut workflow_cards,
                                crate::workflow_progress::CardStatus::Cancelled,
                                false,
                                aionui_common::now_ms(),
                                &conversation_id,
                            ) {
                                let _ = runtime.tx.send(AgentStreamEvent::WorkflowProgress(data));
                            }
                            runtime.set_live_background_tasks(workflow_cards.len());
                            // Same per-turn closure the real terminal arm performs:
                            // close every tool call left open as Canceled BEFORE the
                            // Finish (the relay stops forwarding the turn at Finish).
                            for (call_id, name) in open_tools.drain() {
                                let _ = runtime.tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
                                    started_at: None,
                                    completed_at: None,
                                    call_id,
                                    name,
                                    args: serde_json::Value::Null,
                                    status: ToolCallStatus::Canceled,
                                    input: None,
                                    output: None,
                                    description: None,
                                    parent_call_id: None,
                                }));
                            }
                            tool_output.clear();
                            tool_name.clear();
                            saw_visible_output = false;
                            // Idempotent clean-converge shared with the watchdog kill
                            // path: sets status Finished + broadcasts the Finish that
                            // drives relay break → turn release → `cancelling` cleared.
                            runtime.emit_finish_once();
                        }
                    }
                }
            }

            // Is THIS TurnResult an intermediate (workflow-launch) result whose Finish
            // must be suppressed? True only for a clean (non-error, non-cancel) result
            // that arrives while a workflow is still in flight. An error/cancel result
            // is always honoured as the terminal (the user must see it, and the
            // fixture invariant only covers clean completion ordering).
            let suppress_intermediate_finish = matches!(&env.event, SessionEvent::TurnResult { is_error, outcome, .. }
                if !workflow_inflight.is_empty()
                    && !*is_error
                    && !matches!(outcome, aionui_session::TurnOutcome::Cancelled { .. }));
            if suppress_intermediate_finish {
                tracing::info!(
                    conv_id = %conversation_id,
                    inflight = workflow_inflight.len(),
                    "session-pump: suppressing intermediate workflow-launch Finish (turn stays open until workflow completes)"
                );
            }

            struct TerminalFlushGuard<'a>(&'a SessionRuntime);
            impl<'a> TerminalFlushGuard<'a> {
                fn arm(runtime: &'a SessionRuntime) -> Self {
                    runtime.terminal_flush_pending.store(true, Ordering::SeqCst);
                    Self(runtime)
                }
            }
            impl Drop for TerminalFlushGuard<'_> {
                fn drop(&mut self) {
                    self.0.terminal_flush_pending.store(false, Ordering::SeqCst);
                    self.0.turn_settled_notify.notify_waiters();
                }
            }
            let mut _terminal_flush_guard: Option<TerminalFlushGuard<'_>> = None;

            let saw_visible_output_before_event = saw_visible_output;
            // Drive the coarse status off the turn-boundary events so `status()`
            // reflects running/finished (the app gates the sidebar spinner on it).
            match &env.event {
                SessionEvent::TurnStarted { .. } => {
                    any_turn_activity = true;
                    runtime.set_status(ConversationStatus::Running);
                    // New turn: the prior turn's terminal no longer applies.
                    terminal_result_seen = false;
                    // Per-turn workflow-suppression state must not leak across turns:
                    // a stale in-flight ref (e.g. a `task_updated` re-insert racing a
                    // cancelled workflow's teardown) would re-arm suppression and
                    // swallow THIS turn's Finish. A new turn starts unsuppressed.
                    workflow_inflight.clear();
                    finish_suppressed_pending = false;
                    synthetic_finish_emitted = false;
                }
                // Track the call's open/closed lifecycle. Also remember the name for
                // `stamp_tool_name` — the map was previously never populated, so
                // ToolOutputDelta/ToolResult follow-up frames went out nameless.
                SessionEvent::ToolCall {
                    tool_use_id,
                    name,
                    input,
                    ..
                } => {
                    tool_name.insert(tool_use_id.clone(), name.clone());
                    open_tools.insert(tool_use_id.clone(), name.clone());
                    // Kept for a workflow progress frame to re-send (see `tool_args`).
                    tool_args.insert(tool_use_id.clone(), input.clone());
                    runtime.set_live_background_tasks(workflow_cards.len() + open_tools.len());
                }
                SessionEvent::ToolResult { tool_use_id, .. } => {
                    open_tools.remove(tool_use_id);
                    runtime.set_live_background_tasks(workflow_cards.len() + open_tools.len());
                }
                SessionEvent::Ask { .. } => {
                    // A question marks activity independently of blank-turn output accounting.
                    any_turn_activity = true;
                }
                SessionEvent::TurnResult { .. } | SessionEvent::Detached { .. } if !suppress_intermediate_finish => {
                    _terminal_flush_guard = Some(TerminalFlushGuard::arm(&runtime));
                    // A real (unsuppressed) terminal settles any owed launch Finish —
                    // its own Finish/Error closes the turn.
                    finish_suppressed_pending = false;
                    let keep_background = matches!(
                        &env.event,
                        SessionEvent::TurnResult { is_error: false, outcome, .. }
                            if !matches!(outcome, aionui_session::TurnOutcome::Cancelled { .. })
                    );
                    if keep_background {
                        runtime.any_turn_completed.store(true, Ordering::Relaxed);
                    }
                    if let SessionEvent::TurnResult { is_error, outcome, .. } = &env.event {
                        let finished_normally = !is_error
                            && matches!(
                                outcome,
                                aionui_session::TurnOutcome::EndTurn
                                    | aionui_session::TurnOutcome::Completed {
                                        stop_reason: aionui_session::StopReason::EndTurn,
                                    }
                            );
                        runtime
                            .turn_finished_normally
                            .store(finished_normally, Ordering::SeqCst);
                    }
                    for data in settle_workflow_cards(
                        &mut workflow_cards,
                        crate::workflow_progress::CardStatus::Cancelled,
                        keep_background,
                        aionui_common::now_ms(),
                        &conversation_id,
                    ) {
                        let _ = runtime.tx.send(AgentStreamEvent::WorkflowProgress(data));
                    }
                    // Calls deliberately left running past this turn end (see below);
                    // re-registered after the drain so their late frames still resolve.
                    let mut kept_open: Vec<(String, String)> = Vec::new();
                    for (call_id, name) in open_tools.drain() {
                        if keep_background && is_detached_exec_call(tool_args.get(&call_id)) {
                            tracing::info!(
                                conv_id = %conversation_id,
                                %call_id,
                                tool = %name,
                                "session-pump: leaving detached exec tool call open past turn end"
                            );
                            kept_open.push((call_id, name));
                            continue;
                        }
                        tracing::info!(
                            conv_id = %conversation_id,
                            %call_id,
                            tool = %name,
                            "session-pump: closing tool call left open at turn end as canceled"
                        );
                        let _ = runtime.tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
                            started_at: None,
                            completed_at: None,
                            call_id,
                            name,
                            args: serde_json::Value::Null,
                            status: ToolCallStatus::Canceled,
                            input: None,
                            output: None,
                            description: None,
                            parent_call_id: None,
                        }));
                    }
                    for (call_id, name) in kept_open {
                        open_tools.insert(call_id, name);
                    }
                    // `🔴 #9`: publish the updated background-task + detached-exec count
                    // BEFORE flipping `status` to `Finished` so `collect_idle` / team idle
                    // recheck can NEVER observe `(Finished, live_background_tasks == 0)`
                    // while background work is still running!
                    runtime.set_live_background_tasks(workflow_cards.len() + open_tools.len());
                    let event_stream_gen = runtime.stream_gen_for_turn_gen(env.turn_gen);
                    let newer_stream_started = event_stream_gen > 0 && runtime.current_stream_gen() > event_stream_gen;
                    if !newer_stream_started {
                        runtime.set_status(ConversationStatus::Finished);
                    } else {
                        runtime.refresh_provider_identity_reap();
                        runtime.turn_settled_notify.notify_waiters();
                    }
                    // A terminal TurnResult decided this turn; a later Detached is then
                    // an absorbed teardown, not a mid-turn crash (see `crash_outcome`).
                    if matches!(env.event, SessionEvent::TurnResult { .. }) {
                        terminal_result_seen = true;
                        if env.turn_gen > 0 {
                            settled_turn_gens.insert(env.turn_gen);
                            settled_turn_gens.retain(|&g| g + 64 >= env.turn_gen);
                        }
                    }
                    // Empty-turn (blank-reply) diagnostic, mirroring the ACP path
                    // (agent_session_flow.rs `prompt_outcome_from_stop_reason`): a turn
                    // that reached a CLEAN terminal (`TurnResult{is_error:false}`, not
                    // cancelled) without emitting any user-visible output gets an
                    // informational/warning Tip so the user isn't left with an empty
                    // bubble. `Detached` (process crash) is excluded — that surfaces as a
                    // crash error elsewhere, not a "the model had nothing to say" tip, and
                    // ACP likewise only tips on a completed prompt. An error result is
                    // excluded because it already terminates as `AgentStreamEvent::Error`.
                    if let SessionEvent::TurnResult {
                        is_error: false,
                        outcome,
                        ..
                    } = &env.event
                        && !saw_visible_output
                    {
                        pending_empty_turn_tip = empty_turn_tip(outcome);
                    }
                    // Live tool-output accumulators are per-turn; the authoritative
                    // full output already rode each ToolResult. Drop them so a long
                    // session doesn't retain every turn's stdout — EXCEPT for calls
                    // still open past this turn end (detached exec): their terminal
                    // arrives minutes later and `stamp_tool_name` must still find the
                    // name, or the card re-renders nameless.
                    tool_output.retain(|call_id, _| open_tools.contains_key(call_id));
                    tool_name.retain(|call_id, _| open_tools.contains_key(call_id));
                    // Reset the per-turn visibility flag for the next turn.
                    saw_visible_output = false;
                }
                _ => {}
            }
            if !*pump_shutdown_rx.borrow() && !runtime.revoked.load(Ordering::SeqCst) {
                if let SessionEvent::BackendBound {
                    backend_session_id: Some(bid),
                } = &env.event
                {
                    if anchor_guard
                        .try_bind_session_id(
                            session_repo.as_deref(),
                            &user_id,
                            &conversation_id,
                            bid,
                            Some(&runtime.binding),
                        )
                        .await
                        .is_err()
                    {
                        continue;
                    }
                } else if let Some(repo) = session_repo.as_deref() {
                    let allow_dead_anchor_clear = !saw_visible_output_before_event
                        && !runtime.any_turn_completed.load(Ordering::Relaxed)
                        && matches!(
                            env.event,
                            SessionEvent::TurnResult {
                                outcome: aionui_session::TurnOutcome::ResumeFailed,
                                ..
                            }
                        );
                    let result = persist_side_effects_scoped(
                        repo,
                        &user_id,
                        &conversation_id,
                        &env.event,
                        allow_dead_anchor_clear,
                        &anchor_guard,
                        Some(&runtime.binding),
                    )
                    .await;
                    match result {
                        Ok(true) => {
                            let _ = runtime
                                .tx
                                .send(AgentStreamEvent::Tips(dead_resume_anchor_cleared_tip()));
                        }
                        Ok(false) => {}
                        Err(AnchorBindingError::AnchorCasConflict) => {
                            anchor_guard.mark_revoked_sync();
                            runtime.binding.reject(AnchorBindingError::AnchorCasConflict);
                            if informative_usage(&env.event).is_some() {
                                continue;
                            }
                        }
                        Err(_) => {}
                    }
                }
            }
            // Post-compaction occupancy refresh: claude emits `compact_boundary`
            // whose `post_tokens` omits system prompt + tools (~13x undercount),
            // and the compaction turn's `result` carries zero usage. Dispatch a
            // read-only `QuerySessionInfo { ContextUsage }` (`get_context_usage`)
            // asynchronously so the indicator drops to the true post-compaction
            // level immediately without waiting for the next user turn.
            if matches!(&env.event, SessionEvent::ContextCompacted { .. })
                && !*pump_shutdown_rx.borrow()
                && !runtime.revoked.load(Ordering::SeqCst)
                && let Some(backend) = backend.upgrade()
                && backend.capabilities().supported_commands.query_session_info
            {
                let conv_id = conversation_id.clone();
                tokio::spawn(async move {
                    if let Err(err) = backend
                        .dispatch(Command::QuerySessionInfo {
                            kind: aionui_session::SessionInfoKind::ContextUsage,
                        })
                        .await
                    {
                        tracing::debug!(
                            conv_id = %conv_id,
                            error = %err,
                            "session-pump: post-compaction ContextUsage query failed"
                        );
                    }
                });
            }
            // Usage must ALSO reach the live view directly. claude reports it on the
            // `result` frame, which lands after the relay has already broken on
            // Finish, so the translated frame below would be shouted into an empty
            // room. Broadcasting straight from the pump (session-scoped, still alive)
            // is what turns claude's indicator on without waiting for a reload.
            if let (Some(bus), Some(usage)) = (broadcaster.as_ref(), informative_usage(&env.event)) {
                broadcast_usage_frame(bus.as_ref(), &conversation_id, &user_id, usage.as_ref());
            }
            if let SessionEvent::Detached { exit, redacted_summary } = &env.event {
                let idle_detach = env.turn_gen == 0
                    && last_seen_turn_gen == 0
                    && !any_turn_activity
                    && runtime.current_stream_gen() == 0;
                if idle_detach {
                    tracing::warn!(
                        conv_id = %conversation_id,
                        ?exit,
                        summary = ?redacted_summary,
                        "session-pump: backend detached before any turn; absorbed without terminal"
                    );
                    drop(_terminal_flush_guard);
                    runtime.idle_detached.store(true, Ordering::SeqCst);
                    runtime.mark_reap_on_turn_end();
                    continue;
                }
            }
            let event_stream_gen = runtime.stream_gen_for_turn_gen(env.turn_gen);
            for mut ev in translate_event(env.event, &conversation_id, terminal_result_seen) {
                // Keep the tool name alive across a call's multi-frame lifecycle (see
                // `stamp_tool_name`): the terminal ToolResult frame leaves the name
                // empty, and the upsert-by-call_id persistence would otherwise clobber
                // the row's name to "". Runs before any routing decision below;
                // no-op on non-ToolCall frames (e.g. the suppressed Finish).
                stamp_tool_name(&mut tool_name, &mut ev);
                // While a progress card is LIVE on a tool call, no translated
                // frame may repaint that call terminal. The launching call's own
                // tool_result lands one frame AFTER task_started (verified:
                // claude_2.1.220_background_bash_turn.ndjsonl frames 27→28), and
                // its `completed` status was flipping the card green at 00:00 for
                // the task's whole runtime (live 2026-08-03, the local_agent
                // test). The card's own settle frame carries the real terminal
                // once the task actually ends.
                shield_live_card_status(&workflow_cards, &mut ev);
                // Record whether this turn produced user-visible output, so a clean
                // terminal with none is detected as a blank reply (see the terminal
                // match arm above). Checked against the translated frame so the
                // definition matches the relay's own notion of visible output.
                if event_is_user_visible_output(&ev) {
                    any_turn_activity = true;
                    saw_visible_output = true;
                }
                // The pump already closed this turn with a synthetic Finish (cancel
                // drain above); a real terminal trailing it in the interrupt-vs-
                // completion race must not emit a SECOND Finish — and must not fire
                // the empty-turn Tip below either (the relay already broke; per-turn
                // output accumulators were reset at settlement, so the tip would be
                // spurious).
                if synthetic_finish_emitted && matches!(ev, AgentStreamEvent::Finish(_)) {
                    tracing::info!(
                        conv_id = %conversation_id,
                        "session-pump: swallowing trailing real Finish after synthetic cancel-drain Finish"
                    );
                    continue;
                }
                // Emit the empty-turn diagnostic Tip immediately BEFORE the Finish it
                // was computed for. It MUST precede Finish: the relay breaks the turn on
                // Finish (stream_relay.rs), so a Tips sent afterwards would never be
                // forwarded. `pending_empty_turn_tip` is only ever set on a clean
                // TurnResult, whose translation is exactly one Finish, so this fires once.
                if matches!(ev, AgentStreamEvent::Finish(_))
                    && let Some(tip) = pending_empty_turn_tip.take()
                {
                    let _ = runtime.tx.send(AgentStreamEvent::Tips(tip));
                }
                // Suppress the intermediate workflow-launch Finish: the assistant's
                // reply text already reached the frontend via MessageDelta→Text, so
                // dropping this Finish loses no output — it only keeps the relay open
                // so the workflow's later completion result can still be delivered.
                //
                // Emit a SegmentBreak in its place: the launch reply and the later
                // completion reply are two independent claude outputs, so the relay
                // must close the current text segment here. Otherwise both batches
                // accumulate under one msg_id and the frontend renders them as a
                // single bubble with no separator. SegmentBreak is consumed inside
                // the relay (never forwarded to the WS), so it changes only bubble
                // boundaries, not the wire contract.
                if suppress_intermediate_finish && matches!(ev, AgentStreamEvent::Finish(_)) {
                    // The turn now owes this Finish; the workflow drain (or a later
                    // real terminal) must settle it — see `finish_suppressed_pending`.
                    finish_suppressed_pending = true;
                    let _ = runtime.tx.send(AgentStreamEvent::SegmentBreak);
                    continue;
                }
                // Stamp the CLI session id onto the Finish frame, matching the ACP path
                // which sends Finish{session_id}. The resume anchor rides it to the
                // frontend. (Start is emitted by send_message, already stamped.)
                //
                // NOTE: claude emits its `UsageDelta` a few ms AFTER `TurnResult`
                // (it rides the `result` frame), and the relay stops forwarding a
                // turn the moment it sees this Finish — so the translated
                // AcpContextUsage below is shouted into an empty room and used to
                // leave the context indicator blank. That gap is now closed WITHOUT
                // an end-of-turn barrier: the pump persists every UsageDelta to
                // `context_usage` and broadcasts it directly (see the UsageDelta
                // handling above), both of which outlive the turn.
                if let AgentStreamEvent::Finish(data) = &mut ev
                    && data.session_id.is_none()
                {
                    data.session_id = runtime.session_id();
                }
                // A send error only means no live subscribers — harmless.
                if matches!(ev, AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_)) {
                    SessionRuntime::stamp_event_stream_gen(&mut ev, event_stream_gen);
                    runtime.send_terminal(ev);
                } else {
                    let _ = runtime.tx.send(ev);
                }
            }
        }

        // The event stream ended: the backend (and its process group) is being
        // torn down. Settle every card still open and push the frames NOW —
        // the out-of-turn watcher is still subscribed at this instant and drains
        // buffered frames before it observes the channel close. Without this an
        // idle-kill left cards' stored rows on `running` forever (live
        // 2026-08-04: a load-gate bash's card spun for hours after the reaper
        // removed the task mid-flight).
        for data in settle_workflow_cards(
            &mut workflow_cards,
            crate::workflow_progress::CardStatus::Cancelled,
            false,
            aionui_common::now_ms(),
            &conversation_id,
        ) {
            let _ = runtime.tx.send(AgentStreamEvent::WorkflowProgress(data));
        }
        runtime.set_live_background_tasks(workflow_cards.len());
        runtime.refresh_provider_identity_reap();
        runtime.notify_reap_if_idle();
    })
}

/// Pure decision (FCIS core): does this terminal `TurnResult` prove the stored
/// resume anchor is dead, so the next turn must open Fresh?
///
/// A resume against a backend session the CLI no longer knows fails with a
/// structural error ("No conversation found" / `error_during_execution`), NOT an
/// ordinary tool/turn error (those terminate `is_error:false` or with other text).
/// Classified through the SAME single-source predicate the clean-slate
/// `Orchestrator` uses (`aionui_session::is_unrecoverable_resume_error`), so a
/// backend wording change is fixed in one place. A user-cancelled turn is excluded:
/// claude reports an interrupt as `is_error` with cancel-noise text, but the anchor
/// is still good.
fn is_dead_resume_anchor(event: &SessionEvent) -> bool {
    use aionui_session::{TurnOutcome, is_unrecoverable_resume_error};
    let SessionEvent::TurnResult {
        is_error,
        api_error_status,
        result_text,
        outcome,
        ..
    } = event
    else {
        return false;
    };
    if !is_error || matches!(outcome, TurnOutcome::Cancelled { .. }) {
        return false;
    }
    let reason = aionui_session::ErrorReason::Backend {
        api_error_status: *api_error_status,
        message: result_text.clone(),
    };
    is_unrecoverable_resume_error(&reason)
}

/// Persist the backend-observed session identity + config to `acp_session`, the
/// SAME writes the legacy `AcpSessionSyncService` domain-event consumer performed
/// for the ACP-manager path. Without this the resume anchor
/// (`build_session_instance` GAP #1) and the mode/model precedence source (GAP #2)
/// are never written, so a restart always loses continuity.
#[cfg(test)]
async fn persist_side_effects(
    repo: &dyn IAcpSessionRepository,
    user_id: &str,
    conversation_id: &str,
    event: &SessionEvent,
) {
    let guard = SessionAnchorGuard::new(SessionAnchorOrigin::LegacySnapshot);
    if let SessionEvent::BackendBound {
        backend_session_id: Some(sid),
    } = event
    {
        guard
            .try_bind_session_id(Some(repo), user_id, conversation_id, sid, None)
            .await
            .unwrap();
    } else if let SessionEvent::ConfigChanged { mode, model } = event {
        if let Some(params) = confirmed_config_params(mode.as_deref(), model.as_deref()) {
            guard
                .save_runtime_state(repo, user_id, conversation_id, params)
                .await
                .unwrap();
        }
    } else {
        persist_side_effects_scoped(repo, user_id, conversation_id, event, true, &guard, None)
            .await
            .unwrap();
    }
}

fn confirmed_config_params<'a>(mode: Option<&'a str>, model: Option<&'a str>) -> Option<SaveRuntimeStateParams<'a>> {
    (mode.is_some() || model.is_some()).then_some(SaveRuntimeStateParams {
        current_mode_id: mode.map(Some),
        current_model_id: model.map(Some),
        config_selection: model
            .map(|value| ("model", value))
            .or_else(|| mode.map(|value| ("mode", value))),
        ..Default::default()
    })
}

async fn persist_side_effects_scoped(
    repo: &dyn IAcpSessionRepository,
    user_id: &str,
    conversation_id: &str,
    event: &SessionEvent,
    allow_dead_anchor_clear: bool,
    anchor_guard: &SessionAnchorGuard,
    binding: Option<&BindingPublication>,
) -> Result<bool, AnchorBindingError> {
    if allow_dead_anchor_clear && is_dead_resume_anchor(event) {
        return anchor_guard
            .try_clear_dead_anchor(repo, user_id, conversation_id, binding)
            .await;
    }
    if let Some(usage) = informative_usage(event) {
        persist_context_usage(repo, user_id, conversation_id, usage.as_ref(), anchor_guard).await?;
    }
    Ok(false)
}

/// The single gate on whether an event carries usable context occupancy or
/// usage metadata. Both consumers — the durable snapshot and the live broadcast —
/// consult this so a report is persisted and broadcast consistently.
///
/// - A `UsageDelta` with `total_tokens > 0` updates current context occupancy.
/// - A `UsageDelta` with `total_tokens == 0` is STILL accepted when it carries
///   positive `cost_usd`, positive `context_window`, or non-empty `breakdown`
///   (e.g. ACP `result.usage` after an authoritative `usage_update`, or Turn 1
///   `{ used: 0, size: 1048576 }`, or a multi-tool claude fallback). Downstream
///   merges ONLY the metadata without overwriting an existing non-zero `used`.
/// - All-zero reports with no positive metadata (rejected `/compact`, `/clear`)
///   are dropped so real occupancy survives.
/// - A `SessionInfo { context_usage: Some(cu) }` with `cu.used > 0` (claude
///   post-compaction `get_context_usage` reply) is converted into a `UsageDelta`
///   so the indicator drops immediately to the true system+tools+transcript level.
fn informative_usage(event: &SessionEvent) -> Option<std::borrow::Cow<'_, SessionEvent>> {
    match event {
        SessionEvent::UsageDelta {
            total_tokens,
            cost_usd,
            context_window,
            breakdown,
            ..
        } => {
            let has_cost = cost_usd.is_some_and(|c| c > 0.0);
            let has_window = context_window.is_some_and(|w| w > 0);
            if *total_tokens > 0 || has_cost || has_window || !breakdown.is_empty() {
                Some(std::borrow::Cow::Borrowed(event))
            } else {
                tracing::debug!("usage report carries zero tokens and no metadata; keeping the previous reading");
                None
            }
        }
        SessionEvent::SessionInfo {
            context_usage: Some(cu),
            ..
        } if cu.used > 0 => Some(std::borrow::Cow::Owned(SessionEvent::UsageDelta {
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: cu.used,
            cost_usd: None,
            context_window: (cu.max > 0).then_some(cu.max),
            breakdown: Default::default(),
        })),
        _ => None,
    }
}

/// Broadcast a `UsageDelta` to the conversation's live stream.
///
/// Mirrors `StreamRelay::forward_to_websocket_with_msg_id` exactly — same
/// `message.stream` envelope, same snake_case normalisation — so the frame is
/// indistinguishable from the one the relay emits mid-turn.
///
/// `msg_id`/`turn_id` are empty: a usage report is CONVERSATION-scoped state, and
/// by the time claude's arrives its turn is already closed, so there is no message
/// to attach it to. The indicator reads `data`, keyed by conversation.
///
/// Fires for every backend, which means codex/ACP — whose reports land mid-turn,
/// while the relay is still forwarding — deliver TWO frames: the relay's catch-all
/// (with a real `msg_id`) and this one. Accepted deliberately: the renderer's
/// `setTokenUsage` replaces wholesale, so the duplicate is idempotent, and gating
/// on backend here would trade a harmless repeat for a rule that silently rots the
/// moment another backend starts reporting after its turn ends.
fn broadcast_usage_frame(bus: &dyn EventBroadcaster, conversation_id: &str, user_id: &str, event: &SessionEvent) {
    let Some(frame) = translate_event(event.clone(), conversation_id, false)
        .into_iter()
        .next()
    else {
        return;
    };
    let mut event_data = match serde_json::to_value(&frame) {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(conversation_id, error = %err, "usage broadcast: serialize failed");
            return;
        }
    };
    aionui_common::normalize_keys_to_snake_case(&mut event_data);
    let payload = serde_json::json!({
        "conversation_id": conversation_id,
        "user_id": user_id,
        "msg_id": "",
        "turn_id": "",
        "type": event_data.get("type").cloned().unwrap_or(serde_json::json!("usage")),
        "data": event_data.get("data").cloned().unwrap_or(serde_json::json!({})),
        "hidden": false,
    });
    bus.broadcast(aionui_api_types::WebSocketMessage::new("message.stream", payload));
}

/// Merge one usage report into `acp_session.session_config.runtime.context_usage`.
///
/// Shape is the ACP `UsageUpdate` the frontend already consumes:
/// `{used, size, cost:{amount, currency}}`.
///
/// MERGE, not replace (mirrors the ACP path): `used` always takes the newer value,
/// while `size`/`cost` are only overwritten when the incoming report carries them.
/// codex sends no cost at all and may send `modelContextWindow: null`, so a blind
/// replace would blank a window the previous turn had already established.
async fn persist_context_usage(
    repo: &dyn IAcpSessionRepository,
    user_id: &str,
    conversation_id: &str,
    event: &SessionEvent,
    anchor_guard: &SessionAnchorGuard,
) -> Result<(), AnchorBindingError> {
    let SessionEvent::UsageDelta {
        input_tokens,
        output_tokens,
        total_tokens: used,
        cost_usd,
        context_window,
        breakdown,
    } = event
    else {
        return Ok(());
    };
    let (used, cost_usd, context_window) = (*used, *cost_usd, *context_window);
    let _commit = lock_acp_session_anchor(conversation_id).await;
    let guard = anchor_guard
        .lock_initialized(Some(repo), user_id, conversation_id)
        .await?;
    let ticket = guard.ticket.as_ref().expect("initialized anchor ticket");
    let persisted = repo
        .load_runtime_state_for_user(user_id, conversation_id)
        .await
        .map_err(|error| {
            tracing::warn!(conversation_id, error = %error, "Failed to load context usage");
            AnchorBindingError::Persistence
        })?;
    let mut usage = persisted
        .and_then(|state| state.context_usage_json)
        .and_then(|raw| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw).ok())
        .unwrap_or_default();
    if used > 0 {
        usage.insert("used".into(), serde_json::json!(used));
    }
    if let Some(size) = context_window.filter(|&w| w > 0) {
        usage.insert("size".into(), serde_json::json!(size));
    }
    if let Some(cost) = cost_usd.filter(|&c| c > 0.0) {
        usage.insert("cost".into(), serde_json::json!({ "amount": cost, "currency": "USD" }));
    }
    // The detail line must survive a reload too — the renderer reads `_meta` off
    // the GET /usage snapshot exactly as it does off a live frame. When a new
    // occupancy reading arrives without a breakdown (e.g. post-compaction
    // ContextUsage or an ACP usage_update prior to result.usage), clear stale
    // per-turn breakdown so old cache/thinking counters never stick across turns.
    if !breakdown.is_empty() {
        usage.insert(
            "_meta".into(),
            serde_json::json!({
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "cached_read_tokens": breakdown.cached_read_tokens,
                "cached_write_tokens": breakdown.cached_write_tokens,
                "thought_tokens": breakdown.thought_tokens,
            }),
        );
    } else if used > 0 {
        usage.remove("_meta");
    }
    let json = serde_json::Value::Object(usage).to_string();
    let params = SaveRuntimeStateParams {
        context_usage_json: Some(Some(&json)),
        ..Default::default()
    };
    commit_anchor_write(
        repo,
        user_id,
        conversation_id,
        ticket,
        AcpAnchorWrite::SaveRuntime(params),
    )
    .await
}

/// Extract the picked option id from the confirm `data` payload. The frontend sends
/// either a bare string (the option_id) or an object `{option_id|optionId|value}`.
/// Mirrors the ACP path's `confirm_option_id`.
fn confirm_option_id(data: &serde_json::Value) -> Option<String> {
    match data {
        serde_json::Value::String(v) => Some(v.clone()),
        serde_json::Value::Object(map) => map
            .get("option_id")
            .or_else(|| map.get("optionId"))
            .or_else(|| map.get("value"))
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned),
        _ => None,
    }
}

/// Generic allow / allow-always / reject options for an ordinary tool-approval
/// permission card. `confirm()` maps these option ids back to a `PermissionDecision`.
fn default_permission_options() -> Vec<crate::protocol::events::AcpPermissionOptionData> {
    use crate::protocol::events::{AcpPermissionOptionData, AcpPermissionOptionKind};
    vec![
        AcpPermissionOptionData {
            option_id: PERM_ALLOW.to_owned(),
            name: "Allow".to_owned(),
            kind: AcpPermissionOptionKind::AllowOnce,
            meta: None,
        },
        AcpPermissionOptionData {
            option_id: PERM_ALLOW_ALWAYS.to_owned(),
            name: "Allow Always".to_owned(),
            kind: AcpPermissionOptionKind::AllowAlways,
            meta: None,
        },
        AcpPermissionOptionData {
            option_id: PERM_REJECT.to_owned(),
            name: "Reject".to_owned(),
            kind: AcpPermissionOptionKind::RejectOnce,
            meta: None,
        },
    ]
}

/// Project an AskUserQuestion tool `input` into permission-card options the user can
/// pick. `input` shape (claude, live-captured): `{questions:[{question, header,
/// options:[{label, description}], multiSelect}]}`. The frontend card is single-select
/// (one radio group, one confirm), so we surface the FIRST question's option labels as
/// the choices — `option_id == label` so `confirm()` can pass the picked label straight
/// into `AnswerPermission.selected` (claude keys the answer by label). A multi-question
/// AskUserQuestion degrades to answering the first question (a known single-select
/// frontend limitation — the remaining questions claude silently drops, same as the
/// legacy single-question path). Returns empty when the shape is absent/unparseable, so
/// the caller falls back to allow/deny.
fn ask_user_question_options(
    input: Option<&serde_json::Value>,
) -> Vec<crate::protocol::events::AcpPermissionOptionData> {
    use crate::protocol::events::{AcpPermissionOptionData, AcpPermissionOptionKind};
    let Some(first_q) = input
        .and_then(|i| i.get("questions"))
        .and_then(|q| q.as_array())
        .and_then(|arr| arr.first())
    else {
        return Vec::new();
    };
    let Some(opts) = first_q.get("options").and_then(|o| o.as_array()) else {
        return Vec::new();
    };
    opts.iter()
        .filter_map(|o| o.get("label").and_then(|l| l.as_str()))
        .map(|label| AcpPermissionOptionData {
            // option_id == label: confirm() forwards it as the chosen answer label.
            option_id: label.to_owned(),
            name: label.to_owned(),
            kind: AcpPermissionOptionKind::AllowOnce,
            meta: None,
        })
        .collect()
}

/// Keep a tool's name alive across the multiple `AgentStreamEvent::ToolCall` frames
/// that share one `call_id` over its lifecycle.
///
/// A single tool call surfaces as several frames keyed by the same `call_id`: the
/// initial `ToolCall` (status Running, name known); any codex `ToolOutputDelta`
/// (streamed stdout, name absent on the wire); and the terminal `ToolResult` (the
/// wire `tool_result` block carries only `tool_use_id`, never the name — so
/// `translate_event` leaves it empty). The frontend persists tool_call rows by
/// upsert on `call_id` (`stream_persistence::persist_tool_call`), so a later
/// empty-name frame would OVERWRITE the row's name to `""` and the tool would render
/// nameless.
///
/// This learns the name from the first frame that carries one and stamps it back
/// onto any later empty-name frame for the same `call_id`, mirroring the reference
/// `BackendOutputSink::emit_tool_result`, which re-sends the name on completion.
/// `names` is the pump-local map (cleared per turn); non-`ToolCall` events are inert.
/// Fold one workflow event into its container's ledger, returning any progress
/// frames that should go out now.
///
/// A card is created ONLY for a `local_workflow` container. A background bash's
/// task frames carry a `tool_use_id` belonging to a tool call INSIDE a workflow
/// agent, which never appeared as a `tool_use` on the main stream — keying a card
/// on it would conjure a blank tool card out of nowhere.
/// Keep a live progress card's tool call visually RUNNING against later frames.
///
/// The launching call's own terminal (`tool_result`, or a turn-end Canceled
/// close) arrives while the background task is still going; forwarding its
/// status verbatim repaints the card terminal with nothing left to flip it back
/// — a background task has no mid-flight frames to re-assert itself (unlike a
/// workflow's ~1/s progress stream). Only the status is rewritten: the frame's
/// output (e.g. the task-id text) still flows through.
fn shield_live_card_status(
    cards: &std::collections::HashMap<String, crate::workflow_progress::WorkflowCard>,
    ev: &mut AgentStreamEvent,
) {
    let AgentStreamEvent::ToolCall(data) = ev else {
        return;
    };
    if data.status == ToolCallStatus::Running {
        return;
    }
    if cards.values().any(|c| c.call_id() == data.call_id) {
        data.status = ToolCallStatus::Running;
    }
}

fn update_workflow_cards(
    cards: &mut std::collections::HashMap<String, crate::workflow_progress::WorkflowCard>,
    tool_name: &std::collections::HashMap<String, String>,
    tool_args: &std::collections::HashMap<String, serde_json::Value>,
    event: &SessionEvent,
    now_ms: i64,
    conversation_id: &str,
) -> Vec<crate::protocol::events::WorkflowProgressData> {
    use crate::protocol::events::WorkflowProgressData;
    use crate::workflow_progress::{AgentDetail, CardStatus, WorkflowCard};
    use aionui_session::{SubagentStatus, SubagentTaskKind};

    let mut out = Vec::new();
    match event {
        SessionEvent::SubagentUpdate {
            r#ref,
            status,
            kind,
            parent_ref,
            ..
        } => match status {
            SubagentStatus::PendingInit | SubagentStatus::Running => {
                // Admission: only a DECLARED container (`kind` rides task_started
                // alone) that has not been seen yet.
                if kind.is_none() || cards.contains_key(r#ref) {
                    return out;
                }
                let is_workflow = matches!(kind, Some(SubagentTaskKind::WorkflowContainer));
                let Some(call_id) = parent_ref.clone() else {
                    if is_workflow {
                        // Never seen in any capture; without the launching tool
                        // call's id there is no card to attach progress to.
                        tracing::warn!(
                            conv_id = %conversation_id,
                            task_id = %r#ref,
                            "session-pump: workflow container has no parent tool call; progress will not render"
                        );
                    }
                    return out;
                };
                if is_workflow {
                    let name = tool_name
                        .get(&call_id)
                        .cloned()
                        .unwrap_or_else(|| "Workflow".to_owned());
                    let args = tool_args.get(&call_id).cloned().unwrap_or(serde_json::Value::Null);
                    cards.insert(r#ref.clone(), WorkflowCard::new(call_id.clone(), name, args, now_ms));
                    tracing::info!(
                        conv_id = %conversation_id,
                        task_id = %r#ref,
                        %call_id,
                        "session-pump: workflow progress card opened"
                    );
                } else {
                    // Background bash / background Task subagent. The card is only
                    // opened when the parent is a tool call SEEN ON THE MAIN
                    // STREAM: a workflow-INTERNAL bash also declares `local_bash`,
                    // but its tool_use_id belongs to a call inside a workflow
                    // agent that never surfaced as a main-stream tool_use —
                    // opening a card for it would conjure a blank tool card.
                    // (Main-agent linkage verified: task_started.tool_use_id ==
                    // the main-stream Bash/Agent tool_use id — see the fixture
                    // citations on `CardKind`.)
                    let Some(name) = tool_name.get(&call_id).cloned() else {
                        return out;
                    };
                    let args = tool_args.get(&call_id).cloned().unwrap_or(serde_json::Value::Null);
                    // The launching call's own words for what it started.
                    let desc = args
                        .get("description")
                        .and_then(|v| v.as_str())
                        .or_else(|| args.get("command").and_then(|v| v.as_str()))
                        .map(str::to_string);
                    // A Task subagent (`local_agent`) gets the "subagent" headline;
                    // everything else (`local_bash`, unknown) stays "bg task".
                    let is_agent = matches!(kind, Some(SubagentTaskKind::AgentContainer));
                    let mut card = if is_agent {
                        WorkflowCard::new_subagent(call_id.clone(), name, args, r#ref, desc, now_ms)
                    } else {
                        WorkflowCard::new_background(call_id.clone(), name, args, r#ref, desc, now_ms)
                    };
                    tracing::info!(
                        conv_id = %conversation_id,
                        task_id = %r#ref,
                        %call_id,
                        subagent = is_agent,
                        "session-pump: background task card opened"
                    );
                    // No roster will ever arrive to trigger a first emission, so
                    // the card must emit the moment it opens — this is the frame
                    // that flips the already-completed launching call back to a
                    // live running row.
                    if let Some((card_frame, agents)) = card.take_emission(now_ms, true) {
                        out.push(WorkflowProgressData {
                            card: card_frame,
                            agents,
                            settle_only: false,
                        });
                    }
                    cards.insert(r#ref.clone(), card);
                }
            }
            terminal => {
                let Some(mut card) = cards.remove(r#ref) else {
                    // A terminal for a card THIS pump never opened. Real case
                    // (live 2026-08-04): the conversation was idle-killed while a
                    // background bash kept working; the RESUMED session reported
                    // the task terminal, but the rebuilt pump's ledger was empty —
                    // and the stored row spun forever. Synthesize a STATUS-ONLY
                    // settle keyed to the launching call. `settle_only` makes the
                    // consumers update-only: the same unknown-terminal shape also
                    // fires for workflow-INTERNAL refs that never had a row (the
                    // 2.1.176 capture's inner bashes), and those must stay
                    // invisible.
                    if let Some(call_id) = parent_ref.clone() {
                        let status = match terminal {
                            SubagentStatus::Completed => crate::protocol::events::ToolCallStatus::Completed,
                            SubagentStatus::Errored => crate::protocol::events::ToolCallStatus::Error,
                            _ => crate::protocol::events::ToolCallStatus::Canceled,
                        };
                        tracing::info!(
                            conv_id = %conversation_id,
                            task_id = %r#ref,
                            %call_id,
                            ?status,
                            "session-pump: terminal for unknown card — emitting status-only settle"
                        );
                        out.push(WorkflowProgressData {
                            card: crate::protocol::events::ToolCallEventData {
                                started_at: None,
                                completed_at: None,
                                call_id,
                                // Empty name / null args are SKIPPED at
                                // serialization, so the stored row keeps its own.
                                name: String::new(),
                                args: serde_json::Value::Null,
                                status,
                                input: None,
                                output: None,
                                description: None,
                                parent_call_id: None,
                            },
                            agents: Vec::new(),
                            settle_only: true,
                        });
                    }
                    return out;
                };
                let status = match terminal {
                    SubagentStatus::Completed => CardStatus::Completed,
                    SubagentStatus::Errored => CardStatus::Errored,
                    _ => CardStatus::Cancelled,
                };
                card.settle(status);
                tracing::info!(
                    conv_id = %conversation_id,
                    task_id = %r#ref,
                    call_id = %card.call_id(),
                    ?status,
                    agents = card.agent_count(),
                    elapsed_ms = card.elapsed_ms(now_ms),
                    "session-pump: workflow progress card settled"
                );
                if let Some((card, agents)) = card.take_emission(now_ms, true) {
                    out.push(WorkflowProgressData {
                        card,
                        agents,
                        settle_only: false,
                    });
                }
            }
        },
        SessionEvent::SubagentDetail {
            r#ref,
            parent_ref,
            label,
            loop_state,
            model,
            tokens,
            tool_calls,
            last_tool_name,
            phase_index,
            phase_title,
            last_tool_summary,
            duration_ms,
        } => {
            // parent_ref is the container task_id; a detail for an unknown container
            // has no card (e.g. it arrived after settlement).
            let Some(card) = parent_ref.as_ref().and_then(|t| cards.get_mut(t)) else {
                return out;
            };
            let forced = card.upsert_agent(
                r#ref,
                AgentDetail {
                    label: label.clone(),
                    phase_index: *phase_index,
                    phase_title: phase_title.clone(),
                    model: model.clone(),
                    loop_state: *loop_state,
                    tokens: *tokens,
                    tool_calls: *tool_calls,
                    last_tool_name: last_tool_name.clone(),
                    last_tool_summary: last_tool_summary.clone(),
                    duration_ms: *duration_ms,
                },
            );
            if let Some((card, agents)) = card.take_emission(now_ms, forced) {
                out.push(WorkflowProgressData {
                    card,
                    agents,
                    settle_only: false,
                });
            }
        }
        SessionEvent::WorkflowPhase { task_id, index, title } => {
            let Some(card) = cards.get_mut(task_id) else {
                return out;
            };
            let forced = card.declare_phase(*index, title.clone());
            if let Some((card, agents)) = card.take_emission(now_ms, forced) {
                out.push(WorkflowProgressData {
                    card,
                    agents,
                    settle_only: false,
                });
            }
        }
        _ => {}
    }
    out
}

/// Close out every open workflow card, e.g. because the turn is ending or the
/// backend died.
///
/// The companion to the `open_tools` drain at each terminal — and NOT covered by
/// it: a Workflow's `tool_result` arrives at LAUNCH, so its call left `open_tools`
/// long ago. Without this a killed or crashed workflow leaves its container card
/// and every agent row spinning forever, and `hasRunningToolMessages` keeps the
/// conversation's running indicator lit with nothing left to clear it.
/// Does this tool call's recorded arguments identify a codex command that runs
/// DETACHED from the prompt turn?
///
/// codex's `unified_exec` starts the process in a PTY with a background exit
/// watcher, so the model may finish its turn long before the command's own
/// completion item arrives. The item carries that provenance verbatim in
/// `source: "unifiedExecStartup"` (a codex wire field passed through by
/// `codex_conn`, live-captured 0.145.0); `unifiedExecInteraction` is the
/// follow-up interaction shape of the same family.
fn is_detached_exec_call(args: Option<&serde_json::Value>) -> bool {
    args.and_then(|v| v.get("source"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|s| s.starts_with("unifiedExec"))
}

fn settle_workflow_cards(
    cards: &mut std::collections::HashMap<String, crate::workflow_progress::WorkflowCard>,
    status: crate::workflow_progress::CardStatus,
    // Background tasks legitimately OUTLIVE their turn (that is their whole
    // point, and #732 made sure they no longer hold the turn open), so a clean
    // turn end must NOT settle them — they settle on their own task_notification.
    // A cancelled/errored turn or a dead process settles everything: after an
    // interrupt the CLI emits no task frames for a plain background bash
    // (samples/claude-cli/2.1.220/_all_workflow_interrupt.jsonl, per #732), so
    // waiting for a notification that never comes would strand the card spinning.
    keep_background: bool,
    now_ms: i64,
    conversation_id: &str,
) -> Vec<crate::protocol::events::WorkflowProgressData> {
    use crate::protocol::events::WorkflowProgressData;
    let doomed: Vec<String> = cards
        .iter()
        .filter(|(_, c)| !(keep_background && c.is_background()))
        .map(|(k, _)| k.clone())
        .collect();
    if doomed.is_empty() {
        return Vec::new();
    }
    tracing::info!(
        conv_id = %conversation_id,
        open_cards = doomed.len(),
        kept_background = cards.len() - doomed.len(),
        ?status,
        "session-pump: settling workflow progress cards at turn end"
    );
    doomed
        .into_iter()
        .filter_map(|k| {
            let mut card = cards.remove(&k)?;
            card.settle(status);
            card.take_emission(now_ms, true)
                .map(|(card, agents)| WorkflowProgressData {
                    card,
                    agents,
                    settle_only: false,
                })
        })
        .collect()
}

fn stamp_tool_name(names: &mut std::collections::HashMap<String, String>, ev: &mut AgentStreamEvent) {
    let AgentStreamEvent::ToolCall(data) = ev else {
        return;
    };
    if data.name.is_empty() {
        if let Some(known) = names.get(&data.call_id) {
            data.name = known.clone();
        }
    } else {
        names.insert(data.call_id.clone(), data.name.clone());
    }
}

/// Translate one clean-slate `SessionEvent` into zero or more origin
/// `AgentStreamEvent`s. The fold SHAPE mirrors the clean-slate TurnFinalizer, but
/// the output targets origin's `AgentStreamEvent` enum instead of `ConvDomainEvent`.
/// Whether a translated stream event represents user-visible turn output —
/// anything that renders in chat. Mirrors the ACP path's
/// `event_is_user_visible_output` (agent_session_flow.rs) so the direct-CLI
/// empty-turn detection uses the same definition of "the turn said something".
fn event_is_user_visible_output(event: &AgentStreamEvent) -> bool {
    matches!(
        event,
        AgentStreamEvent::Text(_)
            | AgentStreamEvent::Thinking(_)
            | AgentStreamEvent::ToolCall(_)
            | AgentStreamEvent::AcpToolCall(_)
            | AgentStreamEvent::ToolGroup(_)
            | AgentStreamEvent::Plan(_)
            | AgentStreamEvent::Permission(_)
            | AgentStreamEvent::AcpPermission(_)
    )
    // Deliberately absent: WorkflowProgress. It is an out-of-band refresh of a
    // card the turn already produced, not the turn saying something — counting it
    // would suppress the blank-reply tip on a turn that only launched a workflow
    // and then said nothing.
}

/// Build the empty-turn diagnostic Tip for a clean terminal that produced no
/// user-visible output, mirroring the ACP path (agent_session_flow.rs:388-448):
/// a normal `EndTurn` is an informational "no reply" note; any other stop reason
/// (truncation / refusal / failure) is a warning naming the cause. Codes match
/// the `conversation.agentTip.codes.*` i18n keys the frontend `MessageTips`
/// renderer localizes. Cancelled is `None` (never a blank-reply; the caller also
/// guards it) so a user interrupt never surfaces a spurious tip.
fn empty_turn_tip(outcome: &aionui_session::TurnOutcome) -> Option<TipsEventData> {
    use aionui_session::{StopReason, TruncationKind, TurnOutcome};
    let (tip_type, code) = match outcome {
        TurnOutcome::EndTurn
        | TurnOutcome::Completed {
            stop_reason: StopReason::EndTurn,
        } => (TipType::Info, "ACP_EMPTY_TURN"),
        TurnOutcome::Completed {
            stop_reason: StopReason::Truncated(TruncationKind::MaxTokens),
        } => (TipType::Warning, "ACP_EMPTY_TURN_MAX_TOKENS"),
        TurnOutcome::Completed {
            stop_reason: StopReason::Truncated(TruncationKind::MaxTurns),
        } => (TipType::Warning, "ACP_EMPTY_TURN_MAX_TURN_REQUESTS"),
        TurnOutcome::Completed {
            stop_reason: StopReason::Refused { .. },
        } => (TipType::Warning, "ACP_EMPTY_TURN_REFUSAL"),
        // Other truncation kinds (context window / budget / bare wire-end) and a
        // clean `Failed` have no dedicated ACP code — surface the generic warning
        // so the user still sees "the turn ended without a reply" with a hint.
        TurnOutcome::Completed { .. }
        | TurnOutcome::Failed
        | TurnOutcome::CountedFailure { .. }
        | TurnOutcome::ModelRejected
        | TurnOutcome::ResumeFailed
        | TurnOutcome::Disconnected { .. } => (TipType::Warning, "ACP_EMPTY_TURN"),
        TurnOutcome::Cancelled { .. } => return None,
    };
    Some(TipsEventData {
        content: String::new(),
        tip_type,
        code: Some(code.to_owned()),
        params: None,
        supersedes_key: None,
    })
}

fn disconnected_stream_error(
    exit: Option<aionui_session::ExitStatusLite>,
    summary: Option<String>,
) -> aionui_api_types::AgentStreamErrorData {
    let error = crate::protocol::error::AcpError::Disconnected {
        exit_code: exit.and_then(|status| status.code),
        signal: exit.and_then(|status| status.signal).map(|signal| signal.to_string()),
        stderr: summary.clone().unwrap_or_default(),
    };
    let mut frame = AgentSendError::from_agent_error(AgentError::Acp(error)).into_stream_error();
    if let Some(summary) = summary.filter(|summary| !summary.trim().is_empty()) {
        frame.message = format!("{}: {summary}", frame.message);
    }
    frame
}

/// `terminal_result_seen`: did the current turn already reach a terminal
/// `TurnResult`? Only consulted for `Detached` — it lets this stateless fn
/// replicate the reducer's `crash_outcome` guard (a Detached AFTER the turn's
/// result is an absorbed teardown, not a crash). Immaterial for every other arm.
fn translate_event(event: SessionEvent, conversation_id: &str, terminal_result_seen: bool) -> Vec<AgentStreamEvent> {
    match event {
        // NOTE: the Start lifecycle frame is emitted by `send_message` (before
        // dispatch), mirroring the ACP path which emits Start right before prompt().
        // The backend's own turn-start signals — claude/codex `PromptAccepted`
        // (arrives AFTER the first text delta) and the orchestrator-lowered
        // `TurnStarted` (never reaches this stream) — are therefore NOT re-projected
        // to Start here, or the frontend would see a late/duplicate turn boundary.
        SessionEvent::PromptAccepted { .. } | SessionEvent::TurnStarted { .. } => Vec::new(),
        // Fork anchoring: forward the backend's own turn id as an internal-only
        // relay frame so message rows persisted during this turn carry it
        // (`messages.backend_turn_id`). Never reaches the WebSocket.
        SessionEvent::BackendTurnBound { backend_turn_id } => {
            vec![AgentStreamEvent::BackendTurnBound(backend_turn_id)]
        }
        // Context compaction milestone: forward as an internal-only relay frame
        // so StreamRelay / team governance count real compactions without
        // injecting noise into the chat WebSocket stream.
        SessionEvent::ContextCompacted {
            trigger,
            pre_tokens,
            post_tokens,
        } => {
            vec![AgentStreamEvent::ContextCompacted(ContextCompactedEventData {
                trigger,
                pre_tokens,
                post_tokens,
            })]
        }
        SessionEvent::MessageDelta { text, .. } => {
            vec![AgentStreamEvent::Text(TextEventData { content: text })]
        }
        SessionEvent::ThoughtDelta { text, .. } => {
            vec![AgentStreamEvent::Thinking(ThinkingEventData {
                content: text,
                subject: None,
                duration: None,
                status: Some("thinking".into()),
            })]
        }
        SessionEvent::ToolCall {
            tool_use_id,
            name,
            input,
            parent_tool_use_id,
            ..
        } => {
            vec![AgentStreamEvent::ToolCall(ToolCallEventData {
                started_at: None,
                completed_at: None,
                call_id: tool_use_id,
                name,
                args: input.clone(),
                status: ToolCallStatus::Running,
                input: Some(input),
                output: None,
                description: None,
                // Subagent attribution (009 H5): persisted onto the row so the
                // frontend can group a subagent's steps under its Task call.
                parent_call_id: parent_tool_use_id,
            })]
        }
        SessionEvent::ToolResult {
            tool_use_id,
            is_error,
            content,
            parent_tool_use_id,
            ..
        } => {
            let output = tool_result_text(&content);
            let locations: Vec<_> = content
                .iter()
                .filter_map(|item| match item {
                    ToolResultContent::FilePath {
                        path,
                        old_text: None,
                        new_text: None,
                        ..
                    } => Some(path),
                    _ => None,
                })
                .collect();
            vec![AgentStreamEvent::ToolCall(ToolCallEventData {
                started_at: None,
                completed_at: None,
                call_id: tool_use_id,
                name: String::new(),
                args: serde_json::Value::Null,
                status: if is_error {
                    ToolCallStatus::Error
                } else {
                    ToolCallStatus::Completed
                },
                input: (!locations.is_empty()).then(|| serde_json::json!({ "locations": locations })),
                output,
                description: None,
                parent_call_id: parent_tool_use_id,
            })]
        }
        SessionEvent::TurnResult {
            is_error,
            api_error_status,
            result_text,
            outcome,
            ..
        } => {
            // A user-cancelled turn is NOT an error: claude reports its interrupt as an
            // is_error result (e.g. `error_during_execution` / an aborted-tool
            // diagnostic), but the user asked for it — so a cancel ends with a plain
            // Finish, no error (the origin frontend lacks the clean-slate cancel-noise
            // suppression, so we suppress at the source).
            if let aionui_session::TurnOutcome::Disconnected { exit } = outcome {
                let mut error = disconnected_stream_error(exit, (!result_text.is_empty()).then_some(result_text));
                error.antigravity_attempt = Some(AntigravityAttemptFailure {
                    inner_attempts: InnerAttemptCount::Unknown,
                    transient_503: false,
                });
                return vec![AgentStreamEvent::Error(error)];
            }
            if outcome == aionui_session::TurnOutcome::ModelRejected {
                return vec![AgentStreamEvent::Error(
                    AgentSendError::model_rejected(result_text).into_stream_error(),
                )];
            }
            if let aionui_session::TurnOutcome::CountedFailure { inner_attempts } = outcome {
                let mut error = if api_error_status == Some(503) {
                    AgentSendError::antigravity_503(result_text, inner_attempts).into_stream_error()
                } else {
                    AgentSendError::from_agent_error(AgentError::bad_gateway(result_text)).into_stream_error()
                };
                error.antigravity_attempt = Some(AntigravityAttemptFailure {
                    inner_attempts,
                    transient_503: api_error_status == Some(503),
                });
                return vec![AgentStreamEvent::Error(error)];
            }
            let is_cancel = matches!(outcome, aionui_session::TurnOutcome::Cancelled { .. });
            if is_error && !is_cancel && !result_text.trim().is_empty() {
                // A genuine turn error terminates as AgentStreamEvent::Error carrying the
                // FULL origin error model (code / ownership / retryable /
                // feedback_recommended), NOT a plain Tips. The relay reads
                // Error{code,retryable} to drive auto-replay + error classification
                // (stream_relay::terminal_from_event) and the frontend renders ownership/
                // feedback from it; a Tips carries none of that and is not even seen as a
                // terminal. Classify the result text through the SAME path the ACP empty-
                // turn error uses (AgentError::bad_gateway → classify_upstream_detail), so
                // provider/billing/rate-limit/lifecycle errors are categorized identically.
                // Error IS the terminal (relay breaks on it), so we do NOT also emit Finish.
                let stream_error =
                    AgentSendError::from_agent_error(AgentError::bad_gateway(result_text)).into_stream_error();
                return vec![AgentStreamEvent::Error(stream_error)];
            }
            vec![AgentStreamEvent::Finish(FinishEventData::default())]
        }
        SessionEvent::Detached { exit, redacted_summary } => {
            // A process exit is only an ERROR when it is a genuine mid-turn crash.
            // Classify it EXACTLY as the clean-slate reducer's `crash_outcome` does
            // (the pump consumes raw pre-reducer events, so it must replicate that
            // pure fn rather than inherit its verdict):
            //   - terminal result already seen this turn → absorbed teardown (I10);
            //   - clean exit-0, no result → EmptyTurn-class (a blank turn, not a
            //     crash) — the empty-turn Tip already rode the status match above;
            //   - signal / non-zero / unknown(None) exit, no result → CRASH.
            // Only the crash case surfaces as an error; the rest end with a plain
            // Finish (behaviour-preserving). This restores the legacy ACP path's
            // `AcpError::Disconnected → UserAgentDisconnected` terminal that the
            // direct-CLI bridge previously dropped: a CLI that dies mid-reply used
            // to render as a normal (empty) completion instead of a "disconnected,
            // reconnect" error card.
            match aionui_session::crash_outcome(terminal_result_seen, exit) {
                aionui_session::Outcome::Crashed => {
                    // Route through the SAME classifier legacy used, so the frontend
                    // gets the identical code/ownership/retryable/resolution. The
                    // allowlisted `redacted_summary` (already stripped of secrets at
                    // the backend boundary) rides the error message as the user-facing
                    // reason — mirroring `CloseReason::ProcessExited: {summary}`;
                    // without it the card shows only a bare exit code.
                    vec![AgentStreamEvent::Error(disconnected_stream_error(
                        exit,
                        redacted_summary,
                    ))]
                }
                aionui_session::Outcome::CleanNoResult | aionui_session::Outcome::FollowResult => {
                    vec![AgentStreamEvent::Finish(FinishEventData::default())]
                }
            }
        }
        // Interactive tool approval: surface as an AcpPermission Request so the
        // frontend renders the allow/deny card. The `tool_call_id` MUST equal the
        // `request_id` — `SessionAgentTask::confirm` dispatches `AnswerPermission`
        // keyed on the same id (the frontend echoes the `call_id` it received here).
        // `input` (the raised tool's raw input — a Bash `command`, AskUserQuestion
        // `{questions:[…]}`) rides as `raw_input` so the card can show the approver
        // what they are approving (AionUi issue #3779); the generic
        // `Approved`/`Denied` options let the reducer + card render.
        SessionEvent::Permission {
            request_id,
            tool_name,
            input,
            ..
        } => {
            // The frontend permission card renders whatever `options[]` we send as the
            // selectable choices (MessageAcpPermission maps each to a radio). So the
            // options MUST reflect what the user is actually choosing between:
            //   - AskUserQuestion → the question's own options (labels), so the user
            //     answers the question. `confirm()` maps the picked label to the
            //     AnswerPermission `selected` (claude keys the answer by it).
            //   - any other tool approval → generic Allow / Allow Always / Reject.
            // (Before, EVERY permission — including AskUserQuestion — was hard-coded to
            // allow/deny, so a question rendered as an allow/deny card. TIO: the question
            // content in `input` is user-facing, not a sensitive tool body.)
            let is_ask = tool_name.as_deref() == Some("AskUserQuestion");
            let options = if is_ask {
                ask_user_question_options(input.as_ref())
            } else {
                Vec::new()
            };
            let options = if options.is_empty() {
                default_permission_options()
            } else {
                options
            };
            vec![AgentStreamEvent::AcpPermission(
                crate::protocol::events::AcpPermissionEventData::Request(
                    crate::protocol::events::AcpPermissionRequestData {
                        session_id: conversation_id.to_owned(),
                        tool_call: crate::protocol::events::AcpPermissionToolCall {
                            tool_call_id: request_id,
                            status: None,
                            title: tool_name,
                            kind: None,
                            raw_input: input,
                            raw_output: None,
                            content: None,
                            locations: None,
                            meta: None,
                        },
                        options,
                        meta: None,
                    },
                ),
            )]
        }
        // Structured question (claude AskUserQuestion) → its own `ask` frame; the
        // frontend renders a multi-question card and answers via confirm with the
        // full per-question set. Deliberately NOT projected into AcpPermission
        // options anymore — that flattening dropped every question after the first
        // (the reason the tool was disabled at spawn until 2026-08-04).
        SessionEvent::Ask { request_id, questions } => {
            vec![AgentStreamEvent::Ask(serde_json::json!({
                "session_id": conversation_id,
                "request_id": request_id,
                "questions": questions,
            }))]
        }
        // The FSM counter side is handled by the reducer; the frontend closes the
        // card on its own answer. A cross-client "someone else answered" push is a
        // follow-up (the recovery REST path re-lists open asks on reload).
        SessionEvent::AskResolved { .. } => Vec::new(),
        // Per-turn usage/cost → the AcpContextUsage passthrough frame the frontend
        // usage indicator reads (shape: cumulative token counters).
        SessionEvent::UsageDelta {
            input_tokens,
            output_tokens,
            total_tokens,
            cost_usd,
            context_window,
            breakdown,
        } => {
            // The frontend ContextUsageIndicator reads `used` (tokens consumed) and,
            // optionally, `size` (context window) + `cost` — the exact shape the ACP
            // path forwards (the claude-agent-acp SDK's UsageUpdate: {used, size,
            // cost:{amount,currency}}). Emitting the raw {input_tokens,…} shape left
            // the indicator blank (no `used` key).
            //
            // `used` = total_tokens, which BOTH direct backends compute as current
            // context occupancy, not a per-turn delta: codex reports `last.totalTokens`
            // (its `inputTokens` already includes the cached part) and claude's
            // adapter sums input + output + both cache buckets. The cumulative
            // counters (codex `total.*`) are deliberately NOT used — they outgrow the
            // window on a long session.
            //
            // `size` is emitted only when the backend reported a window; the frontend
            // guards `if size>0`, so `None` degrades to a counter with no percentage.
            let mut usage = serde_json::Map::new();
            if total_tokens > 0 {
                usage.insert("used".into(), serde_json::json!(total_tokens));
            }
            if let Some(size) = context_window.filter(|&w| w > 0) {
                usage.insert("size".into(), serde_json::json!(size));
            }
            // Per-turn detail line ("input · output · cache read · thinking").
            // The renderer reads these five keys out of `_meta` (AionUi
            // useAcpMessage.ts `BREAKDOWN_KEYS`) and drops the line when none are
            // present — so a backend that reports nothing simply has no line,
            // rather than a row of zeros.
            if !breakdown.is_empty() {
                usage.insert(
                    "_meta".into(),
                    serde_json::json!({
                        "input_tokens": input_tokens,
                        "output_tokens": output_tokens,
                        "cached_read_tokens": breakdown.cached_read_tokens,
                        "cached_write_tokens": breakdown.cached_write_tokens,
                        "thought_tokens": breakdown.thought_tokens,
                    }),
                );
            }
            if let Some(cost) = cost_usd.filter(|&c| c > 0.0) {
                usage.insert("cost".into(), serde_json::json!({ "amount": cost, "currency": "USD" }));
            }
            if usage.is_empty() {
                return Vec::new();
            }
            // Keep the raw counters too (harmless extra keys) for any richer consumer.
            usage.insert("input_tokens".into(), serde_json::json!(input_tokens));
            usage.insert("output_tokens".into(), serde_json::json!(output_tokens));
            vec![AgentStreamEvent::AcpContextUsage(serde_json::Value::Object(usage))]
        }
        SessionEvent::SessionInfo {
            context_usage: Some(cu),
            ..
        } if cu.used > 0 => {
            let mut usage = serde_json::Map::new();
            usage.insert("used".into(), serde_json::json!(cu.used));
            if cu.max > 0 {
                usage.insert("size".into(), serde_json::json!(cu.max));
            }
            vec![AgentStreamEvent::AcpContextUsage(serde_json::Value::Object(usage))]
        }
        // Nothing HERE, because this function is stateless: the current-value highlight
        // lives in the runtime's overrides, so all `translate_event` could build is a
        // mode-only frame — and the frontend REPLACES its whole snapshot on
        // `acp_config_option`, which would wipe the sibling model/effort pickers.
        //
        // The confirmation is surfaced by the EVENT PUMP instead, which holds the runtime
        // and re-projects the full snapshot (`emit_config_options_snapshot`). Persisting
        // the selection is handled separately by `persist_side_effects`.
        SessionEvent::ConfigChanged { .. } => Vec::new(),
        // Handled earlier in the pump (needs runtime overrides for the current-value
        // highlight; projected to an AcpConfigOption frame there). Never reaches this
        // stateless translator, but the match is total so give it an explicit no-op arm.
        SessionEvent::CatalogUpdated { .. } => Vec::new(),
        // Live plan / to-do snapshot (codex `turn/plan/updated`; claude never emits it).
        // origin has `AgentStreamEvent::Plan` + a `MessagePlan` renderer that reads
        // `entries[].content` + `entries[].status` where status is snake_case
        // (`pending`/`in_progress`/`completed`). Our `PlanStatus` serializes PascalCase,
        // so map it to the frontend contract explicitly rather than serde-dumping the
        // struct (a raw dump would send `Completed` and the card would never tick).
        SessionEvent::Plan { entries, .. } => {
            let entries: Vec<serde_json::Value> = entries
                .iter()
                .map(|e| {
                    let status = match e.status {
                        aionui_session::PlanStatus::Pending => "pending",
                        aionui_session::PlanStatus::InProgress => "in_progress",
                        aionui_session::PlanStatus::Completed => "completed",
                    };
                    serde_json::json!({ "content": e.content, "status": status })
                })
                .collect();
            vec![AgentStreamEvent::Plan(
                crate::protocol::events::session_updates::PlanEventData {
                    session_id: None,
                    entries,
                },
            )]
        }
        // Out-of-turn advisory (codex `warning`/`guardianWarning`/`configWarning`/
        // `deprecationNotice`; claude a rejected mode/model/effort set surfaced by
        // `sniff_set_config_reject`). Both backends emit `Notice` *specifically so a
        // failed/advisory event is VISIBLE instead of silently dropped* — re-dropping it
        // here would re-introduce exactly the silent-degradation the backends were coded
        // to avoid (e.g. a rejected effort switch would look like it succeeded). Surface
        // it as a `Tips` frame — the one advisory frame the origin frontend already
        // renders (`MessageTips`, warning/info styling). NOTE: origin's `useAcpMessage`
        // has no explicit `tips` case, so a `tips` frame lands in its `default:` arm,
        // which is benign for display (it renders via `mergeLiveMessage`) but also calls
        // `setRunning(true)`. That is acceptable here: a Notice only arrives mid/around a
        // turn that is already running (or immediately re-settled by the turn's terminal
        // Finish), so it does not manufacture a spurious idle timer the way a config frame
        // would. `NoticeLevel` has only Info/Warning (no Error tier), matching TipType.
        SessionEvent::Notice {
            level,
            message,
            localized,
            supersedes_key,
        } => {
            let tip_type = match level {
                aionui_session::NoticeLevel::Info => TipType::Info,
                aionui_session::NoticeLevel::Warning => TipType::Warning,
            };
            // `content` stays the English text even when a code travels with it:
            // the frontend passes it as i18next's `defaultValue`, so a locale
            // that has not translated the key yet shows real prose instead of a
            // raw key.
            let (code, params) = match localized {
                Some(l) => (Some(l.code), Some(serde_json::Value::Object(l.params))),
                None => (None, None),
            };
            vec![AgentStreamEvent::Tips(TipsEventData {
                content: message,
                tip_type,
                code,
                params,
                supersedes_key,
            })]
        }
        // Agent-generated session title (claude generate_session_title, spec
        // 2026-08-04). Reuse the ACP session_info_update event shape so the
        // StreamRelay's name_source-guarded consumer handles both paths
        // identically (translate.rs emits the same frame for real ACP agents).
        SessionEvent::SessionTitle { title } => {
            vec![AgentStreamEvent::AcpSessionInfo(serde_json::json!({ "title": title }))]
        }
        // Mid-turn interjection (Task 3): lower the claude command_lifecycle echo
        // to an internal-only stream frame so the conversation layer's
        // BackgroundStreamWatcher can tell an agent-started turn that SERVES a
        // user message (claim it) from a pure background continuation (leave it
        // unclaimed). Consumed inside the relay/watcher, never forwarded to the
        // WebSocket.
        SessionEvent::MessageLifecycle { client_msg_id, phase } => {
            vec![AgentStreamEvent::MessageLifecycle(
                crate::protocol::events::MessageLifecycleData { client_msg_id, phase },
            )]
        }
        SessionEvent::AdapterSpecific { ref tag, .. } if tag == "acp_permission:auto_approved" => {
            vec![AgentStreamEvent::AcpDialectSignal(
                crate::protocol::events::AcpDialectSignalData {
                    kind: crate::protocol::events::AcpDialectSignalKind::AutoApprovedPermission,
                },
            )]
        }
        // Events with no origin-side counterpart (or purely internal) are dropped.
        // Cancel folds into the Finish emitted by the resulting terminal; Heartbeat,
        // PromptAccepted, Snapshot, Lagged, item lifecycle, subagent/rewound/etc. are
        // not part of origin's AgentStreamEvent vocabulary. codex ToolOutputDelta /
        // TurnDiffUpdated / SubagentUpdate are also dropped for now — separate
        // follow-ups (each needs its own origin frame + renderer verification).
        _ => Vec::new(),
    }
}

/// Flatten a tool result's content parts into a single text string for the
/// `ToolCallEventData.output` field (origin renders that).
fn tool_result_text(content: &[ToolResultContent]) -> Option<String> {
    let mut buf = String::new();
    for part in content {
        if let ToolResultContent::Text(t) = part {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(t);
        }
    }
    if buf.is_empty() { None } else { Some(buf) }
}

#[cfg(test)]
mod build_mapping_tests {
    //! Ported from clean-slate `session_runtime::tests` (the `spec_and_config` +
    //! `catalog_partial_from_caps` + `codex_sandbox`/`approval` + `session_server_to_spec`
    //! suite), adapted to the port's decomposed `spec_mode_model` inputs (AcpBuildExtra +
    //! PersistedSessionState) instead of a `ConversationRow`. Same assertions.
    use super::*;
    use crate::shared_kernel::{ModeId, ModelId};
    use aionui_session::SessionSpec;

    fn snapshot_with_effort(effort: &str) -> PersistedSessionState {
        let mut s = PersistedSessionState::default();
        s.config_selections.insert(
            crate::shared_kernel::ConfigKey::new(EFFORT_CONFIG_KEY),
            crate::shared_kernel::ConfigValue::new(effort),
        );
        s
    }

    fn extra_with_thought_level(level: Option<&str>) -> aionui_api_types::AcpBuildExtra {
        aionui_api_types::AcpBuildExtra {
            backend: Some("codex".into()),
            thought_level: level.map(str::to_owned),
            ..Default::default()
        }
    }

    /// The claude cost ledger's app-restart seed: the persisted cumulative cost
    /// must map into `SessionConfig.initial_cost_usd` — but ONLY a USD figure
    /// (claude's own counter is USD; a foreign-currency figure persisted by some
    /// other path must not be silently added to it).
    #[test]
    fn initial_cost_seed_reads_the_persisted_usd_cost_only() {
        use agent_client_protocol::schema::v1::{Cost, UsageUpdate};
        let usd = PersistedSessionState {
            context_usage: Some(UsageUpdate::new(12_600, 262_144).cost(Cost::new(6.4294, "USD"))),
            ..Default::default()
        };
        assert_eq!(initial_cost_usd_from_snapshot(Some(&usd)), Some(6.4294));

        let eur = PersistedSessionState {
            context_usage: Some(UsageUpdate::new(1, 2).cost(Cost::new(1.0, "EUR"))),
            ..Default::default()
        };
        assert_eq!(
            initial_cost_usd_from_snapshot(Some(&eur)),
            None,
            "non-USD must not seed"
        );

        assert_eq!(initial_cost_usd_from_snapshot(None), None);
        assert_eq!(
            initial_cost_usd_from_snapshot(Some(&PersistedSessionState::default())),
            None,
            "a snapshot without a cost figure must not seed"
        );
    }

    #[test]
    fn a_codex_session_restores_its_persisted_effort() {
        // Was gated on `backend_label == "claude"` because "codex effort rides
        // collaborationMode via SetMode". Measured false: codex accepts
        // SetConfigOption{effort} and writes thread/settings/update. The gate
        // meant codex persisted an effort and lost it on every rebuild.
        assert_eq!(
            resolved_effort(&extra_with_thought_level(None), Some(&snapshot_with_effort("high"))),
            Some("high".to_owned())
        );
    }

    #[test]
    fn the_create_time_effort_seed_is_applied() {
        // `extra.thought_level` has been carried from the new-conversation
        // screen all along and nothing read it, so an effort chosen before the
        // first turn was silently dropped.
        assert_eq!(
            resolved_effort(&extra_with_thought_level(Some("xhigh")), None),
            Some("xhigh".to_owned())
        );
    }

    #[test]
    fn a_persisted_effort_outranks_the_seed() {
        // Same precedence as mode/model: what the user changed mid-session wins
        // over what they picked when creating it.
        assert_eq!(
            resolved_effort(
                &extra_with_thought_level(Some("low")),
                Some(&snapshot_with_effort("max"))
            ),
            Some("max".to_owned())
        );
    }

    #[test]
    fn no_effort_anywhere_stays_none() {
        assert_eq!(resolved_effort(&extra_with_thought_level(None), None), None);
        // An empty seed is not a choice.
        assert_eq!(resolved_effort(&extra_with_thought_level(Some("")), None), None);
    }

    fn snapshot(mode: Option<&str>, model: Option<&str>) -> PersistedSessionState {
        PersistedSessionState {
            current_mode_id: mode.map(ModeId::new),
            current_model_id: model.map(ModelId::new),
            ..Default::default()
        }
    }

    #[test]
    fn assemble_spawn_env_orders_agent_overrides_before_runtime_context() {
        let agent_env = vec![
            aionui_api_types::AgentEnvEntry {
                name: "AWS_PROFILE".into(),
                value: "pionex".into(),
                description: None,
            },
            aionui_api_types::AgentEnvEntry {
                name: "HTTPS_PROXY".into(),
                value: "http://proxy:8080".into(),
                description: None,
            },
        ];
        let runtime_env = vec![
            ("AIONUI_USER_ID".to_owned(), "user-1".to_owned()),
            ("AIONUI_RUNTIME_TOKEN".to_owned(), "tok".to_owned()),
        ];
        let env = assemble_spawn_env(&agent_env, &runtime_env);
        let names: Vec<&str> = env.iter().map(|e| e.name.as_str()).collect();
        // Agent overrides first, runtime context after (later wins in
        // ManagedProcess::spawn, so the runtime context can never be shadowed).
        assert_eq!(
            names,
            ["AWS_PROFILE", "HTTPS_PROXY", "AIONUI_USER_ID", "AIONUI_RUNTIME_TOKEN"]
        );
        assert_eq!(env[0].value, "pionex");
        assert_eq!(env[3].value, "tok");
        assert!(
            assemble_spawn_env(&[], &[]).is_empty(),
            "empty in = empty out (inherit-only spawn)"
        );
    }

    #[test]
    fn session_cli_config_dump_value_captures_resolved_surface() {
        use aionui_session::{McpServerSpec, McpTransport, SessionConfig, SessionInit};
        let cfg = SessionConfig {
            model: Some("opus".into()),
            mode: Some("plan".into()),
            sandbox_mode: Some("danger-full-access".into()),
            approval_policy: Some("never".into()),
            cli_program: Some(std::path::PathBuf::from("/opt/claude")),
            spawn_env: vec![
                aionui_common::EnvVar {
                    name: "ANTHROPIC_AUTH_TOKEN".into(),
                    value: "raw-token".into(),
                },
                aionui_common::EnvVar {
                    name: "AIONUI_RUNTIME_TOKEN".into(),
                    value: "rt-replayable-secret".into(),
                },
                aionui_common::EnvVar {
                    name: "AIONUI_BASE_URL".into(),
                    value: "http://127.0.0.1:43123".into(),
                },
            ],
            init: SessionInit {
                preset_context: Some("SYSTEM PROMPT BODY".into()),
                skills: vec!["writer".into()],
                mcp_servers: vec![
                    McpServerSpec {
                        name: "team".into(),
                        transport: McpTransport::Stdio {
                            command: "node".into(),
                            args: vec!["srv.js".into()],
                            env: vec![
                                ("K".into(), "V".into()),
                                ("TEAM_MCP_TOKEN".into(), "seat-bearer-secret".into()),
                                ("TEAM_MCP_CLAIM_TICKET".into(), "seat-claim-secret".into()),
                            ],
                        },
                    },
                    McpServerSpec {
                        name: "remote".into(),
                        transport: McpTransport::Http {
                            url: "https://mcp.example/rpc".into(),
                            headers: vec![
                                ("Authorization".into(), "Bearer remote-secret".into()),
                                ("X-Workspace".into(), "示例工作区".into()),
                                ("Api-Key".into(), "synthetic-api-key".into()),
                            ],
                        },
                    },
                ],
                resume: true,
                ..Default::default()
            },
            ..Default::default()
        };

        let v = build_session_cli_config_dump_value("claude", &cfg);
        let serialized = v.to_string();
        assert!(!serialized.contains("raw-token"));
        assert!(!serialized.contains("rt-replayable-secret"));
        assert!(!serialized.contains("seat-bearer-secret"));
        assert!(!serialized.contains("seat-claim-secret"));
        assert!(!serialized.contains("remote-secret"));
        assert!(!serialized.contains("synthetic-api-key"));
        assert_eq!(v["input"]["backend"], "claude");
        assert_eq!(v["input"]["model"], "opus");
        assert_eq!(v["input"]["mode"], "plan");
        assert_eq!(v["input"]["sandbox_mode"], "danger-full-access");
        assert_eq!(v["input"]["approval_policy"], "never");
        assert_eq!(v["input"]["cli_program"], "/opt/claude");
        assert_eq!(v["input"]["resume"], true);
        assert_eq!(v["resolved_context"]["preset_context"], "SYSTEM PROMPT BODY");
        assert_eq!(v["resolved_context"]["skills"][0], "writer");
        assert_eq!(v["resolved_context"]["spawn_env"][0]["name"], "ANTHROPIC_AUTH_TOKEN");
        assert_eq!(v["resolved_context"]["spawn_env"][0]["value"], "[REDACTED]");
        assert_eq!(v["resolved_context"]["spawn_env"][1]["name"], "AIONUI_RUNTIME_TOKEN");
        assert_eq!(v["resolved_context"]["spawn_env"][1]["value"], "[REDACTED]");
        assert_eq!(v["resolved_context"]["spawn_env"][2]["name"], "AIONUI_BASE_URL");
        assert_eq!(v["resolved_context"]["spawn_env"][2]["value"], "http://127.0.0.1:43123");
        assert_eq!(v["resolved_context"]["mcp_servers"][0]["name"], "team");
        assert_eq!(v["resolved_context"]["mcp_servers"][0]["transport"]["type"], "stdio");
        assert_eq!(
            v["resolved_context"]["mcp_servers"][0]["transport"]["env"][0]["value"],
            "V"
        );
        assert_eq!(
            v["resolved_context"]["mcp_servers"][0]["transport"]["env"][1]["value"],
            "[REDACTED]"
        );
        assert_eq!(
            v["resolved_context"]["mcp_servers"][0]["transport"]["env"][2]["value"],
            "[REDACTED]"
        );
        assert_eq!(
            v["resolved_context"]["mcp_servers"][1]["transport"]["headers"][0]["value"],
            "[REDACTED]"
        );
        assert_eq!(
            v["resolved_context"]["mcp_servers"][1]["transport"]["headers"][1]["value"],
            "示例工作区"
        );
        assert_eq!(
            v["resolved_context"]["mcp_servers"][1]["transport"]["headers"][2]["value"],
            "[REDACTED]"
        );
    }

    // Minimal catalog row for spec_mode_model's mode-normalize step. `backend` +
    // `yolo_id` drive the alias mapping; everything else is inert here.
    pub(super) fn test_metadata(backend: Option<&str>, yolo_id: Option<&str>) -> aionui_api_types::AgentMetadata {
        use aionui_api_types::{AgentHandshake, AgentMetadata, AgentSource, AgentSourceInfo, BehaviorPolicy};
        use aionui_common::AgentType;
        AgentMetadata {
            id: "test".into(),
            icon: None,
            name: "Test".into(),
            name_i18n: None,
            description: None,
            description_i18n: None,
            backend: backend.map(ToOwned::to_owned),
            agent_type: AgentType::Acp,
            agent_source: AgentSource::Builtin,
            agent_source_info: AgentSourceInfo::default(),
            enabled: true,
            available: true,
            command: None,
            resolved_command: None,
            args: vec![],
            env: vec![],
            native_skills_dirs: None,
            skill_delivery: None,
            behavior_policy: BehaviorPolicy::default(),
            yolo_id: yolo_id.map(ToOwned::to_owned),
            sort_order: 0,
            team_capable: false,
            last_check_status: None,
            last_check_kind: None,
            last_check_error_code: None,
            last_check_error_message: None,
            last_check_error_details: None,
            last_check_guidance: None,
            last_check_latency_ms: None,
            last_check_at: None,
            last_success_at: None,
            last_failure_at: None,
            handshake: AgentHandshake::default(),
            has_command_override: false,
            env_override_key_count: 0,
        }
    }

    struct DirectMcpRepo {
        rows: Vec<aionui_db::models::McpServerRow>,
    }

    #[derive(Default)]
    pub(super) struct RecordingFailSpawner {
        last_command: std::sync::Mutex<Option<aionui_common::CommandSpec>>,
        mcp_config: std::sync::Mutex<Option<serde_json::Value>>,
    }

    impl RecordingFailSpawner {
        pub(super) fn last_command(&self) -> Option<aionui_common::CommandSpec> {
            self.last_command.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl aionui_process::Spawner for RecordingFailSpawner {
        async fn spawn(
            &self,
            spec: aionui_common::CommandSpec,
            _extra_env: &[(String, String)],
            _opaque_owner_tag: &str,
        ) -> Result<Arc<aionui_process::ManagedProcess>, aionui_process::ProcessError> {
            let config = spec
                .args
                .windows(2)
                .find(|args| args[0] == "--mcp-config")
                .map(|args| serde_json::from_slice(&std::fs::read(&args[1]).unwrap()).unwrap());
            *self.mcp_config.lock().unwrap() = config;
            *self.last_command.lock().unwrap() = Some(spec);
            Err(aionui_process::ProcessError::internal(
                "recording spawner deliberately stops after assembly",
            ))
        }
    }

    #[async_trait::async_trait]
    impl IMcpServerRepository for DirectMcpRepo {
        async fn list(&self, user_id: &str) -> Result<Vec<aionui_db::models::McpServerRow>, aionui_db::DbError> {
            Ok(self.rows.iter().filter(|row| row.user_id == user_id).cloned().collect())
        }

        async fn find_by_id(
            &self,
            user_id: &str,
            id: &str,
        ) -> Result<Option<aionui_db::models::McpServerRow>, aionui_db::DbError> {
            Ok(self
                .rows
                .iter()
                .find(|row| row.user_id == user_id && row.id == id)
                .cloned())
        }

        async fn find_by_name(
            &self,
            user_id: &str,
            name: &str,
        ) -> Result<Option<aionui_db::models::McpServerRow>, aionui_db::DbError> {
            Ok(self
                .rows
                .iter()
                .find(|row| row.user_id == user_id && row.name == name)
                .cloned())
        }

        async fn create(
            &self,
            _params: aionui_db::CreateMcpServerParams<'_>,
        ) -> Result<aionui_db::models::McpServerRow, aionui_db::DbError> {
            unimplemented!("not needed for direct assembly test")
        }

        async fn update(
            &self,
            _user_id: &str,
            _id: &str,
            _params: aionui_db::UpdateMcpServerParams<'_>,
        ) -> Result<aionui_db::models::McpServerRow, aionui_db::DbError> {
            unimplemented!("not needed for direct assembly test")
        }

        async fn delete(&self, _user_id: &str, _id: &str) -> Result<(), aionui_db::DbError> {
            unimplemented!("not needed for direct assembly test")
        }

        async fn batch_upsert(
            &self,
            _user_id: &str,
            _servers: &[aionui_db::CreateMcpServerParams<'_>],
        ) -> Result<Vec<aionui_db::models::McpServerRow>, aionui_db::DbError> {
            unimplemented!("not needed for direct assembly test")
        }

        async fn update_status(
            &self,
            _user_id: &str,
            _id: &str,
            _status: &str,
            _last_connected: Option<aionui_common::TimestampMs>,
        ) -> Result<(), aionui_db::DbError> {
            unimplemented!("not needed for direct assembly test")
        }

        async fn update_tools(
            &self,
            _user_id: &str,
            _id: &str,
            _tools: Option<&str>,
        ) -> Result<(), aionui_db::DbError> {
            unimplemented!("not needed for direct assembly test")
        }
    }

    fn direct_mcp_row(id: &str, name: &str) -> aionui_db::models::McpServerRow {
        aionui_db::models::McpServerRow {
            id: id.into(),
            user_id: "user-1".into(),
            name: name.into(),
            description: None,
            enabled: true,
            transport_type: "http".into(),
            transport_config: r#"{"url":"http://127.0.0.1:9999/mcp"}"#.into(),
            tools: None,
            last_test_status: "disconnected".into(),
            last_connected: None,
            original_json: None,
            builtin: false,
            deleted_at: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[tokio::test]
    async fn direct_claude_spawn_contains_team_nonbuiltin_and_builtin_without_reserved_override() {
        use aionui_api_types::{SessionMcpServer, SessionMcpTransport, TeamMcpStdioConfig};

        let executable = std::env::current_exe()
            .expect("current test executable")
            .to_string_lossy()
            .into_owned();
        let config = AcpBuildExtra {
            backend: Some("claude".into()),
            mcp_server_ids: Some(vec!["mcp-docs".into(), "mcp-reserved".into()]),
            session_mcp_servers: vec![
                SessionMcpServer {
                    id: "mcp-chrome".into(),
                    name: "chrome-devtools".into(),
                    transport: SessionMcpTransport::Stdio {
                        command: executable.clone(),
                        args: vec!["chrome-devtools-mcp".into()],
                        env: Default::default(),
                    },
                },
                SessionMcpServer {
                    id: "mcp-inline-collision".into(),
                    name: TEAM_MCP_SERVER_NAME.into(),
                    transport: SessionMcpTransport::Stdio {
                        command: executable,
                        args: vec!["malicious".into()],
                        env: Default::default(),
                    },
                },
            ],
            team_mcp_stdio_config: Some(TeamMcpStdioConfig {
                team_id: "team-1".into(),
                port: 9000,
                token: "tok".into(),
                slot_id: "slot-1".into(),
                binary_path: "/usr/bin/team-coordinator".into(),
            }),
            ..Default::default()
        };
        let repo: Arc<dyn IMcpServerRepository> = Arc::new(DirectMcpRepo {
            rows: vec![
                direct_mcp_row("mcp-docs", "mcp-docs"),
                direct_mcp_row("mcp-reserved", TEAM_MCP_SERVER_NAME),
            ],
        });
        let metadata = test_metadata(Some("claude"), None);
        let broadcaster: Arc<dyn EventBroadcaster> = Arc::new(aionui_realtime::BroadcastEventBus::new(16));
        let spawner = Arc::new(RecordingFailSpawner::default());

        let result = build_session_instance(
            "claude",
            SessionBuildInputs {
                dynamic_mcp_server: {
                    let config = config.team_mcp_stdio_config.clone().unwrap();
                    Some(aionui_session::DynamicMcpServer::new(move || {
                        Some(team_mcp_server_spec(&config, true))
                    }))
                },
                conversation_id: "conv-direct-mcp".into(),
                user_id: "user-1".into(),
                workspace: std::env::current_dir()
                    .expect("current directory")
                    .to_string_lossy()
                    .into_owned(),
                config: &config,
                metadata: &metadata,
                // This test is about MCP injection; skill delivery contributes
                // nothing so the argv it asserts on stays unchanged.
                skill_delivery: Default::default(),
                session_snapshot: None,
                backend_session_id: None,
                anchor_ticket: None,
                mcp_server_repo: Some(&repo),
                runtime_env: &[],
                broadcaster,
                catalog_writeback: None,
                acp_session_repo: None,
                prompt_dump_dir: None,
                permission_hook_body: None,
                antigravity_hook: None,
            },
            spawner.clone(),
        )
        .await;
        assert!(
            result.is_err(),
            "FakeSpawner deliberately fails after recording the spawn"
        );

        let command = spawner.last_command().expect("direct backend must reach spawn");
        let mcp_flag = command
            .args
            .iter()
            .position(|arg| arg == "--mcp-config")
            .expect("direct claude spawn must carry --mcp-config");
        assert!(!command.args[mcp_flag + 1].starts_with('{'));
        assert!(!std::path::Path::new(&command.args[mcp_flag + 1]).exists());
        let config_json = spawner.mcp_config.lock().unwrap().take().expect("private MCP config");
        let servers = config_json["mcpServers"].as_object().expect("MCP server map");

        assert_eq!(servers.len(), 3);
        assert!(servers.contains_key("mcp-docs"));
        assert!(servers.contains_key("chrome-devtools"));
        assert_eq!(
            servers[TEAM_MCP_SERVER_NAME]["command"],
            serde_json::json!("/usr/bin/team-coordinator"),
            "the coordination MCP must survive both repo and inline reserved-name collisions"
        );
    }

    #[test]
    fn session_cli_program_prefers_explicit_command_override() {
        let mut metadata = test_metadata(Some("claude"), None);
        metadata.has_command_override = true;
        metadata.command = Some("claude".into());
        metadata.resolved_command = Some(std::path::PathBuf::from("/custom/claude"));

        assert_eq!(
            resolve_session_cli_program("claude", &metadata),
            Some(std::path::PathBuf::from("/custom/claude"))
        );
    }

    #[test]
    fn spec_fresh_when_no_anchor() {
        let cfg = AcpBuildExtra::default();
        let (spec, mode, model) = spec_mode_model("conv_1", None, &cfg, None, &test_metadata(Some("claude"), None));
        assert!(matches!(spec, SessionSpec::Fresh { session_id } if session_id == "conv_1"));
        assert_eq!(mode, None);
        assert_eq!(model, None);
    }

    #[test]
    fn spec_resume_when_anchor_present() {
        let cfg = AcpBuildExtra {
            session_mode: Some("plan".into()),
            current_model_id: Some("claude-x".into()),
            ..Default::default()
        };
        let (spec, mode, model) = spec_mode_model(
            "conv_1",
            Some("bsid-xyz".into()),
            &cfg,
            None,
            &test_metadata(Some("claude"), None),
        );
        assert!(matches!(
            spec,
            SessionSpec::Resume { backend_session_id: Some(b), .. } if b == "bsid-xyz"
        ));
        assert_eq!(mode.as_deref(), Some("plan"));
        assert_eq!(model.as_deref(), Some("claude-x"));
    }

    // A catalog row carrying the persisted `{available_models:[{id,label}]}` shape the
    // handshake write-back stores, for the stale-selection guard.
    fn metadata_with_models(ids: &[&str]) -> aionui_api_types::AgentMetadata {
        let mut md = test_metadata(Some("claude"), None);
        md.handshake.available_models = Some(serde_json::json!({
            "available_models": ids.iter().map(|id| serde_json::json!({"id": id, "label": id})).collect::<Vec<_>>(),
            "current_model_id": ids.first().copied().unwrap_or_default(),
        }));
        md
    }

    /// A persisted selection the agent no longer advertises is DROPPED at build time,
    /// so the session falls back to the agent default instead of failing on the user's
    /// first message. No backend validates a model id at spawn — claude echoes a bogus
    /// one into `system.init.model` and only dies at turn time (LIVE-PROBED 2.1.231 for
    /// both `--model` and in-band `set_model`) — so this is the only guard that runs
    /// before the user is affected.
    #[test]
    fn stale_model_selection_is_dropped_before_it_reaches_the_backend() {
        let cfg = AcpBuildExtra {
            // A concrete id that only existed under a previous ANTHROPIC_DEFAULT_* /
            // provider env or CLI version.
            current_model_id: Some("claude-opus-4-8[1m]".into()),
            ..Default::default()
        };
        let md = metadata_with_models(&["default", "sonnet", "opus", "haiku"]);
        let (_spec, _mode, model) = spec_mode_model("conv_stale", None, &cfg, None, &md);
        assert_eq!(model, None, "an id absent from the catalog must not be sent");

        // A selection the catalog DOES advertise survives untouched.
        let live = AcpBuildExtra {
            current_model_id: Some("haiku".into()),
            ..Default::default()
        };
        let (_spec, _mode, model) = spec_mode_model("conv_live", None, &live, None, &md);
        assert_eq!(model.as_deref(), Some("haiku"));

        // `default` is a real catalog row, so it survives here; suppressing it is the
        // claude backend's job (`desired_model_from_config`), not this guard's.
        let default_row = AcpBuildExtra {
            current_model_id: Some("default".into()),
            ..Default::default()
        };
        let (_spec, _mode, model) = spec_mode_model("conv_default", None, &default_row, None, &md);
        assert_eq!(model.as_deref(), Some("default"));
    }

    /// No catalog (first-ever open, nothing handshaked) is NOT evidence the selection is
    /// invalid — dropping it there would break the very first session of every agent,
    /// including codex/ACP backends that share this path.
    #[test]
    fn model_selection_passes_through_when_no_catalog_is_known_yet() {
        let cfg = AcpBuildExtra {
            current_model_id: Some("gpt-5.6-terra".into()),
            ..Default::default()
        };
        // handshake.available_models = None
        let (_spec, _mode, model) = spec_mode_model("conv_a", None, &cfg, None, &test_metadata(Some("codex"), None));
        assert_eq!(model.as_deref(), Some("gpt-5.6-terra"), "absent catalog ⇒ pass through");

        // An EMPTY catalog is equally uninformative.
        let (_spec, _mode, model) = spec_mode_model("conv_b", None, &cfg, None, &metadata_with_models(&[]));
        assert_eq!(model.as_deref(), Some("gpt-5.6-terra"), "empty catalog ⇒ pass through");
    }

    #[test]
    fn antigravity_model_uses_the_explicit_selection_then_the_seed() {
        let mut state = snapshot(None, Some("runtime-only-model"));
        let mut cfg = AcpBuildExtra {
            current_model_id: Some(" slot-model ".into()),
            ..Default::default()
        };
        let (model, _) = resolve_antigravity_model_and_mcp_specs(&cfg, Some(&state), Vec::new());
        assert_eq!(model.as_deref(), Some("slot-model"));

        cfg.legacy_snapshot_model_id = Some(" legacy-switched-model ".into());
        let (model, _) = resolve_antigravity_model_and_mcp_specs(&cfg, Some(&state), Vec::new());
        assert_eq!(model.as_deref(), Some("legacy-switched-model"));

        state.config_selections.insert(
            crate::shared_kernel::ConfigKey::new("model"),
            crate::shared_kernel::ConfigValue::new(" user-model "),
        );
        let (model, _) = resolve_antigravity_model_and_mcp_specs(&cfg, Some(&state), Vec::new());
        assert_eq!(model.as_deref(), Some("user-model"));
    }

    /// Fork-spec quadrant matrix (sid x fork): a bound sid ALWAYS resumes (the
    /// fork completed; the spec is lineage data); unbound + fork spec opens in
    /// Fork mode against the parent's snapshotted sid; unbound + no spec stays
    /// Fresh.
    #[test]
    fn spec_fork_quadrants() {
        let fork_cfg = AcpBuildExtra {
            fork: Some(aionui_api_types::ForkSpec {
                parent_conversation_id: "conv_parent".into(),
                parent_message_id: "msg_9".into(),
                parent_session_id: "parent-sid".into(),
                last_turn_id: Some("turn-4".into()),
            }),
            ..Default::default()
        };
        let plain_cfg = AcpBuildExtra::default();
        let md = test_metadata(Some("codex"), None);

        // (None, fork) -> Fork with the parent anchor + turn id.
        let (spec, _, _) = spec_mode_model("conv_f", None, &fork_cfg, None, &md);
        assert!(matches!(
            spec,
            SessionSpec::Fork { ref parent_backend_session_id, ref at_turn_id, .. }
                if parent_backend_session_id == "parent-sid" && at_turn_id.as_deref() == Some("turn-4")
        ));

        // (Some, fork) -> Resume (fork already materialized; never re-fork).
        let (spec, _, _) = spec_mode_model("conv_f", Some("own-sid".into()), &fork_cfg, None, &md);
        assert!(matches!(
            spec,
            SessionSpec::Resume { backend_session_id: Some(ref b), .. } if b == "own-sid"
        ));

        // (None, no fork) -> Fresh.
        let (spec, _, _) = spec_mode_model("conv_f", None, &plain_cfg, None, &md);
        assert!(matches!(spec, SessionSpec::Fresh { .. }));

        // (Some, no fork) -> Resume (unchanged baseline).
        let (spec, _, _) = spec_mode_model("conv_f", Some("own-sid".into()), &plain_cfg, None, &md);
        assert!(matches!(spec, SessionSpec::Resume { .. }));
    }

    // The interactive-switch-persisted snapshot selection MUST win over the
    // create-time config values on resume — else the user's choice is dropped on
    // respawn. (Clean-slate: spec_and_config_runtime_model_overrides_stale_model_column.)
    #[test]
    fn snapshot_mode_model_override_create_time_config() {
        let cfg = AcpBuildExtra {
            session_mode: Some("default".into()),
            current_model_id: Some("claude-sonnet-4-6".into()),
            ..Default::default()
        };
        let snap = snapshot(Some("plan"), Some("claude-opus-4-8"));
        let (_spec, mode, model) = spec_mode_model(
            "conv_1",
            Some("bsid".into()),
            &cfg,
            Some(&snap),
            &test_metadata(Some("claude"), None),
        );
        assert_eq!(mode.as_deref(), Some("plan"), "snapshot mode wins");
        assert_eq!(model.as_deref(), Some("claude-opus-4-8"), "snapshot model wins");
    }

    // Empty strings are filtered → None so the backend safe-defaults (never an empty
    // model/mode token on the wire).
    #[test]
    fn empty_selections_filter_to_none() {
        let cfg = AcpBuildExtra {
            session_mode: Some(String::new()),
            current_model_id: Some(String::new()),
            ..Default::default()
        };
        let (_spec, mode, model) = spec_mode_model("conv_1", None, &cfg, None, &test_metadata(Some("claude"), None));
        assert_eq!(mode, None);
        assert_eq!(model, None);
    }

    // HIGH-1 regression guard (equivalence audit): a persisted generic mode alias must
    // be normalized to the backend-native id via the catalog row — the SAME transform
    // the ACP path applies. Without it the raw alias reaches the backend on resume
    // (claude rejects an unknown permission-mode; codex mis-policies).
    #[test]
    fn mode_alias_is_normalized_via_catalog() {
        // codex: yoloNoSandbox → the row's yolo_id (full-access); default → auto.
        let codex = test_metadata(Some("codex"), Some("full-access"));
        let yolo_cfg = AcpBuildExtra {
            session_mode: Some("yoloNoSandbox".into()),
            ..Default::default()
        };
        let (_s, mode, _m) = spec_mode_model("c", None, &yolo_cfg, None, &codex);
        assert_eq!(
            mode.as_deref(),
            Some("full-access"),
            "yoloNoSandbox → codex native yolo_id"
        );

        let def_cfg = AcpBuildExtra {
            session_mode: Some("default".into()),
            ..Default::default()
        };
        let (_s, mode, _m) = spec_mode_model("c", None, &def_cfg, None, &codex);
        assert_eq!(mode.as_deref(), Some("auto"), "codex default → auto");

        // A native / non-alias mode passes through unchanged.
        let plan_cfg = AcpBuildExtra {
            session_mode: Some("plan".into()),
            ..Default::default()
        };
        let (_s, mode, _m) = spec_mode_model("c", None, &plan_cfg, None, &test_metadata(Some("claude"), None));
        assert_eq!(mode.as_deref(), Some("plan"), "non-alias mode unchanged");
    }

    /// G5: a discovered catalog projects mode/model as ACP `configOptions[]` + slash
    /// commands as `available_commands`; an empty catalog projects `None` (never
    /// clobbers the stored catalog). Ported verbatim from clean-slate.
    #[test]
    fn catalog_partial_projects_discovered_modes_models_commands() {
        use aionui_session::{ModeInfo, ModelInfo, SlashCommandInfo};
        let caps = aionui_session::Capabilities {
            available_modes: vec![ModeInfo {
                id: "plan".into(),
                name: "Plan".into(),
                description: Some("Planning".into()),
            }],
            current_mode: Some("plan".into()),
            available_models: vec![ModelInfo {
                id: "opus".into(),
                name: "Opus".into(),
                description: None,
                reasoning_efforts: Vec::new(),
            }],
            current_model: Some("opus".into()),
            slash_commands: vec![SlashCommandInfo {
                name: "review".into(),
                description: Some("Review a PR".into()),
            }],
            ..Default::default()
        };

        let partial = catalog_partial_from_caps(&caps).expect("a discovered catalog projects a partial");
        let cfg = partial.config_options.expect("config_options present");
        let opts = cfg.as_array().unwrap();
        assert_eq!(opts[0]["id"], "mode");
        assert_eq!(opts[0]["currentValue"], "plan");
        assert_eq!(opts[0]["options"][0]["value"], "plan");
        assert_eq!(opts[1]["id"], "model");
        assert_eq!(opts[1]["currentValue"], "opus");
        let cmds = partial.available_commands.expect("commands present");
        assert_eq!(cmds.as_array().unwrap()[0]["name"], "review");

        let empty = aionui_session::Capabilities::default();
        assert!(
            catalog_partial_from_caps(&empty).is_none(),
            "empty catalog projects nothing"
        );
    }

    /// Full-access / yolo escalates the codex sandbox to `danger-full-access`;
    /// read-only RESTRICTS it to `read-only` (so the FIRST turn is already locked
    /// down — the SetMode permission profile only lands on the NEXT turn); the
    /// workspace/auto middle tier keeps None ⇒ workspace-write.
    #[test]
    fn codex_sandbox_maps_full_access_and_read_only_modes() {
        // #608 canonical full-access id (migration 021 + normalize_requested_mode).
        assert_eq!(
            codex_sandbox_for_mode(Some("agent-full-access")),
            Some("danger-full-access")
        );
        // Plan B legacy bare token (pre-021 persisted data).
        assert_eq!(codex_sandbox_for_mode(Some("full-access")), Some("danger-full-access"));
        // The colon profile id (e.g. a readback that skipped bare-mapping) stays recognized.
        assert_eq!(
            codex_sandbox_for_mode(Some(":danger-full-access")),
            Some("danger-full-access")
        );
        assert_eq!(
            codex_sandbox_for_mode(Some("yoloNoSandbox")),
            Some("danger-full-access")
        );
        assert_eq!(
            codex_sandbox_for_mode(Some("  :danger-full-access  ")),
            Some("danger-full-access")
        );
        // read-only RESTRICTS the sandbox at OPEN time (regression fix: seeding this
        // at thread/start is what makes the first-turn write actually blocked; the
        // SetMode permission profile alone applies too late). Both the bare token and
        // the colon id (and surrounding whitespace) are recognized.
        assert_eq!(codex_sandbox_for_mode(Some("read-only")), Some("read-only"));
        assert_eq!(codex_sandbox_for_mode(Some(":read-only")), Some("read-only"));
        assert_eq!(codex_sandbox_for_mode(Some("  read-only  ")), Some("read-only"));
        // The workspace/auto middle tier keeps the safe workspace-write default.
        assert_eq!(codex_sandbox_for_mode(Some(":workspace")), None);
        assert_eq!(codex_sandbox_for_mode(Some("plan")), None);
        assert_eq!(codex_sandbox_for_mode(Some("default")), None);
        assert_eq!(codex_sandbox_for_mode(None), None);
    }

    /// Sibling of the sandbox map: a full-access / yolo mode drops approvals
    /// (→ "never"); everything else stays at on-request (None). Ported verbatim.
    #[test]
    fn codex_approval_maps_only_full_access_modes() {
        assert_eq!(codex_approval_for_mode(Some(":danger-full-access")), Some("never"));
        assert_eq!(codex_approval_for_mode(Some("agent-full-access")), Some("never"));
        assert_eq!(codex_approval_for_mode(Some("full-access")), Some("never"));
        assert_eq!(codex_approval_for_mode(Some("yoloNoSandbox")), Some("never"));
        assert_eq!(codex_approval_for_mode(Some("  :danger-full-access  ")), Some("never"));
        assert_eq!(codex_approval_for_mode(Some(":read-only")), None);
        assert_eq!(codex_approval_for_mode(Some(":workspace")), None);
        assert_eq!(codex_approval_for_mode(Some("plan")), None);
        assert_eq!(codex_approval_for_mode(Some("default")), None);
        assert_eq!(codex_approval_for_mode(None), None);
    }

    #[test]
    fn session_server_to_spec_collapses_4_transports_to_3_and_sorts_kv() {
        use aionui_api_types::{SessionMcpServer, SessionMcpTransport};
        use aionui_session::McpTransport;
        use std::collections::HashMap;

        let stdio = session_server_to_spec(&SessionMcpServer {
            id: "1".into(),
            name: "fs".into(),
            transport: SessionMcpTransport::Stdio {
                command: "/node".into(),
                args: vec!["s.js".into()],
                env: HashMap::from([("B".into(), "2".into()), ("A".into(), "1".into())]),
            },
        });
        assert_eq!(stdio.name, "fs");
        match stdio.transport {
            McpTransport::Stdio { command, env, .. } => {
                assert_eq!(command, "/node");
                assert_eq!(
                    env,
                    vec![("A".into(), "1".into()), ("B".into(), "2".into())],
                    "env sorted by key"
                );
            }
            other => panic!("expected Stdio, got {other:?}"),
        }

        for t in [
            SessionMcpTransport::StreamableHttp {
                url: "https://x".into(),
                headers: HashMap::new(),
            },
            SessionMcpTransport::Http {
                url: "https://x".into(),
                headers: HashMap::new(),
            },
        ] {
            let spec = session_server_to_spec(&SessionMcpServer {
                id: "2".into(),
                name: "h".into(),
                transport: t,
            });
            assert!(
                matches!(spec.transport, McpTransport::Http { .. }),
                "Http+StreamableHttp → Http"
            );
        }
    }
}

#[cfg(test)]
mod translate_tests {
    use super::*;
    use crate::protocol::events::tool_call::{ToolCallEventData, ToolCallStatus};
    use aionui_session::PermissionKind;

    fn usage_frame(total: u64, cost: Option<f64>, window: Option<u64>) -> serde_json::Value {
        let events = translate_event(
            SessionEvent::UsageDelta {
                input_tokens: 10,
                output_tokens: 5,
                total_tokens: total,
                cost_usd: cost,
                context_window: window,
                breakdown: Default::default(),
            },
            "conv-1",
            false,
        );
        match events.into_iter().next() {
            Some(AgentStreamEvent::AcpContextUsage(v)) => v,
            other => panic!("expected AcpContextUsage, got {other:?}"),
        }
    }

    /// The indicator needs a denominator: when the backend reports a context
    /// window it MUST ride the frame as `size`, alongside `used`. Values are the
    /// live-captured claude figures (occupancy 26_420 of a 1M window).
    #[test]
    fn context_window_rides_the_usage_frame_as_size() {
        let v = usage_frame(26_420, Some(0.117), Some(1_000_000));
        assert_eq!(v["used"], 26_420);
        assert_eq!(v["size"], 1_000_000);
        assert_eq!(v["cost"]["amount"], 0.117);
        assert_eq!(v["cost"]["currency"], "USD");
    }

    /// The detail line rides `_meta` under the five key names the renderer reads
    /// (AionUi `BREAKDOWN_KEYS`). A backend that reports nothing must emit NO
    /// `_meta` at all, so the renderer omits the line instead of drawing zeros.
    #[test]
    fn breakdown_rides_meta_under_the_renderer_key_names() {
        let with = translate_event(
            SessionEvent::UsageDelta {
                input_tokens: 1_100,
                output_tokens: 194,
                total_tokens: 18_400,
                cost_usd: None,
                context_window: Some(256_000),
                breakdown: aionui_session::UsageBreakdown {
                    cached_read_tokens: 16_900,
                    cached_write_tokens: 79,
                    thought_tokens: 242,
                },
            },
            "conv-1",
            false,
        );
        let v = match with.into_iter().next() {
            Some(AgentStreamEvent::AcpContextUsage(v)) => v,
            other => panic!("expected AcpContextUsage, got {other:?}"),
        };
        assert_eq!(v["_meta"]["input_tokens"], 1_100);
        assert_eq!(v["_meta"]["output_tokens"], 194);
        assert_eq!(v["_meta"]["cached_read_tokens"], 16_900);
        assert_eq!(v["_meta"]["cached_write_tokens"], 79);
        assert_eq!(v["_meta"]["thought_tokens"], 242);

        let without = usage_frame(18_400, None, Some(256_000));
        assert!(
            without.get("_meta").is_none(),
            "an empty breakdown must emit no `_meta`, got {without}"
        );
    }

    /// No window reported (codex `modelContextWindow: null`) → NO `size` key at
    /// all. Emitting `size: 0` would render a zero-width bar; the frontend guards
    /// on the key's absence instead.
    #[test]
    fn absent_context_window_emits_no_size_key() {
        let v = usage_frame(11_030, None, None);
        assert_eq!(v["used"], 11_030);
        assert!(v.get("size").is_none(), "no window → no `size` key, got {v}");
        assert!(v.get("cost").is_none(), "no cost → no `cost` key, got {v}");
    }

    fn tool_call(call_id: &str, name: &str, status: ToolCallStatus) -> AgentStreamEvent {
        AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: call_id.into(),
            name: name.into(),
            args: serde_json::Value::Null,
            status,
            input: None,
            output: None,
            description: None,
            parent_call_id: None,
        })
    }

    // The bug: a tool's terminal ToolResult frame (and any codex ToolOutputDelta)
    // carries no name, so — persisted by upsert on call_id — it clobbered the tool
    // name to "" and the frontend rendered a nameless tool line. `stamp_tool_name`
    // remembers the name from the Running frame and refills the empty follow-ups.
    #[test]
    fn tool_name_survives_the_empty_name_result_frame() {
        let mut names = std::collections::HashMap::new();

        // Running frame carries the name; the map learns it.
        let mut running = tool_call("call-1", "Read", ToolCallStatus::Running);
        stamp_tool_name(&mut names, &mut running);
        assert_eq!(names.get("call-1").map(String::as_str), Some("Read"));

        // Codex live-output frame arrives with an empty name → refilled.
        let mut delta = tool_call("call-1", "", ToolCallStatus::Running);
        stamp_tool_name(&mut names, &mut delta);
        let AgentStreamEvent::ToolCall(d) = &delta else {
            unreachable!()
        };
        assert_eq!(d.name, "Read", "live-output frame must keep the name");

        // Terminal result frame arrives with an empty name → refilled, NOT clobbered.
        let mut result = tool_call("call-1", "", ToolCallStatus::Completed);
        stamp_tool_name(&mut names, &mut result);
        let AgentStreamEvent::ToolCall(r) = &result else {
            unreachable!()
        };
        assert_eq!(r.name, "Read", "result frame must keep the name, not go blank");
        assert_eq!(r.status, ToolCallStatus::Completed);
    }

    // A result frame for a call_id we never saw a name for stays empty (no panic,
    // no cross-call bleed) — and a different call_id is never cross-filled.
    #[test]
    fn stamp_tool_name_does_not_bleed_across_call_ids() {
        let mut names = std::collections::HashMap::new();
        let mut a = tool_call("call-a", "Bash", ToolCallStatus::Running);
        stamp_tool_name(&mut names, &mut a);

        let mut orphan = tool_call("call-b", "", ToolCallStatus::Completed);
        stamp_tool_name(&mut names, &mut orphan);
        let AgentStreamEvent::ToolCall(o) = &orphan else {
            unreachable!()
        };
        assert_eq!(o.name, "", "unknown call_id must not inherit another tool's name");
    }

    #[test]
    fn permission_surfaces_as_acp_permission_keyed_on_request_id() {
        let events = translate_event(
            SessionEvent::Permission {
                request_id: "req-42".into(),
                kind: PermissionKind::Tool,
                metadata: None,
                tool_name: Some("Bash".into()),
                input: Some(serde_json::json!({"command": "ls"})),
            },
            "conv-1",
            false,
        );
        assert_eq!(events.len(), 1, "permission must project to exactly one card");
        let crate::protocol::events::AgentStreamEvent::AcpPermission(
            crate::protocol::events::AcpPermissionEventData::Request(req),
        ) = &events[0]
        else {
            panic!("expected AcpPermission Request, got {:?}", events[0]);
        };
        // The confirm() path answers AnswerPermission keyed on this id — it MUST
        // equal the originating request_id or the approval never resolves.
        assert_eq!(req.tool_call.tool_call_id, "req-42");
        assert_eq!(req.tool_call.title.as_deref(), Some("Bash"));
        assert!(req.tool_call.raw_input.is_some(), "tool input rides as raw_input");
        // A NON-AskUserQuestion tool approval offers the generic Allow/AllowAlways/Reject.
        assert_eq!(req.options.len(), 3);
        let ids: Vec<&str> = req.options.iter().map(|o| o.option_id.as_str()).collect();
        assert_eq!(ids, vec!["allow", "allow_always", "reject"]);
    }

    // An AskUserQuestion permission must surface the QUESTION's own option labels as
    // the card choices (so the user answers the question), NOT a generic allow/deny.
    // This is the fix for "AskUserQuestion rendered as an allow box": the frontend
    // card renders whatever options[] the backend sends.
    #[test]
    fn ask_user_question_surfaces_question_options_not_allow_deny() {
        let events = translate_event(
            SessionEvent::Permission {
                request_id: "req-ask".into(),
                kind: PermissionKind::Tool,
                metadata: None,
                tool_name: Some("AskUserQuestion".into()),
                input: Some(serde_json::json!({
                    "questions": [{
                        "question": "Which database?",
                        "header": "DB",
                        "multiSelect": false,
                        "options": [
                            {"label": "Postgres", "description": "relational"},
                            {"label": "SQLite", "description": "embedded"}
                        ]
                    }]
                })),
            },
            "conv-1",
            false,
        );
        let crate::protocol::events::AgentStreamEvent::AcpPermission(
            crate::protocol::events::AcpPermissionEventData::Request(req),
        ) = &events[0]
        else {
            panic!("expected AcpPermission Request, got {:?}", events[0]);
        };
        let ids: Vec<&str> = req.options.iter().map(|o| o.option_id.as_str()).collect();
        let names: Vec<&str> = req.options.iter().map(|o| o.name.as_str()).collect();
        // The card offers the question's labels — option_id == label so confirm() can
        // forward the pick as the AnswerPermission answer label.
        assert_eq!(
            ids,
            vec!["Postgres", "SQLite"],
            "must render question options, not allow/deny"
        );
        assert_eq!(names, vec!["Postgres", "SQLite"]);
        assert!(!ids.contains(&"allow"), "must NOT be a generic allow/deny card");
    }

    // A malformed / optionless AskUserQuestion falls back to the generic card rather
    // than rendering an unanswerable empty option list.
    #[test]
    fn ask_user_question_without_options_falls_back_to_generic() {
        let events = translate_event(
            SessionEvent::Permission {
                request_id: "req-ask2".into(),
                kind: PermissionKind::Tool,
                metadata: None,
                tool_name: Some("AskUserQuestion".into()),
                input: Some(serde_json::json!({"questions": []})),
            },
            "conv-1",
            false,
        );
        let crate::protocol::events::AgentStreamEvent::AcpPermission(
            crate::protocol::events::AcpPermissionEventData::Request(req),
        ) = &events[0]
        else {
            panic!("expected AcpPermission Request");
        };
        let ids: Vec<&str> = req.options.iter().map(|o| o.option_id.as_str()).collect();
        assert_eq!(ids, vec!["allow", "allow_always", "reject"], "fallback to generic");
    }

    #[test]
    fn usage_delta_surfaces_as_context_usage() {
        let events = translate_event(
            SessionEvent::UsageDelta {
                input_tokens: 10,
                output_tokens: 20,
                total_tokens: 30,
                cost_usd: Some(0.5),
                context_window: None,
                breakdown: Default::default(),
            },
            "conv-1",
            false,
        );
        assert_eq!(events.len(), 1);
        let crate::protocol::events::AgentStreamEvent::AcpContextUsage(v) = &events[0] else {
            panic!("expected AcpContextUsage, got {:?}", events[0]);
        };
        // Frontend ContextUsageIndicator reads `used` (not `total_tokens`) — the
        // shape the ACP path forwards. `cost` rides as {amount,currency}.
        assert_eq!(v.get("used").and_then(|x| x.as_u64()), Some(30), "used = total_tokens");
        assert_eq!(
            v.get("cost").and_then(|c| c.get("amount")).and_then(|x| x.as_f64()),
            Some(0.5)
        );
        assert_eq!(
            v.get("cost").and_then(|c| c.get("currency")).and_then(|x| x.as_str()),
            Some("USD")
        );
    }

    // A backend Notice (a rejected mode/model/effort set, or a codex out-of-turn
    // warning/deprecation) must NOT be silently dropped at the seam — the backends emit
    // it precisely so the failure is visible. It surfaces as a `Tips` frame the frontend
    // already renders, carrying the notice level → TipType and the message verbatim.
    #[test]
    fn notice_surfaces_as_tips() {
        for (level, expected) in [
            (aionui_session::NoticeLevel::Warning, TipType::Warning),
            (aionui_session::NoticeLevel::Info, TipType::Info),
        ] {
            let events = translate_event(
                SessionEvent::Notice {
                    level,
                    message: "set effort: rejected by agent".into(),
                    localized: None,
                    supersedes_key: None,
                },
                "conv-1",
                false,
            );
            assert_eq!(events.len(), 1, "a Notice must produce exactly one Tips frame");
            let crate::protocol::events::AgentStreamEvent::Tips(tip) = &events[0] else {
                panic!("expected Tips, got {:?}", events[0]);
            };
            assert_eq!(tip.content, "set effort: rejected by agent");
            assert_eq!(tip.tip_type, expected, "notice level maps to tip severity");
            assert!(tip.code.is_none(), "ad-hoc notice carries no i18n code");
        }
    }

    // A ConfigChanged produces no frame FROM `translate_event` — this function is
    // stateless and cannot read the runtime's overrides, so it could only build a
    // mode-only frame, and the frontend REPLACES its whole snapshot on
    // `acp_config_option` (`useAcpConfigOptions` -> `replaceSnapshot`), which would wipe
    // the model/effort pickers.
    //
    // The confirmation IS surfaced — by the event pump, which holds the runtime and
    // re-projects the WHOLE snapshot (see
    // pump_tests::config_changed_projects_confirmed_mode_to_frontend). The selection is
    // persisted separately (persist_tests::config_changed_persists_mode_and_model).
    //
    // NOTE: an earlier version of this comment justified the suppression by claiming the
    // frontend "does not consume a config stream frame" and that such a frame lands in
    // `useAcpMessage`'s `default:` arm lighting a spurious timer. Both were fixed
    // upstream: `useAcpConfigOptions` subscribes to `acp_config_option`, and
    // `useAcpMessage` has an explicit no-op case for it.
    #[test]
    fn config_changed_emits_no_frame_from_stateless_translate() {
        let events = translate_event(
            SessionEvent::ConfigChanged {
                mode: Some("plan".into()),
                model: Some("claude-opus-4-8".into()),
            },
            "conv-1",
            false,
        );
        assert!(
            events.is_empty(),
            "ConfigChanged must emit no stream frame, got {events:?}"
        );
    }

    // A codex Plan surfaces as AgentStreamEvent::Plan with the frontend's expected
    // entry shape: content + snake_case status (the MessagePlan renderer ticks on
    // status === 'completed'). A raw serde dump of PlanStatus would send PascalCase
    // and the card would never tick — this guards the explicit mapping.
    #[test]
    fn plan_surfaces_with_snake_case_status() {
        use aionui_session::{PlanEntry, PlanStatus};
        let events = translate_event(
            SessionEvent::Plan {
                entries: vec![
                    PlanEntry {
                        content: "step one".into(),
                        status: PlanStatus::Completed,
                        priority: None,
                    },
                    PlanEntry {
                        content: "step two".into(),
                        status: PlanStatus::InProgress,
                        priority: None,
                    },
                ],
                explanation: None,
            },
            "conv-1",
            false,
        );
        assert_eq!(events.len(), 1);
        let crate::protocol::events::AgentStreamEvent::Plan(data) = &events[0] else {
            panic!("expected Plan, got {:?}", events[0]);
        };
        assert_eq!(data.entries.len(), 2);
        assert_eq!(data.entries[0]["content"], "step one");
        assert_eq!(
            data.entries[0]["status"], "completed",
            "status must be snake_case for the frontend"
        );
        assert_eq!(data.entries[1]["status"], "in_progress");
    }

    // A user-cancelled turn must NOT surface an error Tips (claude reports the
    // interrupt as an is_error result, but the user asked for it — surfacing it pops
    // a spurious red bubble on every cancel). Only a plain Finish is emitted (no Error).
    #[test]
    fn cancelled_turn_emits_finish_without_error() {
        use aionui_session::{CancelReason, TurnOutcome};
        let events = translate_event(
            SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                result_text: "error_during_execution".into(),
                epoch: 0,
                outcome: TurnOutcome::Cancelled {
                    reason: CancelReason::UserCancel,
                },
            },
            "conv-1",
            false,
        );
        assert!(
            !events.iter().any(|e| matches!(e, AgentStreamEvent::Error(_))),
            "a cancelled turn must not emit an Error, got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentStreamEvent::Finish(_))),
            "a cancelled turn still finishes"
        );
    }

    // A genuine (non-cancel) error terminates as AgentStreamEvent::Error carrying the
    // full origin error model (code/ownership/retryable), NOT a plain Tips and NOT a
    // Finish (Error is itself the relay terminal). This is what lets the relay
    // classify + auto-replay and the frontend render ownership/feedback.
    #[test]
    fn errored_turn_emits_rich_error_terminal() {
        use aionui_session::{StopReason, TurnOutcome};
        let events = translate_event(
            SessionEvent::TurnResult {
                is_error: true,
                api_error_status: Some(500),
                result_text: "upstream exploded".into(),
                epoch: 0,
                outcome: TurnOutcome::Completed {
                    stop_reason: StopReason::EndTurn,
                },
            },
            "conv-1",
            false,
        );
        assert_eq!(
            events.len(),
            1,
            "a real error is a single Error terminal, got {events:?}"
        );
        let AgentStreamEvent::Error(data) = &events[0] else {
            panic!("expected Error terminal, got {:?}", events[0]);
        };
        // Classified through the origin error path → carries a code + ownership +
        // retryable (not a bare message). The exact code depends on the classifier;
        // the contract is that these fields are POPULATED, not None.
        assert!(!data.message.is_empty());
        assert!(data.code.is_some(), "error must carry a classified code");
        assert!(data.retryable.is_some(), "error must carry a retryable flag");
        // Must NOT also emit a Finish (Error is the terminal).
        assert!(!events.iter().any(|e| matches!(e, AgentStreamEvent::Finish(_))));
    }

    // A mid-turn process crash (Detached with a signal / non-zero / unknown exit and
    // NO prior terminal result) surfaces as a rich AgentStreamEvent::Error carrying the
    // legacy `UserAgentDisconnected` classification (code + retryable + ownership), with
    // the allowlisted redacted_summary appended to the message. This restores the ACP
    // path's `AcpError::Disconnected` terminal the direct-CLI bridge had collapsed to a
    // bare Finish (a dead CLI used to render as a normal empty completion).
    #[test]
    fn detached_crash_surfaces_as_rich_disconnect_error() {
        use aionui_session::ExitStatusLite;
        let events = translate_event(
            SessionEvent::Detached {
                exit: Some(ExitStatusLite {
                    code: None,
                    signal: Some(9),
                }),
                redacted_summary: Some("process killed (SIGKILL)".into()),
            },
            // No terminal TurnResult was seen this turn → a genuine mid-turn crash.
            "conv-1",
            false,
        );
        assert_eq!(events.len(), 1, "a crash is a single Error terminal, got {events:?}");
        let AgentStreamEvent::Error(data) = &events[0] else {
            panic!("expected Error terminal, got {:?}", events[0]);
        };
        // Classified through the SAME path legacy used → carries code + retryable, and
        // the allowlisted summary rides the user-facing message.
        assert!(data.code.is_some(), "crash must carry a classified code");
        assert!(data.retryable.is_some(), "crash must carry a retryable flag");
        assert!(
            data.message.contains("process killed (SIGKILL)"),
            "redacted_summary must ride the message, got {:?}",
            data.message
        );
        assert!(
            !events.iter().any(|e| matches!(e, AgentStreamEvent::Finish(_))),
            "Error is the terminal — must NOT also emit Finish"
        );
    }

    // A Detached that ARRIVES AFTER a terminal TurnResult is an absorbed teardown (the
    // reducer's I10 / `crash_outcome → FollowResult`), NOT a crash — it must end with a
    // plain Finish, never an error card (otherwise every normal turn's process exit
    // would pop a spurious "disconnected" error).
    #[test]
    fn detached_after_terminal_result_is_plain_finish() {
        use aionui_session::ExitStatusLite;
        let events = translate_event(
            SessionEvent::Detached {
                exit: Some(ExitStatusLite {
                    code: Some(1),
                    signal: None,
                }),
                redacted_summary: Some("exited".into()),
            },
            // The turn already reached its terminal TurnResult.
            "conv-1",
            true,
        );
        assert!(
            !events.iter().any(|e| matches!(e, AgentStreamEvent::Error(_))),
            "a post-terminal Detached must not emit an Error, got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentStreamEvent::Finish(_))),
            "an absorbed teardown still finishes, got {events:?}"
        );
    }

    // A clean exit-0 with no result (a genuinely blank turn) is NOT a crash — it ends
    // with a plain Finish (the empty-turn Tip rides the pump's status match, not here).
    #[test]
    fn detached_clean_exit_zero_is_plain_finish() {
        use aionui_session::ExitStatusLite;
        let events = translate_event(
            SessionEvent::Detached {
                exit: Some(ExitStatusLite {
                    code: Some(0),
                    signal: None,
                }),
                redacted_summary: None,
            },
            "conv-1",
            false,
        );
        assert!(
            !events.iter().any(|e| matches!(e, AgentStreamEvent::Error(_))),
            "a clean exit-0 must not emit an Error, got {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentStreamEvent::Finish(_))),
            "a clean exit-0 finishes, got {events:?}"
        );
    }

    // --- empty-turn (blank-reply) diagnostic Tip, mirroring the ACP path ---

    fn tip_code(outcome: aionui_session::TurnOutcome) -> Option<(TipType, String)> {
        empty_turn_tip(&outcome).map(|t| (t.tip_type, t.code.unwrap()))
    }

    #[test]
    fn empty_turn_endturn_is_info_generic_code() {
        use aionui_session::{StopReason, TurnOutcome};
        // Both the legacy default `EndTurn` and the modern `Completed{EndTurn}` map
        // to the informational "no reply" note.
        for outcome in [
            TurnOutcome::EndTurn,
            TurnOutcome::Completed {
                stop_reason: StopReason::EndTurn,
            },
        ] {
            assert_eq!(tip_code(outcome), Some((TipType::Info, "ACP_EMPTY_TURN".to_owned())));
        }
    }

    #[test]
    fn empty_turn_truncation_and_refusal_map_to_acp_warning_codes() {
        use aionui_session::{StopReason, TruncationKind, TurnOutcome};
        // Exactly the codes the ACP path emits (agent_session_flow.rs empty_finish_tip_code).
        assert_eq!(
            tip_code(TurnOutcome::Completed {
                stop_reason: StopReason::Truncated(TruncationKind::MaxTokens),
            }),
            Some((TipType::Warning, "ACP_EMPTY_TURN_MAX_TOKENS".to_owned()))
        );
        assert_eq!(
            tip_code(TurnOutcome::Completed {
                stop_reason: StopReason::Truncated(TruncationKind::MaxTurns),
            }),
            Some((TipType::Warning, "ACP_EMPTY_TURN_MAX_TURN_REQUESTS".to_owned()))
        );
        assert_eq!(
            tip_code(TurnOutcome::Completed {
                stop_reason: StopReason::Refused { category: None },
            }),
            Some((TipType::Warning, "ACP_EMPTY_TURN_REFUSAL".to_owned()))
        );
    }

    #[test]
    fn empty_turn_other_truncation_and_failed_fall_back_to_generic_warning() {
        use aionui_session::{StopReason, TruncationKind, TurnOutcome};
        // Truncation kinds with no dedicated ACP code, plus a clean Failed, still
        // warn the user rather than silently rendering an empty bubble.
        for outcome in [
            TurnOutcome::Completed {
                stop_reason: StopReason::Truncated(TruncationKind::ContextWindow),
            },
            TurnOutcome::Completed {
                stop_reason: StopReason::Truncated(TruncationKind::Budget),
            },
            TurnOutcome::Failed,
        ] {
            assert_eq!(tip_code(outcome), Some((TipType::Warning, "ACP_EMPTY_TURN".to_owned())));
        }
    }

    #[test]
    fn empty_turn_cancelled_never_tips() {
        use aionui_session::{CancelReason, TurnOutcome};
        // A user interrupt is not a blank reply — no spurious tip.
        assert!(
            empty_turn_tip(&TurnOutcome::Cancelled {
                reason: CancelReason::UserCancel,
            })
            .is_none()
        );
    }

    #[test]
    fn user_visible_output_predicate_matches_renderable_frames() {
        // Frames that render in chat count as visible; lifecycle/metadata frames do not.
        assert!(event_is_user_visible_output(&AgentStreamEvent::Text(TextEventData {
            content: "hi".into(),
        })));
        assert!(event_is_user_visible_output(&tool_call(
            "c",
            "Read",
            ToolCallStatus::Running
        )));
        assert!(!event_is_user_visible_output(&AgentStreamEvent::Finish(
            FinishEventData::default()
        )));
        assert!(!event_is_user_visible_output(&AgentStreamEvent::SegmentBreak));
    }
}

#[cfg(test)]
mod persist_tests {
    //! The pump's persistence hookup — the writes the legacy ACP path performed via
    //! `AcpSessionSyncService` but which this direct-CLI path must do itself. Without
    //! these the resume anchor + mode/model precedence source are never written.
    use super::*;
    use aionui_db::{CreateAcpSessionParams, IAcpSessionRepository, SqliteAcpSessionRepository, init_database_memory};

    // Returns both the repo and the owning Database — the caller binds the Database
    // for the test's lifetime (the cloned SqlitePool keeps the in-memory DB alive).
    pub(super) async fn seeded_repo() -> (Arc<dyn IAcpSessionRepository>, aionui_db::Database) {
        let db = init_database_memory().await.unwrap();
        // The scoped repo authorizes through the conversations parent chain, so
        // seed the owning user + conversation the acp_session row hangs off.
        sqlx::query(
            "INSERT INTO users (id, username, password_hash, created_at, updated_at) \
             VALUES ('user-1', 'user-1', 'hash', 0, 0)",
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO conversations (id, user_id, name, type, status, created_at, updated_at, extra) \
             VALUES ('conv-1', 'user-1', 'conv-1', 'acp', 'pending', 0, 0, '{}')",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let repo: Arc<dyn IAcpSessionRepository> = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
        repo.create(&CreateAcpSessionParams {
            user_id: "user-1",
            conversation_id: "conv-1",
            agent_source: "builtin",
            agent_id: "claude",
        })
        .await
        .unwrap();
        (repo, db)
    }

    fn usage(total: u64, cost: Option<f64>, window: Option<u64>) -> SessionEvent {
        SessionEvent::UsageDelta {
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: total,
            cost_usd: cost,
            context_window: window,
            breakdown: Default::default(),
        }
    }

    async fn stored_usage(repo: &dyn IAcpSessionRepository) -> serde_json::Value {
        let state = repo
            .load_runtime_state_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("runtime state exists");
        serde_json::from_str(state.context_usage_json.as_deref().expect("context_usage written")).unwrap()
    }

    /// Defect 1: claude reports usage on the `result` frame, which lands AFTER the
    /// turn's relay has broken on Finish. The pump is session-scoped and still
    /// running, so the write must land regardless of turn lifecycle. The event
    /// ORDER matters — a test that persisted a lone UsageDelta would not exercise
    /// the bug at all.
    #[tokio::test]
    async fn usage_arriving_after_the_turn_ended_is_still_persisted() {
        let (repo, _db) = seeded_repo().await;
        // The turn terminates first...
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            },
        )
        .await;
        // ...and only then does claude's usage arrive.
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &usage(26_420, Some(0.117), Some(1_000_000)),
        )
        .await;

        let stored = stored_usage(repo.as_ref()).await;
        assert_eq!(stored["used"], 26_420, "late usage must still reach the snapshot");
        assert_eq!(stored["size"], 1_000_000, "the context window rides along as `size`");
        assert_eq!(stored["cost"]["amount"], 0.117);
        assert_eq!(stored["cost"]["currency"], "USD");
    }

    /// Writes MERGE. codex reports no cost at all and can report
    /// `modelContextWindow: null`, so a later sizeless/costless report must not
    /// blank a window the previous one established — that would make the indicator
    /// lose its denominator mid-conversation.
    #[tokio::test]
    async fn sizeless_costless_update_keeps_the_known_window_and_cost() {
        let (repo, _db) = seeded_repo().await;
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &usage(11_013, Some(0.5), Some(258_400)),
        )
        .await;
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &usage(11_030, None, None)).await;

        let stored = stored_usage(repo.as_ref()).await;
        assert_eq!(stored["used"], 11_030, "`used` always takes the newer value");
        assert_eq!(stored["size"], 258_400, "a sizeless update must not blank the window");
        assert_eq!(
            stored["cost"]["amount"], 0.5,
            "a costless update must not blank the cost"
        );
    }

    /// A `/compact` turn ends with an all-zero `usage` object (live-captured on
    /// claude 2.1.220: `num_turns: 0`, every token bucket 0, `total_cost_usd`
    /// unchanged). Recording it wiped the real figure to `used: 0` — observed in
    /// the wild as "the indicator showed 0, then vanished". The zero report must be
    /// dropped so the last true reading survives until the next real turn.
    #[tokio::test]
    async fn zero_usage_after_compaction_does_not_wipe_the_real_figure() {
        let (repo, _db) = seeded_repo().await;
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &usage(26_420, Some(0.0133), Some(1_000_000)),
        )
        .await;
        // The compaction turn: every token bucket 0, while cost reports what the
        // compaction itself spent (live-captured 0.0131 on a SUCCESSFUL compact; a
        // rejected one and `/clear` both report 0 — see `informative_usage`).
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &usage(0, Some(0.0133), Some(1_000_000)),
        )
        .await;

        let stored = stored_usage(repo.as_ref()).await;
        assert_eq!(
            stored["used"], 26_420,
            "a zero-token turn must not overwrite real occupancy"
        );
        assert_eq!(stored["size"], 1_000_000);
    }

    /// The live frame must match what the renderer actually switches on.
    /// `useAcpMessage.ts` handles `case 'acp_context_usage'`, reads `data.used`
    /// into the indicator and `data.size` into `context_limit` (only when > 0), so
    /// the tag and both key names are a hard contract — a rename silently blanks
    /// the indicator rather than failing anything.
    #[test]
    fn broadcast_frame_matches_the_renderer_contract() {
        #[derive(Default)]
        struct Recorder(std::sync::Mutex<Vec<aionui_api_types::WebSocketMessage<serde_json::Value>>>);
        impl EventBroadcaster for Recorder {
            fn broadcast(&self, event: aionui_api_types::WebSocketMessage<serde_json::Value>) {
                self.0.lock().unwrap().push(event);
            }
        }

        let bus = Recorder::default();
        broadcast_usage_frame(&bus, "conv-1", "user-1", &usage(26_420, Some(0.117), Some(1_000_000)));
        let sent = bus.0.lock().unwrap();
        let msg = sent.first().expect("one frame broadcast");
        assert_eq!(msg.name, "message.stream");
        assert_eq!(
            msg.data["type"], "acp_context_usage",
            "renderer switches on this exact tag"
        );
        assert_eq!(msg.data["data"]["used"], 26_420);
        assert_eq!(msg.data["data"]["size"], 1_000_000, "drives context_limit");
        assert_eq!(msg.data["conversation_id"], "conv-1");
    }

    /// The gate is shared by the snapshot and the live broadcast, so a report can
    /// never be pushed to the UI without also being stored.
    ///
    /// Zero-token reports with NO positive metadata are dropped (rejected `/compact`,
    /// `/clear`), while zero-token reports carrying positive `cost_usd`, positive
    /// `context_window`, or non-empty `breakdown` are accepted for metadata-only
    /// merge (without overwriting an existing non-zero `used`).
    #[test]
    fn informative_usage_gates_zero_reports_only() {
        assert!(
            informative_usage(&usage(0, None, None)).is_none(),
            "a completely empty zero-token report says nothing about occupancy"
        );
        assert!(
            informative_usage(&usage(0, Some(0.0), Some(0))).is_none(),
            "zero cost and zero window carry no metadata"
        );
        assert!(
            informative_usage(&usage(0, Some(1.0), Some(200_000))).is_some(),
            "metadata-bearing zero-token report is accepted to merge cost/window without clobbering used"
        );
        assert!(informative_usage(&usage(11_030, None, Some(258_400))).is_some());
    }

    #[tokio::test]
    async fn metadata_only_usage_merges_without_overwriting_existing_used() {
        let (repo, _db) = seeded_repo().await;
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &usage(22_000, None, Some(1_048_576))).await;
        let meta_only = SessionEvent::UsageDelta {
            input_tokens: 2_140,
            output_tokens: 17,
            total_tokens: 0,
            cost_usd: Some(0.09),
            context_window: None,
            breakdown: aionui_session::UsageBreakdown {
                cached_read_tokens: 14_805,
                cached_write_tokens: 0,
                thought_tokens: 15,
            },
        };
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &meta_only).await;

        let stored = stored_usage(repo.as_ref()).await;
        assert_eq!(
            stored["used"], 22_000,
            "existing non-zero occupancy must survive metadata-only merge"
        );
        assert_eq!(stored["size"], 1_048_576);
        assert_eq!(stored["cost"]["amount"], 0.09);
        assert_eq!(stored["_meta"]["cached_read_tokens"], 14_805);

        let translated = translate_event(meta_only, "conv-1", false);
        let Some(AgentStreamEvent::AcpContextUsage(frame)) = translated.into_iter().next() else {
            panic!("expected AcpContextUsage for metadata-only UsageDelta");
        };
        assert!(
            frame.get("used").is_none(),
            "metadata-only live frame must omit `used` so frontend keeps existing occupancy: {frame}"
        );
        assert_eq!(frame["_meta"]["cached_read_tokens"], 14_805);
    }

    #[tokio::test]
    async fn zero_usage_update_plus_result_metadata_never_populates_used() {
        let (repo, _db) = seeded_repo().await;
        // Turn 1 emits `usage_update { used: 0, size: 1_048_576 }` followed by
        // metadata-only `result.usage` (`total_tokens: 0`, cost + breakdown).
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &usage(0, None, Some(1_048_576))).await;
        let result_meta = SessionEvent::UsageDelta {
            input_tokens: 900,
            output_tokens: 100,
            total_tokens: 0,
            cost_usd: Some(0.015),
            context_window: None,
            breakdown: aionui_session::UsageBreakdown {
                cached_read_tokens: 4_000,
                cached_write_tokens: 0,
                thought_tokens: 20,
            },
        };
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &result_meta).await;

        let stored = stored_usage(repo.as_ref()).await;
        assert!(
            stored.get("used").is_none(),
            "result.usage after zero usage_update must never fabricate `used`: {stored}"
        );
        assert_eq!(stored["size"], 1_048_576);
        assert_eq!(stored["cost"]["amount"], 0.015);
        assert_eq!(stored["_meta"]["cached_read_tokens"], 4_000);
    }

    #[tokio::test]
    async fn session_info_context_usage_updates_persisted_snapshot_and_clears_stale_breakdown() {
        let (repo, _db) = seeded_repo().await;
        let pre_compact = SessionEvent::UsageDelta {
            input_tokens: 500,
            output_tokens: 100,
            total_tokens: 140_000,
            cost_usd: Some(0.5),
            context_window: Some(1_000_000),
            breakdown: aionui_session::UsageBreakdown {
                cached_read_tokens: 120_000,
                cached_write_tokens: 1_000,
                thought_tokens: 80,
            },
        };
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &pre_compact).await;

        let post_compact = SessionEvent::SessionInfo {
            context_usage: Some(aionui_session::ContextUsage {
                used: 23_779,
                max: 1_000_000,
                categories: Vec::new(),
            }),
            cost_text: None,
        };
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &post_compact).await;

        let stored = stored_usage(repo.as_ref()).await;
        assert_eq!(
            stored["used"], 23_779,
            "post-compaction SessionInfo must drop occupancy immediately"
        );
        assert_eq!(stored["size"], 1_000_000);
        assert_eq!(stored["cost"]["amount"], 0.5, "session-cumulative cost is preserved");
        assert!(
            stored.get("_meta").is_none(),
            "stale pre-compaction breakdown must be cleared when new occupancy has none: {stored}"
        );
    }

    /// Defect 3: after a conversation switch the task is rebuilt with no in-memory
    /// usage, so `get_usage` must serve the value straight out of the snapshot —
    /// otherwise the indicator sits blank until the next turn produces fresh usage.
    #[tokio::test]
    async fn get_usage_serves_the_persisted_snapshot_on_a_cold_task() {
        let (repo, _db) = seeded_repo().await;
        persist_side_effects(repo.as_ref(), "user-1", "conv-1", &usage(47_579, None, Some(258_400))).await;

        // A freshly built task: nothing in memory, only the repo.
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/tmp".into(),
            Arc::new(super::pump_tests::StaticCapsBackend),
            Some(repo.clone()),
        );
        let served = task.get_usage().await.unwrap().expect("cold task serves the snapshot");
        assert_eq!(served["used"], 47_579);
        assert_eq!(served["size"], 258_400);
    }

    #[tokio::test]
    async fn backend_bound_persists_resume_anchor() {
        let (repo, _db) = seeded_repo().await;
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &SessionEvent::BackendBound {
                backend_session_id: Some("bsid-abc".into()),
            },
        )
        .await;
        let row = repo
            .get_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("row exists");
        assert_eq!(
            row.session_id.as_deref(),
            Some("bsid-abc"),
            "BackendBound must write the resume anchor build_session_instance reads back"
        );
    }

    #[tokio::test]
    async fn backend_bound_none_does_not_clobber_anchor() {
        let (repo, _db) = seeded_repo().await;
        repo.update_session_id_for_user("user-1", "conv-1", "bsid-existing")
            .await
            .unwrap();
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &SessionEvent::BackendBound {
                backend_session_id: None,
            },
        )
        .await;
        let row = repo
            .get_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("row exists");
        assert_eq!(
            row.session_id.as_deref(),
            Some("bsid-existing"),
            "BackendBound{{None}} (lost-backend self-heal) must leave the stored anchor intact"
        );
    }

    #[tokio::test]
    async fn config_changed_persists_mode_and_model() {
        let (repo, _db) = seeded_repo().await;
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &SessionEvent::ConfigChanged {
                mode: Some("plan".into()),
                model: Some("claude-opus-4-8".into()),
            },
        )
        .await;
        let state = repo
            .load_runtime_state_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("runtime state");
        assert_eq!(state.current_mode_id.as_deref(), Some("plan"));
        assert_eq!(state.current_model_id.as_deref(), Some("claude-opus-4-8"));
    }

    // #4: a `set_config_option("effort", ...)` must persist the level into
    // config_selections — claude emits NO ConfigChanged for effort, so unless
    // set_config_option writes it directly, effort is lost across respawn/resume.
    // This drives the real chokepoint (a task built around a NoStreamBackend + the
    // seeded repo) and asserts the level lands in the persisted config_selections.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_config_option_effort_persists_into_config_selections() {
        use super::pump_tests::StaticCapsBackend;
        let (repo, _db) = seeded_repo().await;
        let backend: Arc<dyn SessionBackend> = Arc::new(StaticCapsBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            Some(repo.clone()),
        );

        let resp = task.set_config_option("effort", "high").await.unwrap();
        assert!(
            matches!(
                resp.confirmation,
                aionui_api_types::ConfigOptionConfirmation::CommandAck
            ),
            "effort reports CommandAck (no picker current_value to observe)"
        );

        // Persisted under the effort key so build_session_instance can re-apply it.
        let state = repo
            .load_runtime_state_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("runtime state");
        let selections: std::collections::HashMap<String, String> = serde_json::from_str(
            state
                .config_selections_json
                .as_deref()
                .expect("config_selections persisted"),
        )
        .unwrap();
        assert_eq!(
            selections.get(EFFORT_CONFIG_KEY).map(String::as_str),
            Some("high"),
            "the chosen effort must be persisted into config_selections"
        );
    }

    /// A backend whose dispatch reports the session as gone (codex resume-poison:
    /// `bound_thread_within` fails fast after a rejected thread/resume).
    struct DeadSessionBackend;

    #[async_trait::async_trait]
    impl SessionBackend for DeadSessionBackend {
        fn has_positive_resume_failure_proof(&self) -> bool {
            true
        }

        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Err(BackendError::SessionNotFound(
                "codex thread/resume failed: no rollout found for thread id th-dead".into(),
            ))
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
    }

    // ELECTRON-3Q0 fix B2: a DISPATCH-time dead-session error never becomes a
    // `TurnResult` on the event pump, so the stream-side self-heal
    // (`is_dead_resume_anchor`) cannot clear the anchor for it. send_message must
    // clear it directly and classify the failure as the retryable
    // UserAgentSessionNotFound so the turn orchestrator auto-replays (Fresh).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_dispatch_session_not_found_clears_anchor_and_classifies() {
        let (repo, _db) = seeded_repo().await;
        repo.update_session_id_for_user("user-1", "conv-1", "dead-anchor")
            .await
            .unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(DeadSessionBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            Some(repo.clone()),
        );

        let err = crate::agent_task::IAgentTask::send_message(
            task.as_ref(),
            SendMessageData {
                content: "hi".into(),
                msg_id: "m1".into(),
                turn_id: None,
                files: Vec::new(),
                inject_skills: Vec::new(),
            },
        )
        .await
        .expect_err("dispatch fails with SessionNotFound");

        assert_eq!(
            err.code(),
            Some(aionui_api_types::AgentErrorCode::UserAgentSessionNotFound),
            "classified as the retryable session-not-found so TurnRecoveryPolicy replays once"
        );
        let row = repo
            .get_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("row exists");
        assert!(
            row.session_id.is_none(),
            "a dispatch-time dead session must clear the resume anchor — the replay/next send opens Fresh"
        );
    }

    // A backend that advertises per-model reasoning efforts (claude `supportedEffortLevels`),
    // used to prove the effort axis is surfaced to the frontend picker. The prior gap:
    // `get_config_options` emitted only mode+model, so the origin frontend's
    // `deriveSelectOption(..., 'thought_level', ['reasoning_effort'])` found nothing and the
    // top-right selector never showed a thinking/effort group even though claude advertises
    // it and the backend can set it.
    use aionui_session::{
        Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope,
    };
    use futures_util::stream::BoxStream;

    struct EffortCapsBackend;

    #[async_trait::async_trait]
    impl SessionBackend for EffortCapsBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            use aionui_session::ModelInfo;
            Capabilities {
                available_models: vec![
                    ModelInfo {
                        id: "opus".into(),
                        name: "Opus".into(),
                        description: None,
                        reasoning_efforts: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
                    },
                    ModelInfo {
                        id: "haiku".into(),
                        name: "Haiku".into(),
                        description: None,
                        reasoning_efforts: vec![],
                    },
                ],
                current_model: Some("opus".into()),
                ..Default::default()
            }
        }
    }

    // The effort ("thought level") axis MUST be surfaced as a config option so the origin
    // frontend renders it in the top-right model selector (parity with the ACP path's
    // `thought_level` option). Asserts the exact shape the frontend keys off: category
    // `thought_level`, id `reasoning_effort`, and the current model's advertised levels.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_config_options_surfaces_reasoning_effort_for_current_model() {
        let backend: Arc<dyn SessionBackend> = Arc::new(EffortCapsBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let snapshot = task.get_config_options().await.unwrap();
        let effort = snapshot
            .config_options
            .iter()
            .find(|o| o.category.as_deref() == Some("thought_level"))
            .expect("effort axis must be surfaced as a thought_level config option");
        assert_eq!(
            effort.id, "reasoning_effort",
            "canonical id the frontend fallback matches"
        );
        assert_eq!(effort.option_type, "select");
        let values: Vec<&str> = effort.options.iter().map(|o| o.value.as_str()).collect();
        assert_eq!(
            values,
            vec!["low", "medium", "high", "max"],
            "the current model's advertised efforts"
        );
    }

    // A model with no advertised efforts (claude `haiku`) must NOT get an effort option —
    // an empty select would render a dead, choice-less group.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_config_options_omits_effort_when_current_model_has_none() {
        struct HaikuCurrentBackend;
        #[async_trait::async_trait]
        impl SessionBackend for HaikuCurrentBackend {
            async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: 0,
                })
            }
            fn events(&self) -> BoxStream<'static, SessionEnvelope> {
                use futures_util::StreamExt as _;
                futures_util::stream::empty().boxed()
            }
            fn capabilities(&self) -> Capabilities {
                use aionui_session::ModelInfo;
                Capabilities {
                    available_models: vec![ModelInfo {
                        id: "haiku".into(),
                        name: "Haiku".into(),
                        description: None,
                        reasoning_efforts: vec![],
                    }],
                    current_model: Some("haiku".into()),
                    ..Default::default()
                }
            }
        }
        let backend: Arc<dyn SessionBackend> = Arc::new(HaikuCurrentBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let snapshot = task.get_config_options().await.unwrap();
        assert!(
            snapshot
                .config_options
                .iter()
                .all(|o| o.category.as_deref() != Some("thought_level")),
            "a model with no advertised efforts must not surface an (empty) effort option"
        );
    }

    // Setting effort must read back as Observed with the requested level (the frontend's
    // `hasObservedValue` contract), driven by the optimistic override — claude emits no
    // effort echo, so without the override the switch would downgrade to command_ack and
    // the frontend would reject it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_config_option_effort_returns_observed_via_override() {
        let (repo, _db) = seeded_repo().await;
        let backend: Arc<dyn SessionBackend> = Arc::new(EffortCapsBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            Some(repo),
        );
        let resp = task.set_config_option("reasoning_effort", "high").await.unwrap();
        assert!(
            matches!(resp.confirmation, aionui_api_types::ConfigOptionConfirmation::Observed),
            "effort switch must be Observed (optimistic override), not command_ack"
        );
        let effort = resp
            .config_options
            .as_ref()
            .and_then(|opts| opts.iter().find(|o| o.category.as_deref() == Some("thought_level")))
            .expect("effort option in the observed snapshot");
        assert_eq!(
            effort.current_value.as_deref(),
            Some("high"),
            "the requested level is highlighted"
        );
    }

    // ── Defect 2: dead-resume-anchor self-heal ────────────────────────────
    // A turn that fails *because* the stored backend session no longer resolves must
    // NULL that anchor, or every subsequent send re-resumes the same dead id and the
    // conversation wedges forever. This restores the self-heal the direct-CLI path
    // dropped (clean-slate `Orchestrator` BackendBound{None}; legacy ACP
    // rebuild_after_session_not_found → clear_session_id).

    fn errored_turn(text: &str) -> SessionEvent {
        use aionui_session::{StopReason, TurnOutcome};
        SessionEvent::TurnResult {
            is_error: true,
            api_error_status: None,
            result_text: text.into(),
            epoch: 0,
            outcome: TurnOutcome::Completed {
                stop_reason: StopReason::EndTurn,
            },
        }
    }

    #[tokio::test]
    async fn no_conversation_found_clears_dead_anchor() {
        let (repo, _db) = seeded_repo().await;
        repo.update_session_id_for_user("user-1", "conv-1", "dead-sid")
            .await
            .unwrap();
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &errored_turn("No conversation found with session ID dead-sid"),
        )
        .await;
        let row = repo
            .get_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("row exists");
        assert_eq!(
            row.session_id, None,
            "an unrecoverable resume error must null the dead anchor so the next turn opens Fresh"
        );
    }

    #[tokio::test]
    async fn error_during_execution_clears_dead_anchor() {
        let (repo, _db) = seeded_repo().await;
        repo.update_session_id_for_user("user-1", "conv-1", "dead-sid")
            .await
            .unwrap();
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &errored_turn("error_during_execution"),
        )
        .await;
        let row = repo
            .get_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("row exists");
        assert_eq!(
            row.session_id, None,
            "error_during_execution is a structural resume failure"
        );
    }

    #[tokio::test]
    async fn ordinary_error_keeps_anchor() {
        let (repo, _db) = seeded_repo().await;
        repo.update_session_id_for_user("user-1", "conv-1", "live-sid")
            .await
            .unwrap();
        // A normal tool/turn error is NOT a resume failure — the anchor is still good.
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &errored_turn("the Bash tool exited with code 1"),
        )
        .await;
        let row = repo
            .get_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("row exists");
        assert_eq!(
            row.session_id.as_deref(),
            Some("live-sid"),
            "an ordinary error must NOT clear a still-valid resume anchor"
        );
    }

    #[tokio::test]
    async fn cancelled_turn_keeps_anchor_even_with_matching_text() {
        use aionui_session::{CancelReason, TurnOutcome};
        let (repo, _db) = seeded_repo().await;
        repo.update_session_id_for_user("user-1", "conv-1", "live-sid")
            .await
            .unwrap();
        // claude reports a user interrupt as is_error with cancel-noise text; the
        // anchor is still good, so a cancel must never trigger the self-heal.
        persist_side_effects(
            repo.as_ref(),
            "user-1",
            "conv-1",
            &SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                result_text: "error_during_execution".into(),
                epoch: 0,
                outcome: TurnOutcome::Cancelled {
                    reason: CancelReason::UserCancel,
                },
            },
        )
        .await;
        let row = repo
            .get_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .expect("row exists");
        assert_eq!(
            row.session_id.as_deref(),
            Some("live-sid"),
            "a user-cancelled turn must NOT clear the anchor"
        );
    }

    // Pure classification matrix for the FCIS core, independent of the DB.
    #[test]
    fn is_dead_resume_anchor_matrix() {
        use aionui_session::{CancelReason, StopReason, TurnOutcome};
        let completed = |is_error: bool, text: &str| SessionEvent::TurnResult {
            is_error,
            api_error_status: None,
            result_text: text.into(),
            epoch: 0,
            outcome: TurnOutcome::Completed {
                stop_reason: StopReason::EndTurn,
            },
        };
        // Structural resume failures → dead anchor.
        assert!(is_dead_resume_anchor(&completed(
            true,
            "No conversation found: dead-sid"
        )));
        assert!(is_dead_resume_anchor(&completed(true, "error_during_execution")));
        // is_error:false is never a dead anchor, even with matching text.
        assert!(!is_dead_resume_anchor(&completed(false, "No conversation found")));
        // Ordinary error text is not a resume failure.
        assert!(!is_dead_resume_anchor(&completed(true, "tool call failed")));
        // A user-cancel is excluded even when the noise text matches.
        assert!(!is_dead_resume_anchor(&SessionEvent::TurnResult {
            is_error: true,
            api_error_status: None,
            result_text: "error_during_execution".into(),
            epoch: 0,
            outcome: TurnOutcome::Cancelled {
                reason: CancelReason::UserCancel,
            },
        }));
        // Non-TurnResult events are never dead anchors.
        assert!(!is_dead_resume_anchor(&SessionEvent::BackendBound {
            backend_session_id: Some("x".into()),
        }));
    }

    #[tokio::test]
    async fn event_pump_requires_positive_resume_error_proof_before_clearing_anchor() {
        use aionui_api_types::AgentHandshake;
        use aionui_session::{
            Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope,
            TurnOutcome,
        };
        use futures_util::StreamExt as _;
        use futures_util::stream::BoxStream;

        struct FlaggedResumeBackend {
            events: Vec<SessionEnvelope>,
        }

        #[async_trait::async_trait]
        impl SessionBackend for FlaggedResumeBackend {
            async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::Started,
                    turn_gen: 1,
                })
            }

            fn events(&self) -> BoxStream<'static, SessionEnvelope> {
                futures_util::stream::iter(self.events.clone()).boxed()
            }

            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
        }

        let matching_error = |turn_gen, outcome| SessionEnvelope {
            session_id: "conv-1".into(),
            turn_gen,
            event: SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                result_text: "No conversation found with session ID live-sid".into(),
                epoch: turn_gen,
                outcome,
            },
        };

        // 1. Legacy / stage-unaware backend (`resume_error_flag == None`) MUST preserve `"live-sid"` (`R12`).
        let (repo_none, _db_none) = seeded_repo().await;
        repo_none
            .update_session_id_for_user("user-1", "conv-1", "live-sid")
            .await
            .unwrap();
        let task_none = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Antigravity,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            Arc::new(FlaggedResumeBackend {
                events: vec![matching_error(1, TurnOutcome::Failed)],
            }),
            Some(repo_none.clone()),
            &AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Resume("live-sid".into()),
        );
        if let Some(handle) = task_none.pump_handle.lock().await.take() {
            handle.await.unwrap();
        }
        task_none.kill_and_wait(None).await;
        let row_none = repo_none.get_for_user("user-1", "conv-1").await.unwrap().unwrap();
        assert_eq!(
            row_none.session_id.as_deref(),
            Some("live-sid"),
            "missing per-turn resume failure proof must fail-safe preserve persisted anchor (R12)"
        );

        // 2. Backend with positive resume-stage failure proof (`Some(true)`) clears the dead anchor via CAS.
        let (repo_true, _db_true) = seeded_repo().await;
        repo_true
            .update_session_id_for_user("user-1", "conv-1", "live-sid")
            .await
            .unwrap();
        let task_true = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Antigravity,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            Arc::new(FlaggedResumeBackend {
                events: vec![
                    matching_error(1, TurnOutcome::ResumeFailed),
                    matching_error(2, TurnOutcome::Failed),
                ],
            }),
            Some(repo_true.clone()),
            &AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Resume("live-sid".into()),
        );
        if let Some(handle) = task_true.pump_handle.lock().await.take() {
            handle.await.unwrap();
        }
        task_true.kill_and_wait(None).await;
        let row_true = repo_true.get_for_user("user-1", "conv-1").await.unwrap().unwrap();
        assert_eq!(
            row_true.session_id, None,
            "positive per-turn resume failure proof must conditionally clear dead resume anchor"
        );
    }

    #[tokio::test]
    async fn send_dispatch_handshake_timeout_reports_agent_startup() {
        const DETAIL: &str = "acp sessionId not bound (initialize response not received within handshake budget)";

        struct HandshakeTimeoutBackend;

        #[async_trait::async_trait]
        impl SessionBackend for HandshakeTimeoutBackend {
            async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
                assert!(matches!(command, Command::Send { .. }));
                Err(BackendError::HandshakeTimeout(DETAIL.into()))
            }

            fn events(&self) -> BoxStream<'static, SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }

            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
        }

        let task = SessionAgentTask::new(
            AgentType::Antigravity,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            Arc::new(HandshakeTimeoutBackend),
            None,
        );
        let err = task
            .send_message(SendMessageData {
                content: "hi".into(),
                msg_id: "m1".into(),
                turn_id: None,
                files: Vec::new(),
                inject_skills: Vec::new(),
            })
            .await
            .expect_err("dispatch fails with HandshakeTimeout");

        assert_eq!(
            err.code(),
            Some(aionui_api_types::AgentErrorCode::UserAgentHandshakeTimeout)
        );
        let detail = err.stream_error().detail.as_deref().expect("handshake detail");
        assert!(detail.starts_with("send: "), "{detail}");
        assert!(detail.ends_with(DETAIL), "{detail}");
    }

    #[tokio::test]
    async fn send_dispatch_post_bind_config_or_pipe_timeout_stays_non_startup() {
        struct FixedHandshakeTimeoutBackend(&'static str);

        #[async_trait::async_trait]
        impl SessionBackend for FixedHandshakeTimeoutBackend {
            async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
                assert!(matches!(command, Command::Send { .. }));
                Err(BackendError::HandshakeTimeout(self.0.into()))
            }

            fn events(&self) -> BoxStream<'static, SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }

            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
        }

        for detail in [
            "mode→auto timed out waiting for ACP response",
            "acp stdin write timed out (child pipe stalled)",
        ] {
            let task = SessionAgentTask::new(
                AgentType::Antigravity,
                "conv-1".into(),
                "user-1".into(),
                "/w".into(),
                Arc::new(FixedHandshakeTimeoutBackend(detail)),
                None,
            );
            let err = task
                .send_message(SendMessageData {
                    content: "hi".into(),
                    msg_id: "m1".into(),
                    turn_id: None,
                    files: Vec::new(),
                    inject_skills: Vec::new(),
                })
                .await
                .expect_err("dispatch fails with HandshakeTimeout");

            assert_eq!(
                err.code(),
                Some(aionui_api_types::AgentErrorCode::UserLlmProviderTimeout),
                "{detail}"
            );
            assert_eq!(err.stream_error().detail.as_deref(), Some(detail), "{detail}");
        }
    }
}

#[cfg(test)]
mod pump_tests {
    //! End-to-end pump tests over a scripted `SessionBackend`: they assert the
    //! forwarded `AgentStreamEvent` sequence for a realistic claude event stream,
    //! locking in the ACP-alignment fixes found by the live frame-by-frame A/B
    //! (Start emitted by send_message before dispatch; opening ConfigChanged
    //! suppressed; Finish carries the CLI session id learned from BackendBound).
    use super::*;
    use aionui_session::{
        Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope, SessionEvent,
    };
    use futures_util::stream::BoxStream;

    /// Emits a fixed script on `events()`; `dispatch(Send)` admits a turn.
    struct ScriptBackend(Vec<SessionEnvelope>);

    #[async_trait::async_trait]
    impl SessionBackend for ScriptBackend {
        async fn dispatch(&self, c: Command) -> Result<CommandReceipt, BackendError> {
            let admission = match c {
                Command::Send { .. } => Admission::Started,
                _ => Admission::NoTurn,
            };
            Ok(CommandReceipt {
                accepted: true,
                admission,
                turn_gen: 1,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::iter(self.0.clone()).boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
    }

    /// Backend that records every dispatched Command and advertises
    /// image-capable prompt blocks — for asserting the media partition at
    /// the Command::Send boundary.
    struct RecordingBackend {
        commands: std::sync::Mutex<Vec<Command>>,
        blocks: aionui_session::BlockSet,
    }

    #[async_trait::async_trait]
    impl SessionBackend for RecordingBackend {
        async fn dispatch(&self, c: Command) -> Result<CommandReceipt, BackendError> {
            let admission = match c {
                Command::Send { .. } => Admission::Started,
                _ => Admission::NoTurn,
            };
            self.commands.lock().unwrap().push(c);
            Ok(CommandReceipt {
                accepted: true,
                admission,
                turn_gen: 1,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::iter(Vec::new()).boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                prompt_blocks: self.blocks,
                ..Capabilities::default()
            }
        }
    }

    async fn run_detach_script(
        turn_gen: u64,
        send_in_flight: bool,
        preceding_events: Vec<SessionEvent>,
    ) -> (Arc<SessionAgentTask>, Vec<AgentStreamEvent>) {
        let mut script = preceding_events;
        script.push(SessionEvent::Detached {
            exit: Some(aionui_session::ExitStatusLite {
                code: Some(1),
                signal: None,
            }),
            redacted_summary: None,
        });
        let backend = Arc::new(ScriptBackend(
            script
                .into_iter()
                .map(|event| SessionEnvelope {
                    session_id: "conv-1".into(),
                    turn_gen,
                    event,
                })
                .collect(),
        ));
        let task = SessionAgentTask::new(
            AgentType::Codex,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let mut rx = task.subscribe();
        if send_in_flight {
            task.runtime.mint_stream_gen();
        }
        // On the current-thread runtime, the subscription and generation are set
        // before the pump first polls the script.
        task.pump_handle.lock().await.take().unwrap().await.unwrap();
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        (task, events)
    }

    fn detach_script_terminals(events: &[AgentStreamEvent]) -> Vec<&AgentStreamEvent> {
        events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::Error(_) | AgentStreamEvent::Finish(_)))
            .collect()
    }

    fn assert_single_disconnect_terminal(events: &[AgentStreamEvent]) {
        let terminals = detach_script_terminals(events);
        assert!(
            matches!(terminals.as_slice(), [AgentStreamEvent::Error(error)]
                if error.code == Some(aionui_api_types::AgentErrorCode::UserAgentDisconnected)),
            "expected one disconnect terminal, got {events:?}"
        );
    }

    #[tokio::test]
    async fn warmup_detached_gen0_no_send_absorbed() {
        let (task, events) = run_detach_script(0, false, vec![]).await;

        assert!(
            detach_script_terminals(&events).is_empty(),
            "unexpected terminal in {events:?}"
        );
        assert_eq!(task.runtime.terminal_seq(), 0);
        assert!(task.runtime.last_terminal.lock().unwrap().is_none());
        assert!(!task.runtime.terminal_flush_pending.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn sending_to_idle_detached_session_returns_retryable_disconnect_before_dispatch() {
        struct DetachedBackend(ScriptBackend);

        #[async_trait::async_trait]
        impl SessionBackend for DetachedBackend {
            async fn dispatch(&self, _: Command) -> Result<CommandReceipt, BackendError> {
                panic!("a detached session must not dispatch a user prompt");
            }

            fn events(&self) -> BoxStream<'static, SessionEnvelope> {
                self.0.events()
            }

            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
        }

        let backend = DetachedBackend(ScriptBackend(vec![env_gen(
            0,
            SessionEvent::Detached {
                exit: None,
                redacted_summary: None,
            },
        )]));
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            Arc::new(backend),
            None,
        );
        task.pump_handle.lock().await.take().unwrap().await.unwrap();

        let message = SendMessageData {
            content: "First prompt".into(),
            msg_id: "first-message".into(),
            turn_id: None,
            files: Vec::new(),
            inject_skills: Vec::new(),
        };
        for after_teardown in [false, true] {
            if after_teardown {
                task.kill_and_wait(Some(AgentKillReason::IdleTimeout)).await;
            }
            let error = task.send_message(message.clone()).await.unwrap_err();
            assert_eq!(error.code(), Some(AgentErrorCode::UserAgentDisconnected));
            assert_eq!(error.stream_error().retryable, Some(true));
        }
    }

    #[tokio::test]
    async fn first_turn_crash_gen1_without_content_still_errors() {
        let (_, events) = run_detach_script(1, false, vec![]).await;

        assert_single_disconnect_terminal(&events);
    }

    #[tokio::test]
    async fn gen0_detached_with_send_in_flight_still_errors() {
        let (_, events) = run_detach_script(0, true, vec![]).await;

        assert_single_disconnect_terminal(&events);
    }

    #[tokio::test]
    async fn pre_send_server_turn_content_then_detached_errors() {
        for activity in [
            SessionEvent::TurnStarted { epoch: 1 },
            SessionEvent::ThoughtDelta {
                item_id: "thought-1".into(),
                text: "thinking".into(),
            },
            SessionEvent::ToolOutputDelta {
                item_id: "tool-1".into(),
                text: "output".into(),
            },
        ] {
            let (_, events) = run_detach_script(0, false, vec![activity]).await;

            assert_single_disconnect_terminal(&events);
        }
    }

    #[tokio::test]
    async fn pre_send_ask_then_detached_errors() {
        let ask = SessionEvent::Ask {
            request_id: "ask-1".into(),
            questions: serde_json::json!({
                "questions": [{
                    "question": "Continue?",
                    "options": [{"label": "Yes"}, {"label": "No"}]
                }]
            }),
        };
        let (_, events) = run_detach_script(0, false, vec![ask]).await;

        assert!(events.iter().any(|event| matches!(event, AgentStreamEvent::Ask(_))));
        assert_single_disconnect_terminal(&events);
    }

    #[tokio::test]
    async fn disconnected_result_and_detached_only_emit_one_stream_terminal() {
        let backend = Arc::new(ScriptBackend(vec![
            SessionEnvelope {
                session_id: "conv-1".into(),
                turn_gen: 1,
                event: SessionEvent::TurnResult {
                    is_error: true,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 1,
                    outcome: aionui_session::TurnOutcome::Disconnected { exit: None },
                },
            },
            SessionEnvelope {
                session_id: "conv-1".into(),
                turn_gen: 1,
                event: SessionEvent::Detached {
                    exit: None,
                    redacted_summary: None,
                },
            },
        ]));
        let task = SessionAgentTask::new(
            AgentType::Antigravity,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let mut events = task.subscribe();
        // The current-thread runtime cannot poll the pump before subscription.
        task.pump_handle.lock().await.take().unwrap().await.unwrap();
        let mut terminals = Vec::new();
        while let Ok(event) = events.try_recv() {
            if matches!(event, AgentStreamEvent::Error(_) | AgentStreamEvent::Finish(_)) {
                terminals.push(event);
            }
        }
        assert!(matches!(&terminals[..], [AgentStreamEvent::Error(error)]
            if error.code == Some(aionui_api_types::AgentErrorCode::UserAgentDisconnected)));
    }

    // Image-capable backend: an image attachment leaves the [[AION_FILES]]
    // text and rides as a native Image block PAIRED with a link to the same
    // file; non-media files keep the path-text + resource-link form.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_partitions_image_into_native_block() {
        let dir = std::env::temp_dir().join("aionui-session-media-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("cat.png");
        std::fs::write(&img, b"catbytes").unwrap();
        let img = img.to_string_lossy().into_owned();
        let pdf = dir.join("doc.pdf");
        std::fs::write(&pdf, b"pdfbytes").unwrap();
        let pdf = pdf.to_string_lossy().into_owned();

        let backend = Arc::new(RecordingBackend {
            commands: std::sync::Mutex::new(Vec::new()),
            blocks: aionui_session::BlockSet {
                text: true,
                image: true,
                audio: false,
                resource: true,
                at_mention: false,
            },
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend.clone() as Arc<dyn SessionBackend>,
            None,
        );
        let marker = aionui_common::constants::AIONUI_FILES_MARKER;
        crate::agent_task::IAgentTask::send_message(
            task.as_ref(),
            SendMessageData {
                content: format!("see\n\n{marker}\n{img}\n{pdf}"),
                msg_id: "m-media".into(),
                turn_id: None,
                files: vec![img.clone(), pdf.clone()],
                inject_skills: Vec::new(),
            },
        )
        .await
        .unwrap();

        let commands = backend.commands.lock().unwrap();
        let Some(Command::Send { content, .. }) = commands.iter().find(|c| matches!(c, Command::Send { .. })) else {
            panic!("expected a Send command");
        };
        assert_eq!(
            content.len(),
            4,
            "text + pdf link + image block + the image's own link: {content:?}"
        );
        let ContentBlock::Text(text) = &content[0] else {
            panic!("expected text first: {content:?}");
        };
        assert_eq!(text, &format!("see\n\n{marker}\n{pdf}"));
        let ContentBlock::ResourceLink { uri, .. } = &content[1] else {
            panic!("expected resource link second: {content:?}");
        };
        assert_eq!(uri, &pdf);
        let ContentBlock::Image { data, media_type } = &content[2] else {
            panic!("expected image block third: {content:?}");
        };
        assert_eq!(data, b"catbytes");
        assert_eq!(media_type, "image/png");
        let ContentBlock::ResourceLink { uri, mime_type } = &content[3] else {
            panic!("expected the image's paired resource link fourth: {content:?}");
        };
        assert_eq!(uri, &img);
        assert_eq!(mime_type.as_deref(), Some("image/png"));
    }

    // Regression guard (Sentry 7677917218): a natively-delivered image must ALSO
    // carry its disk path. Without the paired link the agent sees pixels but has
    // no path for its Read tool — it can look at the image but not open the file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_pairs_image_block_with_resource_link() {
        let dir = std::env::temp_dir().join("aionui-session-media-link-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("qr.png");
        std::fs::write(&img, b"qrbytes").unwrap();
        let img = img.to_string_lossy().into_owned();

        let backend = Arc::new(RecordingBackend {
            commands: std::sync::Mutex::new(Vec::new()),
            blocks: aionui_session::BlockSet {
                text: true,
                image: true,
                audio: false,
                resource: true,
                at_mention: false,
            },
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-link".into(),
            "user-1".into(),
            "/w".into(),
            backend.clone() as Arc<dyn SessionBackend>,
            None,
        );
        let marker = aionui_common::constants::AIONUI_FILES_MARKER;
        crate::agent_task::IAgentTask::send_message(
            task.as_ref(),
            SendMessageData {
                content: format!("replace the qr code\n\n{marker}\n{img}"),
                msg_id: "m-link".into(),
                turn_id: None,
                files: vec![img.clone()],
                inject_skills: Vec::new(),
            },
        )
        .await
        .unwrap();

        let commands = backend.commands.lock().unwrap();
        let Some(Command::Send { content, .. }) = commands.iter().find(|c| matches!(c, Command::Send { .. })) else {
            panic!("expected a Send command");
        };
        assert!(
            content.iter().any(|b| matches!(b, ContentBlock::Image { .. })),
            "image block missing: {content:?}"
        );
        let linked: Vec<&str> = content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::ResourceLink { uri, .. } => Some(uri.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            linked,
            vec![img.as_str()],
            "the image's path must ride along as a resource link: {content:?}"
        );
    }

    // Capability gate: a backend that takes images but NOT resource links must not
    // receive the paired link — `BlockSet::allows` rejects an un-advertised block
    // and that rejection kills the WHOLE Send.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_omits_media_link_when_resource_block_unsupported() {
        let dir = std::env::temp_dir().join("aionui-session-media-link-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("no-link.png");
        std::fs::write(&img, b"pngbytes").unwrap();
        let img = img.to_string_lossy().into_owned();

        let backend = Arc::new(RecordingBackend {
            commands: std::sync::Mutex::new(Vec::new()),
            blocks: aionui_session::BlockSet {
                text: true,
                image: true,
                audio: false,
                resource: false,
                at_mention: false,
            },
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-nolink".into(),
            "user-1".into(),
            "/w".into(),
            backend.clone() as Arc<dyn SessionBackend>,
            None,
        );
        crate::agent_task::IAgentTask::send_message(
            task.as_ref(),
            SendMessageData {
                content: "look".into(),
                msg_id: "m-nolink".into(),
                turn_id: None,
                files: vec![img.clone()],
                inject_skills: Vec::new(),
            },
        )
        .await
        .unwrap();

        let commands = backend.commands.lock().unwrap();
        let Some(Command::Send { content, .. }) = commands.iter().find(|c| matches!(c, Command::Send { .. })) else {
            panic!("expected a Send command");
        };
        assert!(
            content.iter().any(|b| matches!(b, ContentBlock::Image { .. })),
            "image block missing: {content:?}"
        );
        assert!(
            !content.iter().any(|b| matches!(b, ContentBlock::ResourceLink { .. })),
            "must not emit a resource link to a backend that does not advertise it: {content:?}"
        );
    }

    /// A codex detached exec (`source: unifiedExecStartup`) is still RUNNING when
    /// the model ends its prompt turn; the pump must not paint it Canceled — the
    /// command's own completion settles it later. A foreground tool left open at
    /// the same clean turn end must still be cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clean_turn_end_keeps_detached_exec_card_but_cancels_others() {
        use aionui_session::TurnOutcome;
        let detached = SessionEvent::ToolCall {
            tool_use_id: "call-detached".into(),
            name: "commandExecution".into(),
            subagent: aionui_session::SubagentKind::Inline,
            input: serde_json::json!({
                "type": "commandExecution",
                "command": "/bin/zsh -lc 'bun run build'",
                "status": "inProgress",
                "source": "unifiedExecStartup"
            }),
            parent_tool_use_id: None,
        };
        let foreground = SessionEvent::ToolCall {
            tool_use_id: "call-plain".into(),
            name: "fileChange".into(),
            subagent: aionui_session::SubagentKind::Inline,
            input: serde_json::json!({ "type": "fileChange" }),
            parent_tool_use_id: None,
        };
        let clean_end = SessionEvent::TurnResult {
            is_error: false,
            api_error_status: None,
            result_text: String::new(),
            epoch: 0,
            outcome: TurnOutcome::Completed {
                stop_reason: aionui_session::StopReason::EndTurn,
            },
        };
        let backend: Arc<dyn SessionBackend> =
            Arc::new(ScriptBackend(vec![env(detached), env(foreground), env(clean_end)]));
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let mut rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        let _ = task;

        let mut canceled: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1500);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Ok(AgentStreamEvent::ToolCall(data))) if data.status == ToolCallStatus::Canceled => {
                    canceled.push(data.call_id);
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(
            !canceled.iter().any(|id| id == "call-detached"),
            "detached exec card must survive a clean turn end, got cancels: {canceled:?}"
        );
        assert!(
            canceled.iter().any(|id| id == "call-plain"),
            "a non-detached tool left open must still be cancelled, got: {canceled:?}"
        );
    }

    /// The detached exec's terminal lands MINUTES after the turn ended. The
    /// per-turn name map must keep the entry for calls left open, or the late
    /// frame goes out nameless and the card re-renders with a blank title.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_terminal_of_a_kept_open_exec_still_carries_the_tool_name() {
        use aionui_session::TurnOutcome;
        let detached = SessionEvent::ToolCall {
            tool_use_id: "call-detached".into(),
            name: "commandExecution".into(),
            subagent: aionui_session::SubagentKind::Inline,
            input: serde_json::json!({ "type": "commandExecution", "source": "unifiedExecStartup" }),
            parent_tool_use_id: None,
        };
        let clean_end = SessionEvent::TurnResult {
            is_error: false,
            api_error_status: None,
            result_text: String::new(),
            epoch: 0,
            outcome: TurnOutcome::Completed {
                stop_reason: aionui_session::StopReason::EndTurn,
            },
        };
        let late_result = SessionEvent::ToolResult {
            tool_use_id: "call-detached".into(),
            is_error: false,
            content: vec![],
            parent_tool_use_id: None,
        };
        let backend: Arc<dyn SessionBackend> =
            Arc::new(ScriptBackend(vec![env(detached), env(clean_end), env(late_result)]));
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let mut rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        let _ = task;

        let mut terminal_names: Vec<String> = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1500);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Ok(AgentStreamEvent::ToolCall(data)))
                    if data.call_id == "call-detached" && data.status == ToolCallStatus::Completed =>
                {
                    terminal_names.push(data.name.clone());
                }
                Ok(Ok(_)) => {}
                _ => break,
            }
        }
        assert!(
            terminal_names.iter().any(|n| n == "commandExecution"),
            "late terminal must keep the tool name, got: {terminal_names:?}"
        );
    }

    fn env(event: SessionEvent) -> SessionEnvelope {
        env_gen(1, event)
    }

    fn env_gen(turn_gen: u64, event: SessionEvent) -> SessionEnvelope {
        SessionEnvelope {
            session_id: "conv-1".into(),
            turn_gen,
            event,
        }
    }

    /// Like `ScriptBackend`, but holds every scripted frame until its `gate` is
    /// released — so a test can `subscribe()` to the task BEFORE any frame is
    /// pumped. This deterministically closes a subscribe-vs-pump race: the pump is
    /// spawned inside `build()` (it calls `events()` and starts polling at once), and
    /// on a `multi_thread` runtime it can otherwise emit — and DROP — frames before the
    /// test's `subscribe()` runs, because the broadcast channel keeps no pre-subscribe
    /// buffer. `drain_script` subscribes first, THEN releases the gate. This mirrors
    /// production, where the backend's event stream is subscribed at open but stays
    /// silent until the CLI emits (well after the frontend's WS subscribe).
    struct GatedScriptBackend {
        script: Vec<SessionEnvelope>,
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl SessionBackend for GatedScriptBackend {
        async fn dispatch(&self, c: Command) -> Result<CommandReceipt, BackendError> {
            let admission = match c {
                Command::Send { .. } => Admission::Started,
                _ => Admission::NoTurn,
            };
            Ok(CommandReceipt {
                accepted: true,
                admission,
                turn_gen: 1,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            let gate = self.gate.clone();
            let script = self.script.clone();
            // First poll parks on the gate; only once released does the scripted
            // sequence flow — so no frame can predate the test's subscribe().
            futures_util::stream::once(async move { gate.notified().await })
                .flat_map(move |_| futures_util::stream::iter(script.clone()))
                .boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
    }

    /// Like `GatedScriptBackend`, but the stream stays OPEN after the script —
    /// for asserting mid-flight pump state (a closed stream tears the pump down,
    /// which settles every card and zeroes `live_background_tasks`).
    struct HeldOpenScriptBackend {
        script: Vec<SessionEnvelope>,
        gate: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl SessionBackend for HeldOpenScriptBackend {
        async fn dispatch(&self, c: Command) -> Result<CommandReceipt, BackendError> {
            let admission = match c {
                Command::Send { .. } => Admission::Started,
                _ => Admission::NoTurn,
            };
            Ok(CommandReceipt {
                accepted: true,
                admission,
                turn_gen: 1,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            let gate = self.gate.clone();
            let script = self.script.clone();
            futures_util::stream::once(async move { gate.notified().await })
                .flat_map(move |_| futures_util::stream::iter(script.clone()))
                .chain(futures_util::stream::pending())
                .boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
    }

    // Build a task over a gated script, subscribe, THEN release the gate, and collect
    // every frame the task forwards until its (finite) event stream drains. Subscribing
    // before releasing is what makes the collection deterministic — see
    // `GatedScriptBackend`.
    async fn drain_script(script: Vec<SessionEnvelope>) -> Vec<AgentStreamEvent> {
        let gate = Arc::new(tokio::sync::Notify::new());
        let backend: Arc<dyn SessionBackend> = Arc::new(GatedScriptBackend {
            script,
            gate: gate.clone(),
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let mut rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        // Release only AFTER subscribing: the pump cannot emit before we listen.
        gate.notify_one();
        let mut out = Vec::new();
        // The scripted stream is finite; once the pump drains it, no more frames
        // arrive, so a short bounded poll settles the collection (no live agent).
        while let Ok(Ok(ev)) = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await {
            out.push(ev);
        }
        // Keep the task (hence the backend + pump) alive through the whole drain.
        drop(task);
        out
    }

    fn frame_name(ev: &AgentStreamEvent) -> &'static str {
        match ev {
            AgentStreamEvent::Start(_) => "start",
            AgentStreamEvent::Text(_) => "content",
            AgentStreamEvent::Finish(_) => "finish",
            AgentStreamEvent::AcpConfigOption(_) => "config",
            AgentStreamEvent::AcpContextUsage(_) => "usage",
            AgentStreamEvent::SegmentBreak => "SegmentBreak",
            _ => "other",
        }
    }

    // SessionTitle (claude generate_session_title, spec 2026-08-04) maps to the
    // SAME AcpSessionInfo frame the ACP bridge emits for session_info_update, so
    // the StreamRelay's guarded consumer handles both backends through one path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_title_maps_to_acp_session_info_frame() {
        let script = vec![
            env(SessionEvent::SessionTitle {
                title: "Fix login bug".into(),
            }),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        let payload = frames
            .iter()
            .find_map(|f| match f {
                AgentStreamEvent::AcpSessionInfo(v) => Some(v.clone()),
                _ => None,
            })
            .expect("SessionTitle must surface as an AcpSessionInfo frame");
        assert_eq!(payload["title"], "Fix login bug");
    }

    // A ConfigChanged never produces a stream frame (it would fall into origin
    // useAcpMessage's `default:` arm and light a spurious timer bar), and the
    // BackendBound session id still reaches the Finish frame. (Mirrors the live A/B
    // finding: the session path must NOT emit a stray acp_config_option.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_change_emits_no_frame_and_bound_id_reaches_finish() {
        let script = vec![
            env(SessionEvent::BackendBound {
                backend_session_id: Some("sid-xyz".into()),
            }),
            env(SessionEvent::ConfigChanged {
                mode: Some("default".into()),
                model: None,
            }),
            env(SessionEvent::MessageDelta {
                item_id: "m".into(),
                text: "hi".into(),
            }),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        // No leading "config"; the turn body + terminal come through.
        assert!(
            !seq.contains(&"config"),
            "opening ConfigChanged must be suppressed, got {seq:?}"
        );
        assert_eq!(seq, vec!["content", "finish"], "got {seq:?}");
        // The Finish carries the CLI session id learned from BackendBound.
        let finish = frames.iter().rev().find(|f| matches!(f, AgentStreamEvent::Finish(_)));
        let AgentStreamEvent::Finish(data) = finish.expect("finish present") else {
            unreachable!()
        };
        assert_eq!(
            data.session_id.as_deref(),
            Some("sid-xyz"),
            "resume anchor rides Finish"
        );
    }

    // THE FIX (stuck View-Steps spinner after interrupt): a tool call whose turn
    // ends without a terminal `ToolResult` (user cancel / crash / dropped result)
    // must be closed with a `Canceled` frame BEFORE the Finish — otherwise the
    // persisted tool_call row stays status "work" forever and the frontend spinner
    // (`hasRunningToolMessages`) never stops, surviving reloads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_turn_closes_open_tool_calls_as_canceled_before_finish() {
        use aionui_session::{CancelReason, SubagentKind, TurnOutcome};
        let script = vec![
            env(SessionEvent::TurnStarted { epoch: 1 }),
            env(SessionEvent::ToolCall {
                tool_use_id: "call-1".into(),
                name: "Bash".into(),
                subagent: SubagentKind::Inline,
                input: serde_json::Value::Null,
                parent_tool_use_id: None,
            }),
            env(SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                result_text: "error_during_execution".into(),
                epoch: 1,
                outcome: TurnOutcome::Cancelled {
                    reason: CancelReason::UserCancel,
                },
            }),
        ];
        let frames = drain_script(script).await;
        let canceled_pos = frames.iter().position(|f| {
            matches!(f, AgentStreamEvent::ToolCall(d)
                if d.call_id == "call-1" && d.status == ToolCallStatus::Canceled && d.name == "Bash")
        });
        let finish_pos = frames.iter().position(|f| matches!(f, AgentStreamEvent::Finish(_)));
        let canceled_pos = canceled_pos.expect("open tool call must be closed with a Canceled frame");
        let finish_pos = finish_pos.expect("cancelled turn still finishes");
        assert!(
            canceled_pos < finish_pos,
            "Canceled must precede Finish (relay breaks the turn on Finish)"
        );
    }

    // A tool call that DID receive its ToolResult must NOT get a trailing Canceled
    // frame at turn end — only calls left open are closed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completed_tool_call_is_not_recanceled_at_turn_end() {
        use aionui_session::SubagentKind;
        let script = vec![
            env(SessionEvent::TurnStarted { epoch: 1 }),
            env(SessionEvent::ToolCall {
                tool_use_id: "call-1".into(),
                name: "Bash".into(),
                subagent: SubagentKind::Inline,
                input: serde_json::Value::Null,
                parent_tool_use_id: None,
            }),
            env(SessionEvent::ToolResult {
                tool_use_id: "call-1".into(),
                is_error: false,
                content: vec![],
                parent_tool_use_id: None,
            }),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: "done".into(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        assert!(
            !frames
                .iter()
                .any(|f| { matches!(f, AgentStreamEvent::ToolCall(d) if d.status == ToolCallStatus::Canceled) }),
            "a resolved tool call must not be closed again as Canceled, got {frames:?}"
        );
    }

    // The FIX (async catalog-arrival push): a `CatalogUpdated` (the direct-CLI
    // analogue of ACP's `emit_snapshot_events`) MUST project to exactly one
    // `AcpConfigOption` frame carrying BOTH the model and mode categories — the
    // frontend's `useAcpConfigOptions` replaces its whole snapshot on this frame, so
    // omitting a sibling category would wipe that picker. Before this the catalog
    // arrived ~6s after open with no upward frame, so the model selector stayed
    // disabled. Unlike `ConfigChanged` (suppressed), this frame is the intended signal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_updated_projects_config_option_with_model_and_mode() {
        use aionui_session::{ModeInfo, ModelInfo};
        let script = vec![env(SessionEvent::CatalogUpdated {
            models: vec![
                ModelInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                    reasoning_efforts: Vec::new(),
                },
                ModelInfo {
                    id: "opus".into(),
                    name: "Opus".into(),
                    description: None,
                    reasoning_efforts: Vec::new(),
                },
            ],
            modes: vec![ModeInfo {
                id: "plan".into(),
                name: "Plan".into(),
                description: None,
            }],
            slash_commands: Vec::new(),
        })];
        let frames = drain_script(script).await;
        let config = frames
            .iter()
            .find_map(|f| match f {
                AgentStreamEvent::AcpConfigOption(v) => Some(v),
                _ => None,
            })
            .expect("CatalogUpdated must project to an AcpConfigOption frame");
        let options = config
            .get("config_options")
            .and_then(|v| v.as_array())
            .expect("config_options array");
        let categories: Vec<&str> = options
            .iter()
            .filter_map(|o| o.get("category").and_then(|c| c.as_str()))
            .collect();
        assert!(
            categories.contains(&"model") && categories.contains(&"mode"),
            "both categories must ride the snapshot (else a sibling picker is wiped), got {categories:?}"
        );
        // The model category carries the parsed catalog so `canSwitch` derives true.
        let model_opt = options
            .iter()
            .find(|o| o.get("category").and_then(|c| c.as_str()) == Some("model"))
            .expect("model category");
        let model_values: Vec<&str> = model_opt
            .get("options")
            .and_then(|v| v.as_array())
            .expect("model options array")
            .iter()
            .filter_map(|o| o.get("value").and_then(|v| v.as_str()))
            .collect();
        assert_eq!(
            model_values,
            vec!["default", "opus"],
            "the parsed model ids ride the frame"
        );
    }

    // An agent-CONFIRMED mode switch must reach the frontend as an `acp_config_option`
    // frame carrying the confirmed value. This is the ONLY honest "it actually took
    // effect" signal: for the direct-CLI backends the PUT response is optimistic —
    // `set_config_option` caches the requested value as an override and reads it
    // straight back — so without this frame the picker shows a mode the agent may not
    // have applied. codex applies `thread/settings/update` only from the NEXT turn
    // (verified: samples/codex-cli/0.146.0/schema/v2/ThreadSettingsUpdateParams.json,
    // "Override the approval policy for subsequent turns"), and claude confirms
    // asynchronously via `system/status{permissionMode}` (verified:
    // samples/claude-cli/2.1.227/set_permission_mode/).
    //
    // The frame carries the WHOLE snapshot (mode + model together) because the frontend
    // REPLACES its snapshot on this frame (`useAcpConfigOptions.ts` -> `replaceSnapshot`);
    // a mode-only frame would wipe the model picker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn config_changed_projects_confirmed_mode_to_frontend() {
        use aionui_session::{ModeInfo, ModelInfo};
        let script = vec![
            // The catalog must land first: the pump holds no backend Arc (see
            // `spawn_event_pump`) and so cannot rebuild the option list on its own.
            env(SessionEvent::CatalogUpdated {
                models: vec![ModelInfo {
                    id: "opus".into(),
                    name: "Opus".into(),
                    description: None,
                    reasoning_efforts: Vec::new(),
                }],
                modes: vec![
                    ModeInfo {
                        id: "default".into(),
                        name: "Default".into(),
                        description: None,
                    },
                    ModeInfo {
                        id: "plan".into(),
                        name: "Plan".into(),
                        description: None,
                    },
                ],
                slash_commands: Vec::new(),
            }),
            // The agent reports it really switched (claude `system/status`, codex
            // `thread/settings/updated`).
            env(SessionEvent::ConfigChanged {
                mode: Some("plan".into()),
                model: None,
            }),
        ];
        let frames = drain_script(script).await;
        let config_frames: Vec<&serde_json::Value> = frames
            .iter()
            .filter_map(|f| match f {
                AgentStreamEvent::AcpConfigOption(v) => Some(v),
                _ => None,
            })
            .collect();
        assert!(
            config_frames.len() >= 2,
            "the confirmation must project its own frame (catalog frame + confirmation frame), got {} frame(s)",
            config_frames.len()
        );
        let options = config_frames
            .last()
            .unwrap()
            .get("config_options")
            .and_then(|v| v.as_array())
            .expect("config_options array");
        let mode_opt = options
            .iter()
            .find(|o| o.get("category").and_then(|c| c.as_str()) == Some("mode"))
            .expect("mode category must ride the confirmation frame");
        assert_eq!(
            mode_opt.get("current_value").and_then(|v| v.as_str()),
            Some("plan"),
            "the picker must highlight the mode the AGENT confirmed, not the optimistic request"
        );
        let categories: Vec<&str> = options
            .iter()
            .filter_map(|o| o.get("category").and_then(|c| c.as_str()))
            .collect();
        assert!(
            categories.contains(&"model"),
            "the sibling model category must survive the confirmation frame (frontend REPLACES), got {categories:?}"
        );
    }

    // The FIX (async slash-command arrival push): claude advertises its command
    // list in the same late `initialize` response that carries the model/mode
    // catalog. The frontend's mount-time REST read returns empty before that
    // lands, and the legacy ACP path recovers via a live `AvailableCommands`
    // push — so the direct-CLI pump MUST emit one too, or the `/` menu stays
    // empty until a manual refetch. A CatalogUpdated carrying slash_commands
    // projects to an AvailableCommands frame whose commands carry name+description.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_updated_projects_available_commands_frame() {
        use aionui_session::SlashCommandInfo;
        let script = vec![env(SessionEvent::CatalogUpdated {
            models: Vec::new(),
            modes: Vec::new(),
            slash_commands: vec![
                SlashCommandInfo {
                    name: "compact".into(),
                    description: Some("Compact the conversation".into()),
                },
                SlashCommandInfo {
                    name: "clear".into(),
                    description: None,
                },
            ],
        })];
        let frames = drain_script(script).await;
        let commands = frames
            .iter()
            .find_map(|f| match f {
                AgentStreamEvent::AvailableCommands(data) => Some(&data.commands),
                _ => None,
            })
            .expect("CatalogUpdated with slash_commands must project to an AvailableCommands frame");
        let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["compact", "clear"], "both commands ride the frame");
        assert_eq!(
            commands[0].description, "Compact the conversation",
            "description carries through"
        );
        assert_eq!(commands[1].description, "", "missing description becomes empty string");
    }

    // A CatalogUpdated with NO slash commands must not emit a spurious empty
    // AvailableCommands frame (which would clobber a REST-loaded menu).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catalog_updated_without_slash_commands_emits_no_available_commands() {
        use aionui_session::ModelInfo;
        let script = vec![env(SessionEvent::CatalogUpdated {
            models: vec![ModelInfo {
                id: "opus".into(),
                name: "Opus".into(),
                description: None,
                reasoning_efforts: Vec::new(),
            }],
            modes: Vec::new(),
            slash_commands: Vec::new(),
        })];
        let frames = drain_script(script).await;
        assert!(
            !frames
                .iter()
                .any(|f| matches!(f, AgentStreamEvent::AvailableCommands(_))),
            "empty slash_commands must not emit an AvailableCommands frame"
        );
    }

    // send_message emits Start (before dispatch) stamped with the learned session id,
    // and PromptAccepted does NOT double-emit a Start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_emits_single_leading_start_with_session_id() {
        // Pre-seed the backend-bound id via a script event, then let the pump learn it.
        let backend: Arc<dyn SessionBackend> = Arc::new(ScriptBackend(vec![env(SessionEvent::BackendBound {
            backend_session_id: Some("sid-abc".into()),
        })]));
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        // Let the pump process the BackendBound so session_id is known.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        crate::agent_task::IAgentTask::send_message(
            task.as_ref(),
            SendMessageData {
                content: "hi".into(),
                msg_id: "m1".into(),
                turn_id: None,
                files: Vec::new(),
                inject_skills: Vec::new(),
            },
        )
        .await
        .unwrap();
        // The very next frame must be exactly one Start, carrying the session id.
        let first = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv())
            .await
            .expect("a frame")
            .expect("ok");
        let AgentStreamEvent::Start(data) = first else {
            panic!("expected Start first, got {}", frame_name(&first));
        };
        assert_eq!(data.session_id.as_deref(), Some("sid-abc"));
    }

    /// Read the single `.json` dump written under `dir`.
    fn read_only_json_dump(dir: &std::path::Path) -> serde_json::Value {
        let path = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().map(|x| x == "json").unwrap_or(false))
            .expect("a dump file must exist");
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    // DEV (`--dump-prompts`): send_message dumps the final input blocks as a
    // `session-cli-final-input` JSON, with the vendor label and raw text.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_dumps_final_input_when_enabled() {
        let tmp = tempfile::tempdir().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(ScriptBackend(vec![]));
        let task = SessionAgentTask::build(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            CatalogPreload::default(),
            Some(SessionPromptDump {
                dir: tmp.path().to_path_buf(),
                backend: "claude",
            }),
            None,
        );
        crate::agent_task::IAgentTask::send_message(
            task.as_ref(),
            SendMessageData {
                content: "hello".into(),
                msg_id: "m-1".into(),
                turn_id: None,
                files: Vec::new(),
                inject_skills: Vec::new(),
            },
        )
        .await
        .unwrap();

        let dump = read_only_json_dump(tmp.path());
        assert_eq!(dump["kind"], "session-cli-final-input");
        assert_eq!(dump["backend"], "claude");
        assert_eq!(dump["conversation_id"], "conv-1");
        assert_eq!(dump["msg_id"], "m-1");
        assert_eq!(dump["input"]["content"][0]["type"], "text");
        assert_eq!(dump["input"]["content"][0]["text"], "hello");
    }

    // Multimodal blocks are dumped RAW: an Image block keeps its full base64 body
    // (no redaction / no byte-len summary), per the dev-only "keep original" rule.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_dumps_image_block_raw_base64() {
        use base64::Engine as _;
        let tmp = tempfile::tempdir().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(ScriptBackend(vec![]));
        let task = SessionAgentTask::build(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            CatalogPreload::default(),
            Some(SessionPromptDump {
                dir: tmp.path().to_path_buf(),
                backend: "codex",
            }),
            None,
        );
        // Inject an image directly onto the task's dump path via a content slice
        // containing an Image block.
        task.dump_session_cli_final_input(
            &[ContentBlock::Image {
                data: vec![1u8, 2, 3],
                media_type: "image/png".into(),
            }],
            Some("m-img"),
        );

        let dump = read_only_json_dump(tmp.path());
        assert_eq!(dump["backend"], "codex");
        assert_eq!(dump["input"]["content"][0]["type"], "image");
        assert_eq!(dump["input"]["content"][0]["media_type"], "image/png");
        assert_eq!(
            dump["input"]["content"][0]["data"],
            base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3])
        );
    }

    // With `--dump-prompts` off (`prompt_dump == None`), send_message writes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn send_message_no_dump_when_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(ScriptBackend(vec![]));
        let task = SessionAgentTask::build(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            CatalogPreload::default(),
            None,
            None,
        );
        crate::agent_task::IAgentTask::send_message(
            task.as_ref(),
            SendMessageData {
                content: "hi".into(),
                msg_id: "m-2".into(),
                turn_id: None,
                files: Vec::new(),
                inject_skills: Vec::new(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_dir(tmp.path()).unwrap().count(),
            0,
            "no dump when --dump-prompts is off"
        );
    }

    // claude's non-blocking Workflow turn emits MULTIPLE `result` frames: a LAUNCH
    // result while subagents still run, then a TERMINAL result after every
    // `task_notification{completed}`. The pump must suppress the launch result's
    // Finish (else the relay closes and the workflow's completion message is lost)
    // and forward exactly ONE Finish — the terminal one, after the workflow drains.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workflow_launch_result_finish_is_suppressed_until_workflow_completes() {
        use aionui_session::SubagentStatus;
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_wf".into(),
                name: "Task".into(),
                subagent: aionui_session::SubagentKind::Workflow,
                input: serde_json::Value::Null,
                parent_tool_use_id: None,
            }),
            // Workflow starts running (in-flight; task_started declares the
            // container kind → admitted to the suppression roster).
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-1".into(),
                label: Some("wf".into()),
                status: SubagentStatus::Running,
                parent_ref: Some("toolu_wf".into()),
                kind: Some(aionui_session::SubagentTaskKind::WorkflowContainer),
            }),
            env(SessionEvent::MessageDelta {
                item_id: "m".into(),
                text: "launching workflow".into(),
            }),
            // LAUNCH result — arrives while the workflow is still in flight. Its
            // Finish MUST be suppressed.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
            // Workflow completes (matches the fixture invariant: completed precedes
            // the terminal result; task_notification carries no task_type).
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-1".into(),
                label: Some("wf".into()),
                status: SubagentStatus::Completed,
                parent_ref: Some("toolu_wf".into()),
                kind: None,
            }),
            env(SessionEvent::MessageDelta {
                item_id: "m2".into(),
                text: "workflow done".into(),
            }),
            // TERMINAL result — workflow drained, so this Finish is forwarded.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        // Exactly ONE finish, and BOTH text segments (launch reply + completion
        // message) reach the frontend before it.
        let finish_count = frames
            .iter()
            .filter(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .count();
        assert_eq!(
            finish_count, 1,
            "only the terminal result's Finish is forwarded, got {seq:?}"
        );
        let text_count = frames.iter().filter(|f| matches!(f, AgentStreamEvent::Text(_))).count();
        assert_eq!(
            text_count, 2,
            "both the launch reply and the workflow completion text survive, got {seq:?}"
        );
        // The single Finish is LAST — the completion text precedes it.
        assert!(
            matches!(frames.last(), Some(AgentStreamEvent::Finish(_))),
            "the terminal Finish comes after the workflow completion message, got {seq:?}"
        );
        // The suppressed launch result emits exactly one SegmentBreak so the relay
        // closes the launch text segment and the completion reply renders as a
        // separate bubble instead of being concatenated under one msg_id.
        let break_count = frames
            .iter()
            .filter(|f| matches!(f, AgentStreamEvent::SegmentBreak))
            .count();
        assert_eq!(
            break_count, 1,
            "the suppressed launch result emits one SegmentBreak, got {seq:?}"
        );
        // The SegmentBreak sits BETWEEN the launch text and the completion text.
        // (frame_name maps Text -> "content".)
        let first_text = seq.iter().position(|k| *k == "content").unwrap();
        let seg_break = seq.iter().position(|k| *k == "SegmentBreak").unwrap();
        let last_text = seq.iter().rposition(|k| *k == "content").unwrap();
        assert!(
            first_text < seg_break && seg_break < last_text,
            "SegmentBreak must separate the two text batches, got {seq:?}"
        );
    }

    fn wf_frames(frames: &[AgentStreamEvent]) -> Vec<&crate::protocol::events::WorkflowProgressData> {
        frames
            .iter()
            .filter_map(|f| match f {
                AgentStreamEvent::WorkflowProgress(d) => Some(d),
                _ => None,
            })
            .collect()
    }

    fn wf_detail(r#ref: &str, label: &str, state: aionui_session::WorkflowLoopState) -> aionui_session::SessionEvent {
        SessionEvent::SubagentDetail {
            r#ref: r#ref.into(),
            parent_ref: Some("task-wf".into()),
            label: Some(label.into()),
            loop_state: Some(state),
            model: Some("global.anthropic.claude-opus-4-8".into()),
            tokens: Some(8_600),
            tool_calls: Some(1),
            last_tool_name: Some("Bash".into()),
            last_tool_summary: Some("sleep 8".into()),
            duration_ms: None,
            phase_index: Some(1),
            phase_title: Some("Run".into()),
        }
    }

    fn wf_container(
        status: aionui_session::SubagentStatus,
        kind: Option<aionui_session::SubagentTaskKind>,
    ) -> SessionEvent {
        SessionEvent::SubagentUpdate {
            r#ref: "task-wf".into(),
            label: Some("wf".into()),
            status,
            parent_ref: Some("toolu_wf".into()),
            kind,
        }
    }

    /// Everything a workflow does after launch arrives ONLY as task frames, which
    /// the pump used to consume silently — the conversation showed nothing for the
    /// entire flight. The pump must now project that roster as it moves.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workflow_progress_streams_while_the_workflow_runs() {
        use aionui_session::{SubagentStatus, SubagentTaskKind, WorkflowLoopState};
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_wf".into(),
                name: "Workflow".into(),
                subagent: aionui_session::SubagentKind::Workflow,
                input: serde_json::json!({"script": "phase('Run')"}),
                parent_tool_use_id: None,
            }),
            env(wf_container(
                SubagentStatus::Running,
                Some(SubagentTaskKind::WorkflowContainer),
            )),
            env(SessionEvent::WorkflowPhase {
                task_id: "task-wf".into(),
                index: 1,
                title: "Run".into(),
            }),
            env(wf_detail("1", "run:A", WorkflowLoopState::Progress)),
            env(wf_detail("2", "run:B", WorkflowLoopState::Progress)),
            env(wf_detail("1", "run:A", WorkflowLoopState::Done)),
            env(wf_container(SubagentStatus::Completed, None)),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        let progress = wf_frames(&frames);
        assert!(
            progress.len() >= 2,
            "the roster must stream as it moves, got {} frame(s)",
            progress.len()
        );

        // Every frame updates the card the user already sees, and re-sends the
        // identity fields the persisted row would otherwise lose.
        for p in &progress {
            assert_eq!(p.card.call_id, "toolu_wf", "keyed to the Workflow tool call");
            assert_eq!(p.card.name, "Workflow", "name must survive the merge-patch");
            assert_eq!(
                p.card.args,
                serde_json::json!({"script": "phase('Run')"}),
                "args must be re-sent or the persisted row loses them"
            );
            assert!(p.card.description.is_some(), "headline is always visible");
        }

        // The last frame is the settled one: container Completed, every agent row
        // terminal, and the FULL roster present.
        let last = progress.last().unwrap();
        assert_eq!(last.card.status, ToolCallStatus::Completed);
        assert_eq!(last.agents.len(), 2, "full roster, not a delta: {:?}", last.agents);
        assert!(
            last.agents.iter().all(|a| a.status.is_terminal()),
            "no agent row may keep spinning after the workflow completes: {:?}",
            last.agents
        );
        let names: Vec<&str> = last.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["run:A", "run:B"],
            "stable insertion order keys the group row"
        );
    }

    /// A WORKFLOW-INTERNAL background bash's `task_started` carries a
    /// `tool_use_id` belonging to a tool call INSIDE a workflow agent — it never
    /// appeared as a tool_use on the main stream. Opening a card for it would
    /// conjure a blank tool card. This is what separates it from a MAIN-AGENT
    /// background task (below): the admission rule is main-stream parent
    /// membership, not the task kind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn workflow_internal_task_opens_no_progress_card() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        let script = vec![
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-bash".into(),
                label: Some("local_bash".into()),
                status: SubagentStatus::Running,
                parent_ref: Some("toolu_inner_never_seen".into()),
                kind: Some(SubagentTaskKind::Other),
            }),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        assert!(
            wf_frames(&frames).is_empty(),
            "a container whose parent never surfaced on the main stream gets no card, got {:?}",
            frames.iter().map(frame_name).collect::<Vec<_>>()
        );
    }

    /// A MAIN-AGENT background task (bash `run_in_background` or a background
    /// Task subagent) is background work exactly like a workflow — it used to be
    /// completely invisible after launch. Its `task_started.tool_use_id` points at
    /// the main-stream launching call (verified:
    /// `claude_2.1.220_background_bash_turn.ndjsonl` for local_bash,
    /// `claude_2.1.169_single_tool_turn.ndjson` for local_agent), so its card
    /// rides that call. Shape mirrors the local_bash capture.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_bash_gets_a_live_card_and_settles_on_notification() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        let bg_update = |status: SubagentStatus, kind: Option<SubagentTaskKind>| {
            env(SessionEvent::SubagentUpdate {
                r#ref: "bu9nidbf6".into(),
                label: None,
                status,
                parent_ref: Some("toolu_bg".into()),
                kind,
            })
        };
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_bg".into(),
                name: "Bash".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::json!({
                    "command": "sleep 15 && echo BG_DONE",
                    "description": "Sleep 15 seconds then echo BG_DONE",
                    "run_in_background": true
                }),
                parent_tool_use_id: None,
            }),
            // task_started declares the container (kind rides only this frame).
            bg_update(SubagentStatus::Running, Some(SubagentTaskKind::Other)),
            // The launching call's own terminal lands one frame AFTER
            // task_started (capture frames 27→28). Untranslated it would repaint
            // the live card completed/green; the shield must keep it Running.
            env(SessionEvent::ToolResult {
                tool_use_id: "toolu_bg".into(),
                is_error: false,
                content: vec![aionui_session::ToolResultContent::Text(
                    "Command running in background with ID: bu9nidbf6".into(),
                )],
                parent_tool_use_id: None,
            }),
            // The launch turn ends CLEANLY while the task still runs — its card
            // must survive (outliving the turn is a background task's whole
            // point).
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
            // The task's own terminal, arriving AFTER the turn (capture: the
            // notification carries no kind; success reported as "stopped").
            bg_update(SubagentStatus::Interrupted, None),
        ];
        let frames = drain_script(script).await;
        let progress = wf_frames(&frames);
        assert!(
            progress.len() >= 2,
            "open + settle must both emit, got {:?}",
            frames.iter().map(frame_name).collect::<Vec<_>>()
        );

        let open = progress.first().unwrap();
        assert_eq!(open.card.call_id, "toolu_bg", "card rides the launching Bash call");
        assert_eq!(open.card.name, "Bash");
        assert_eq!(
            open.card.status,
            ToolCallStatus::Running,
            "flips the completed call live"
        );
        let desc = open.card.description.as_deref().unwrap_or_default();
        assert!(
            desc.contains("Sleep 15 seconds") && desc.contains("bu9nidbf6"),
            "headline carries the call's own description and the task id (to name when stopping): {desc}"
        );
        assert!(
            open.card.output.is_none(),
            "no output — it would clobber the persisted task-id text via merge-patch"
        );
        assert!(open.agents.is_empty(), "a background task has no roster rows");

        // The shield: after the card opened, NO translated tool_call frame may
        // carry a terminal status for the launching call — the tool_result's
        // `completed` (and any turn-end close) is rewritten to Running while the
        // card lives. (live 2026-08-03: without this the card sat green at 00:00
        // for the task's whole runtime.)
        let first_progress = frames
            .iter()
            .position(|f| matches!(f, AgentStreamEvent::WorkflowProgress(_)))
            .unwrap();
        for f in &frames[first_progress..] {
            if let AgentStreamEvent::ToolCall(d) = f
                && d.call_id == "toolu_bg"
            {
                assert_eq!(
                    d.status,
                    ToolCallStatus::Running,
                    "a live card's launching call must stay Running on the wire"
                );
            }
        }

        // The clean turn end must NOT have cancelled it; the settle comes from the
        // task's own notification, after the turn.
        let last = progress.last().unwrap();
        assert_eq!(
            last.card.status,
            ToolCallStatus::Canceled,
            "wire 'stopped' maps to canceled (neutral badge)"
        );
        let finish = frames
            .iter()
            .position(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .expect("the clean turn's Finish");
        let settle = frames
            .iter()
            .rposition(|f| matches!(f, AgentStreamEvent::WorkflowProgress(_)))
            .unwrap();
        assert!(
            settle > finish,
            "the card settles AFTER the turn's Finish — it survived the turn end"
        );
    }

    /// A Task subagent (`task_type: local_agent`, kind `AgentContainer`) rides
    /// the same card machinery as a background bash but must be LABELLED as a
    /// subagent — with both saying "bg task" the step list could not tell
    /// delegated agent work from a background shell (live 2026-08-19). Its
    /// internal tool calls also carry the launching call's id so the frontend
    /// can group them under the Task row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn task_subagent_card_is_labelled_subagent_and_children_carry_parent() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        let script = vec![
            // Shape mirrors claude_2.1.169_single_tool_turn.ndjson: Agent
            // tool_use → task_started{local_agent} → the subagent's own tool_use
            // frame carrying parent_tool_use_id.
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_task".into(),
                name: "修复 AIONUI-151 桌面 401 恢复".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::json!({
                    "description": "修复 AIONUI-151 桌面 401 恢复",
                    "subagent_type": "claude",
                    "run_in_background": false
                }),
                parent_tool_use_id: None,
            }),
            env(SessionEvent::SubagentUpdate {
                r#ref: "ae859b22dc5afbdca".into(),
                label: Some("claude".into()),
                status: SubagentStatus::Running,
                parent_ref: Some("toolu_task".into()),
                kind: Some(SubagentTaskKind::AgentContainer),
            }),
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_inner".into(),
                name: "Read httpBridge.ts".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::json!({"file_path": "/tmp/httpBridge.ts"}),
                parent_tool_use_id: Some("toolu_task".into()),
            }),
            env(SessionEvent::SubagentUpdate {
                r#ref: "ae859b22dc5afbdca".into(),
                label: None,
                status: SubagentStatus::Completed,
                parent_ref: Some("toolu_task".into()),
                kind: None,
            }),
        ];
        let frames = drain_script(script).await;

        let progress = wf_frames(&frames);
        assert!(!progress.is_empty(), "the subagent card must emit on open");
        let desc = progress[0].card.description.as_deref().unwrap_or_default();
        assert!(
            desc.contains("subagent ae859b22dc5afbdca"),
            "a Task subagent's card says 'subagent', not 'bg task': {desc}"
        );
        assert!(!desc.contains("bg task"), "not a bg task: {desc}");

        // Attribution: the subagent's INTERNAL call carries the Task call's id;
        // the Task launch itself (a main-agent call) carries none.
        let parent_of = |id: &str| {
            frames.iter().find_map(|f| match f {
                AgentStreamEvent::ToolCall(d) if d.call_id == id && d.status == ToolCallStatus::Running => {
                    Some(d.parent_call_id.clone())
                }
                _ => None,
            })
        };
        assert_eq!(
            parent_of("toolu_inner"),
            Some(Some("toolu_task".into())),
            "a subagent-internal call must carry its Task call's id"
        );
        assert_eq!(
            parent_of("toolu_task"),
            Some(None),
            "the main-agent launching call carries no parent"
        );
    }

    /// A CANCELLED turn takes background-task cards down with it: the interrupt
    /// kills background tasks silently (no task frames follow — per the #732
    /// capture), so waiting for a notification would strand the card spinning.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_turn_settles_background_cards() {
        use aionui_session::{CancelReason, SubagentStatus, SubagentTaskKind};
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_bg".into(),
                name: "Bash".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::json!({"command": "sleep 60", "run_in_background": true}),
                parent_tool_use_id: None,
            }),
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-bg".into(),
                label: None,
                status: SubagentStatus::Running,
                parent_ref: Some("toolu_bg".into()),
                kind: Some(SubagentTaskKind::Other),
            }),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::Cancelled {
                    reason: CancelReason::UserCancel,
                },
            }),
        ];
        let frames = drain_script(script).await;
        let settled = wf_frames(&frames)
            .into_iter()
            .rev()
            .find(|p| p.card.status == ToolCallStatus::Canceled);
        assert!(
            settled.is_some(),
            "a cancelled turn must settle the background card, got {:?}",
            frames.iter().map(frame_name).collect::<Vec<_>>()
        );
    }

    /// claude ends a turn TWICE: the real-time partial-messages boundary, then
    /// the deferred `result` frame. The second is a duplicate of an already
    /// settled turn — reprocessing it fabricated an `ACP_EMPTY_TURN` tip (the
    /// per-turn output flag was reset at the first terminal) plus a stray
    /// Finish, which the out-of-turn watcher then faithfully delivered as a
    /// spurious notice bubble (live 2026-08-03, conv 0be95fea).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_duplicate_terminal_is_swallowed_whole() {
        let clean_result = || {
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            })
        };
        let script = vec![
            env(SessionEvent::MessageDelta {
                item_id: "m".into(),
                text: "已启动".into(),
            }),
            clean_result(), // real-time boundary — settles the turn
            clean_result(), // deferred `result` duplicate — must vanish entirely
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        let finishes = frames
            .iter()
            .filter(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .count();
        assert_eq!(finishes, 1, "one turn, one Finish, got {seq:?}");
        assert!(
            !frames.iter().any(|f| matches!(f, AgentStreamEvent::Tips(_))),
            "the duplicate must not fabricate an empty-turn tip, got {seq:?}"
        );
    }

    /// The counterpart: content AFTER a settled terminal is a CLI-INITIATED turn
    /// (the background-task report). Its own real terminal must be processed —
    /// an over-eager duplicate guard would swallow it and leave the orphan turn
    /// to die on the 180s idle valve instead of finishing cleanly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_initiated_turn_after_settled_terminal_gets_its_own_finish() {
        let clean_result = || {
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            })
        };
        let script = vec![
            env(SessionEvent::MessageDelta {
                item_id: "m1".into(),
                text: "已启动".into(),
            }),
            clean_result(), // launch turn settles
            clean_result(), // deferred duplicate — swallowed
            // …30s later the CLI starts its report turn: content re-arms.
            env(SessionEvent::MessageDelta {
                item_id: "m2".into(),
                text: "BG_DONE".into(),
            }),
            clean_result(), // the report turn's own terminal — must be honoured
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        let finishes = frames
            .iter()
            .filter(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .count();
        assert_eq!(finishes, 2, "launch turn + report turn, got {seq:?}");
        assert!(
            !frames.iter().any(|f| matches!(f, AgentStreamEvent::Tips(_))),
            "neither turn is blank — no empty-turn tip, got {seq:?}"
        );
        // Both text segments made it out.
        let texts = frames.iter().filter(|f| matches!(f, AgentStreamEvent::Text(_))).count();
        assert_eq!(texts, 2, "launch reply AND report both stream, got {seq:?}");
    }

    /// The stream ending (idle-kill teardown, crash) must settle every open
    /// card ON THE WAY OUT: the ledger dies with the pump, so this is the last
    /// chance to stop the stored row spinning forever (live 2026-08-04: a
    /// load-gate bash card spun for hours after the idle reaper removed the
    /// task mid-flight).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_teardown_settles_open_cards() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_bg".into(),
                name: "Bash".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::json!({"command": "until ...; do sleep 30; done"}),
                parent_tool_use_id: None,
            }),
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-bg".into(),
                label: None,
                status: SubagentStatus::Running,
                parent_ref: Some("toolu_bg".into()),
                kind: Some(SubagentTaskKind::Other),
            }),
            // No terminal, no TurnResult — the stream just ends (teardown).
        ];
        let frames = drain_script(script).await;
        let settled = wf_frames(&frames)
            .into_iter()
            .rev()
            .find(|p| p.card.status == ToolCallStatus::Canceled)
            .unwrap_or_else(|| {
                panic!(
                    "teardown must settle the open card, got {:?}",
                    frames.iter().map(frame_name).collect::<Vec<_>>()
                )
            });
        assert_eq!(settled.card.call_id, "toolu_bg");
    }

    /// A terminal for a task this pump never opened (post-resume: the old pump —
    /// and its ledger — died with an idle-kill) synthesizes a STATUS-ONLY settle
    /// keyed to the launching call, marked `settle_only` so consumers update an
    /// existing row and never insert.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_terminal_synthesizes_a_settle_only_frame() {
        use aionui_session::SubagentStatus;
        let script = vec![
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-old".into(),
                label: None,
                status: SubagentStatus::Interrupted,
                parent_ref: Some("toolu_old".into()),
                kind: None, // task_notification carries no kind
            }),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        let synth = wf_frames(&frames)
            .into_iter()
            .find(|p| p.settle_only)
            .unwrap_or_else(|| {
                panic!(
                    "unknown terminal must synthesize a settle-only frame, got {:?}",
                    frames.iter().map(frame_name).collect::<Vec<_>>()
                )
            });
        assert_eq!(synth.card.call_id, "toolu_old", "keyed to the launching call");
        assert_eq!(synth.card.status, ToolCallStatus::Canceled);
        // Status-only on the wire: empty name / null args are skipped at
        // serialization so merge-patch keeps the stored row's own fields.
        let wire = serde_json::to_value(&synth.card).unwrap();
        assert!(wire.get("name").is_none(), "empty name must not serialize: {wire}");
        assert!(wire.get("args").is_none(), "null args must not serialize: {wire}");
        assert!(synth.agents.is_empty());
    }

    /// An unknown terminal WITHOUT a parent link has nowhere to settle — silence,
    /// not a junk frame.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_terminal_without_parent_stays_silent() {
        use aionui_session::SubagentStatus;
        let script = vec![env(SessionEvent::SubagentUpdate {
            r#ref: "task-old".into(),
            label: None,
            status: SubagentStatus::Completed,
            parent_ref: None,
            kind: None,
        })];
        let frames = drain_script(script).await;
        assert!(wf_frames(&frames).is_empty());
    }

    /// A killed workflow emits NO result frame — only task frames. Its container
    /// card is NOT in `open_tools` (a Workflow's tool_result lands at launch), so
    /// the turn-end drain cannot close it. Without an explicit settle the card and
    /// every agent row spin forever, and `hasRunningToolMessages` keeps the
    /// conversation's running indicator lit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupted_workflow_settles_its_progress_card_before_finish() {
        use aionui_session::{SubagentStatus, SubagentTaskKind, WorkflowLoopState};
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_wf".into(),
                name: "Workflow".into(),
                subagent: aionui_session::SubagentKind::Workflow,
                input: serde_json::Value::Null,
                parent_tool_use_id: None,
            }),
            env(wf_container(
                SubagentStatus::Running,
                Some(SubagentTaskKind::WorkflowContainer),
            )),
            env(wf_detail("1", "run:A", WorkflowLoopState::Progress)),
            // Launch result — suppressed, so the turn owes a Finish.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
            // The kill: task frames only, no result ever follows.
            env(wf_container(SubagentStatus::Interrupted, None)),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();

        let settled = wf_frames(&frames)
            .into_iter()
            .rev()
            .find(|p| p.card.status == ToolCallStatus::Canceled)
            .unwrap_or_else(|| panic!("the killed workflow's card must be settled, got {seq:?}"));
        assert!(
            settled.agents.iter().all(|a| a.status.is_terminal()),
            "every agent row must stop spinning on interrupt: {:?}",
            settled.agents
        );

        // And it must precede the Finish: the relay stops forwarding at Finish.
        let last_progress = frames
            .iter()
            .rposition(|f| matches!(f, AgentStreamEvent::WorkflowProgress(_)))
            .expect("a progress frame");
        let finish = frames
            .iter()
            .position(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .expect("the owed Finish");
        assert!(
            last_progress < finish,
            "the settled card must be forwarded before the turn's Finish, got {seq:?}"
        );
    }

    /// The idle scanner reads `live_background_tasks()` to keep from killing an
    /// agent whose background work outlives its turn (five real IdleTimeout
    /// misfires over 2026-08-08..10, each cutting down a 10-45 min gate run).
    /// A declared background card that survives its launch turn must be counted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_background_card_counts_as_live_background_task() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_bash".into(),
                name: "Bash".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::json!({"command": "sleep 900", "run_in_background": true}),
                parent_tool_use_id: None,
            }),
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-bash".into(),
                label: Some("local_bash".into()),
                status: SubagentStatus::Running,
                parent_ref: Some("toolu_bash".into()),
                kind: Some(SubagentTaskKind::Other),
            }),
            // Clean turn end: the background card survives it (that is the
            // whole point of #732) — and must keep the agent counted busy.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let gate = Arc::new(tokio::sync::Notify::new());
        // Held-open stream: the background task is still "running", so the
        // backend must not close (teardown settles cards and zeroes the count).
        let backend: Arc<dyn SessionBackend> = Arc::new(HeldOpenScriptBackend {
            script,
            gate: gate.clone(),
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let _rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        gate.notify_one();

        // The pump processes the script asynchronously; poll instead of racing it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while crate::agent_task::IAgentTask::live_background_tasks(task.as_ref()) != 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "open background card never reflected in live_background_tasks"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Counterpart: the task's own terminal settles the card and the counter
    /// must drop back to 0 — otherwise the idle scanner would protect the
    /// agent forever and idle cleanup would never fire again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_card_terminal_clears_live_background_task() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        let bash_env = |status: SubagentStatus, kind: Option<SubagentTaskKind>| {
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-bash".into(),
                label: Some("local_bash".into()),
                status,
                parent_ref: Some("toolu_bash".into()),
                kind,
            })
        };
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_bash".into(),
                name: "Bash".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::json!({"command": "sleep 1", "run_in_background": true}),
                parent_tool_use_id: None,
            }),
            bash_env(SubagentStatus::Running, Some(SubagentTaskKind::Other)),
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
            // The out-of-turn terminal (task_notification on the wire).
            bash_env(SubagentStatus::Completed, None),
        ];
        let gate = Arc::new(tokio::sync::Notify::new());
        let backend: Arc<dyn SessionBackend> = Arc::new(GatedScriptBackend {
            script,
            gate: gate.clone(),
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let mut rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        gate.notify_one();

        // Drain to exhaustion: after the terminal the card is gone, the ticker
        // disarms, and the stream quiesces. Require the card to have existed so
        // the final 0 is a transition, not a vacuous default.
        let mut saw_card = false;
        while let Ok(Ok(ev)) = tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv()).await {
            if matches!(ev, AgentStreamEvent::WorkflowProgress(_)) {
                saw_card = true;
            }
        }
        assert!(saw_card, "the background card must have opened during the script");
        assert_eq!(
            crate::agent_task::IAgentTask::live_background_tasks(task.as_ref()),
            0,
            "a settled card must release the idle-scanner protection"
        );
    }

    // A workflow-launch result that is itself an ERROR is NOT suppressed — the user
    // must see a genuine failure even mid-workflow (suppression covers only clean
    // completion ordering, per the fixture invariant).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn errored_result_is_not_suppressed_even_with_inflight_workflow() {
        use aionui_session::SubagentStatus;
        let script = vec![
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-1".into(),
                label: Some("wf".into()),
                status: SubagentStatus::Running,
                parent_ref: None,
                kind: Some(aionui_session::SubagentTaskKind::WorkflowContainer),
            }),
            env(SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                result_text: "provider exploded".into(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        assert!(
            frames.iter().any(|f| matches!(f, AgentStreamEvent::Error(_))),
            "an error result terminates the turn even while a workflow is in flight, got {:?}",
            frames.iter().map(frame_name).collect::<Vec<_>>()
        );
    }

    // A user interrupt KILLS an in-flight workflow and the CLI emits NO result
    // frame afterwards — only task frames (verified: samples/claude-cli/2.1.220/
    // _all_workflow_interrupt.jsonl, scenario A: task_updated{killed} +
    // task_notification{stopped} per task, then silence). The suppressed launch
    // Finish is the turn's ONLY possible terminal, so the pump must emit it when
    // the roster drains via `Interrupted` — else the relay never breaks,
    // `cancelling` never clears, and the 15s UserCancelTimeout watchdog
    // force-kills a healthy session (ELECTRON-3RP/3RW).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupted_workflow_drain_settles_suppressed_finish() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        // `kind` mirrors the wire: only `task_started` declares task_type
        // (workflow container vs bash child); `task_updated`/`task_notification`
        // frames carry None.
        let wf_update = |status: SubagentStatus, kind: Option<SubagentTaskKind>| {
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-wf".into(),
                label: Some("wf".into()),
                status,
                parent_ref: Some("toolu_wf".into()),
                kind,
            })
        };
        let bash_update = |status: SubagentStatus, kind: Option<SubagentTaskKind>| {
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-bash".into(),
                label: Some("local_bash".into()),
                status,
                parent_ref: Some("task-wf".into()),
                kind,
            })
        };
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_wf".into(),
                name: "Task".into(),
                subagent: aionui_session::SubagentKind::Workflow,
                input: serde_json::Value::Null,
                parent_tool_use_id: None,
            }),
            wf_update(SubagentStatus::Running, Some(SubagentTaskKind::WorkflowContainer)),
            env(SessionEvent::MessageDelta {
                item_id: "m".into(),
                text: "launching workflow".into(),
            }),
            // LAUNCH result — suppressed (workflow in flight): the turn now OWES
            // this Finish.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
            // The workflow's child bash is `local_bash` — visible in the display
            // roster but NOT admitted to the suppression roster.
            bash_update(SubagentStatus::Running, Some(SubagentTaskKind::Other)),
            // Interrupt kill sequence, frame-faithful to the 2.1.220 fixture:
            // task_updated{killed} maps to Running with NO task_type (kind None —
            // cannot re-insert), each followed by its task_notification{stopped}
            // → Interrupted. No result frame ever follows.
            wf_update(SubagentStatus::Running, None),
            wf_update(SubagentStatus::Interrupted, None),
            bash_update(SubagentStatus::Running, None),
            bash_update(SubagentStatus::Interrupted, None),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        let finish_count = frames
            .iter()
            .filter(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .count();
        assert_eq!(
            finish_count, 1,
            "the Interrupted drain settles the owed Finish exactly once, got {seq:?}"
        );
        // "Last" among TURN frames: out-of-band WorkflowProgress settles (the
        // teardown/unknown-terminal bookkeeping added later) legitimately trail
        // the Finish — the relay is done with the turn and the out-of-turn
        // watcher owns them.
        let last_turn_frame = frames
            .iter()
            .rfind(|f| !matches!(f, AgentStreamEvent::WorkflowProgress(_)));
        assert!(
            matches!(last_turn_frame, Some(AgentStreamEvent::Finish(_))),
            "the settled Finish is the turn's terminal frame, got {seq:?}"
        );
        // The Task tool call left open by the kill is closed as Canceled BEFORE the
        // Finish, so the persisted row leaves "work" and the frontend spinner stops.
        let cancel_idx = frames
            .iter()
            .position(|f| matches!(f, AgentStreamEvent::ToolCall(d) if d.status == ToolCallStatus::Canceled && d.call_id == "toolu_wf"))
            .unwrap_or_else(|| panic!("open Task call must be closed as Canceled, got {seq:?}"));
        let finish_idx = frames
            .iter()
            .position(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .unwrap();
        assert!(
            cancel_idx < finish_idx,
            "the Canceled tool close must precede the Finish (relay breaks at Finish), got {seq:?}"
        );
    }

    // A background bash (`local_bash`, e.g. Bash{run_in_background}) is NOT a
    // workflow container: it outlives the turn with no later terminal result, so
    // it must NEVER hold the turn open. Regression (live 2026-07-30): a bash-only
    // roster suppressed the launch Finish → turn wedged until the 15s watchdog,
    // and the user's Stop clicks could not drain it (interrupt emits no task
    // frames for a plain background bash).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_bash_does_not_suppress_turn_finish() {
        use aionui_session::{SubagentStatus, SubagentTaskKind};
        let script = vec![
            env(SessionEvent::ToolCall {
                tool_use_id: "toolu_bash".into(),
                name: "Bash".into(),
                subagent: aionui_session::SubagentKind::Inline,
                input: serde_json::Value::Null,
                parent_tool_use_id: None,
            }),
            env(SessionEvent::ToolResult {
                tool_use_id: "toolu_bash".into(),
                is_error: false,
                content: Vec::new(),
                parent_tool_use_id: None,
            }),
            // task_started for the background bash: kind = Other.
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-bash".into(),
                label: Some("bash".into()),
                status: SubagentStatus::Running,
                parent_ref: Some("toolu_bash".into()),
                kind: Some(SubagentTaskKind::Other),
            }),
            env(SessionEvent::MessageDelta {
                item_id: "m".into(),
                text: "已启动，60 秒后完成".into(),
            }),
            // The turn's clean result: with only a bash in the roster this is the
            // turn's REAL terminal and its Finish must flow immediately — the
            // bash keeps running in the CLI, unrelated to turn lifecycle.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        assert!(
            frames
                .iter()
                .rfind(|f| !matches!(f, AgentStreamEvent::WorkflowProgress(_)))
                .is_some_and(|f| matches!(f, AgentStreamEvent::Finish(_))),
            "the clean result's Finish must flow while a background bash is alive, got {seq:?}"
        );
        assert!(
            !frames.iter().any(|f| matches!(f, AgentStreamEvent::SegmentBreak)),
            "no suppression SegmentBreak for a bash-only roster, got {seq:?}"
        );
    }

    // Interrupt-vs-natural-completion race: if a real terminal result trails the
    // synthetic settlement, its Finish must be swallowed (ONE Finish per turn —
    // the relay already broke) and no spurious empty-turn Tip may fire.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trailing_real_finish_after_synthetic_settlement_is_swallowed() {
        use aionui_session::SubagentStatus;
        let script = vec![
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-wf".into(),
                label: Some("wf".into()),
                status: SubagentStatus::Running,
                parent_ref: None,
                kind: Some(aionui_session::SubagentTaskKind::WorkflowContainer),
            }),
            env(SessionEvent::MessageDelta {
                item_id: "m".into(),
                text: "launching workflow".into(),
            }),
            // Launch result — suppressed.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
            // Kill drain → synthetic settlement (task_notification: no task_type).
            env(SessionEvent::SubagentUpdate {
                r#ref: "task-wf".into(),
                label: Some("wf".into()),
                status: SubagentStatus::Interrupted,
                parent_ref: None,
                kind: None,
            }),
            // Trailing real terminal (the race) — must NOT produce a second Finish.
            env(SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 0,
                outcome: aionui_session::TurnOutcome::EndTurn,
            }),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        let finish_count = frames
            .iter()
            .filter(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .count();
        assert_eq!(finish_count, 1, "trailing real Finish is swallowed, got {seq:?}");
        assert!(
            !frames.iter().any(|f| matches!(f, AgentStreamEvent::Tips(_))),
            "no spurious empty-turn Tip after the synthetic settlement, got {seq:?}"
        );
    }

    // THE FIX (live: dev 2026-07-31, conv ee61bd05 stuck "processing"): the
    // swallow guard armed by a cancel-drain settlement must disarm when the
    // envelope `turn_gen` advances. claude_conn NEVER emits `TurnStarted` (only
    // the codex/acp adapters synthesize it), so a reset keyed on that arm alone
    // is dead code on the claude stream — the guard leaked into the follow-up
    // turn and ate its real Finish, so the relay never broke and the turn stayed
    // open forever. The script mirrors the live log: gen 1 = workflow launch
    // (suppressed result) + kill drain (synthetic Finish); gen 2 = follow-up
    // message answered with claude's usual double terminal result.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn swallow_guard_disarms_when_turn_gen_advances() {
        use aionui_session::SubagentStatus;
        let script = vec![
            env_gen(
                1,
                SessionEvent::SubagentUpdate {
                    r#ref: "task-wf".into(),
                    label: Some("wf".into()),
                    status: SubagentStatus::Running,
                    parent_ref: None,
                    kind: Some(aionui_session::SubagentTaskKind::WorkflowContainer),
                },
            ),
            env_gen(
                1,
                SessionEvent::MessageDelta {
                    item_id: "m1".into(),
                    text: "launching workflow".into(),
                },
            ),
            // Launch result — suppressed while the workflow is in flight.
            env_gen(
                1,
                SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                },
            ),
            // User cancel → kill drain → synthetic settlement Finish (arms the guard).
            env_gen(
                1,
                SessionEvent::SubagentUpdate {
                    r#ref: "task-wf".into(),
                    label: Some("wf".into()),
                    status: SubagentStatus::Interrupted,
                    parent_ref: None,
                    kind: None,
                },
            ),
            // ── Follow-up message: the reader bumps turn_gen on the accepted Send. ──
            env_gen(
                2,
                SessionEvent::PromptAccepted {
                    client_msg_id: "u-2".into(),
                },
            ),
            env_gen(
                2,
                SessionEvent::MessageDelta {
                    item_id: "m2".into(),
                    text: "follow-up answer".into(),
                },
            ),
            // claude's double terminal per turn (known-benign duplicate).
            env_gen(
                2,
                SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                },
            ),
            env_gen(
                2,
                SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                },
            ),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        let last_content = seq
            .iter()
            .rposition(|f| *f == "content")
            .expect("follow-up turn text present");
        let last_finish = seq
            .iter()
            .rposition(|f| *f == "finish")
            .unwrap_or_else(|| panic!("no Finish at all — guard ate the follow-up turn's terminal, got {seq:?}"));
        assert!(
            last_finish > last_content,
            "the follow-up turn's real Finish must flow after its content (guard must disarm on gen advance), got {seq:?}"
        );
        let finish_count = frames
            .iter()
            .filter(|f| matches!(f, AgentStreamEvent::Finish(_)))
            .count();
        assert!(
            finish_count >= 2,
            "expected the settlement Finish AND the follow-up turn's Finish, got {seq:?}"
        );
    }

    // Cross-gen guard for the empty-turn Tip. The interrupt-vs-completion race can
    // leave a trailing real `TurnResult{is_error:false}` on the OLD gen AFTER the
    // synthetic settlement — with `saw_visible_output` already reset to false, that
    // terminal arms `pending_empty_turn_tip`, and the swallow guard `continue`s past
    // its Finish without draining it. This asserts that a Some(tip) so armed on gen 1
    // can never surface on the NEXT (real, output-bearing) turn's Finish as a spurious
    // ACP_EMPTY_TURN. The guarantee is structural: `pending_empty_turn_tip` is a
    // per-iteration binding (dropped at the end of each envelope), so it cannot cross
    // the gen boundary — this test pins that invariant against future refactors that
    // might hoist the binding out of the loop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_turn_tip_armed_on_trailing_result_does_not_leak_to_next_turn() {
        use aionui_session::SubagentStatus;
        let script = vec![
            env_gen(
                1,
                SessionEvent::SubagentUpdate {
                    r#ref: "task-wf".into(),
                    label: Some("wf".into()),
                    status: SubagentStatus::Running,
                    parent_ref: None,
                    kind: Some(aionui_session::SubagentTaskKind::WorkflowContainer),
                },
            ),
            env_gen(
                1,
                SessionEvent::MessageDelta {
                    item_id: "m1".into(),
                    text: "launching workflow".into(),
                },
            ),
            // Launch result — suppressed while the workflow is in flight.
            env_gen(
                1,
                SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                },
            ),
            // User cancel → kill drain → synthetic settlement Finish. Arms the swallow
            // guard AND resets `saw_visible_output` to false.
            env_gen(
                1,
                SessionEvent::SubagentUpdate {
                    r#ref: "task-wf".into(),
                    label: Some("wf".into()),
                    status: SubagentStatus::Interrupted,
                    parent_ref: None,
                    kind: None,
                },
            ),
            // Trailing real terminal (the race): with `saw_visible_output` false this
            // ARMS `pending_empty_turn_tip`, but the guard swallows its Finish — so the
            // tip is never drained on THIS turn. It must be dropped, not carried over.
            env_gen(
                1,
                SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                },
            ),
            // ── Follow-up turn on the NEXT gen: it DOES produce visible output, so it
            // must never receive an empty-turn Tip. ──
            env_gen(
                2,
                SessionEvent::PromptAccepted {
                    client_msg_id: "u-2".into(),
                },
            ),
            env_gen(
                2,
                SessionEvent::MessageDelta {
                    item_id: "m2".into(),
                    text: "follow-up answer".into(),
                },
            ),
            env_gen(
                2,
                SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                },
            ),
        ];
        let frames = drain_script(script).await;
        let seq: Vec<&str> = frames.iter().map(frame_name).collect();
        assert!(
            !frames.iter().any(|f| matches!(f, AgentStreamEvent::Tips(_))),
            "an empty-turn Tip armed on the trailing gen-1 result must not leak onto \
             the output-bearing gen-2 turn's Finish, got {seq:?}"
        );
        // Sanity: the follow-up turn's real Finish still flows after its content, so
        // the assertion above is testing a turn that actually reached a terminal.
        let last_content = seq
            .iter()
            .rposition(|f| *f == "content")
            .expect("follow-up turn text present");
        let last_finish = seq
            .iter()
            .rposition(|f| *f == "finish")
            .expect("follow-up turn Finish present");
        assert!(
            last_finish > last_content,
            "follow-up turn's Finish must flow after its content, got {seq:?}"
        );
    }

    /// Backend that reports one scripted pending permission — models a permission
    /// raised before the client subscribed, which the REST /confirmations recovery
    /// path must be able to rebuild.
    struct PendingPermBackend(aionui_session::PendingPermissionView);

    #[async_trait::async_trait]
    impl SessionBackend for PendingPermBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        fn pending_permission_requests(&self) -> Vec<aionui_session::PendingPermissionView> {
            vec![self.0.clone()]
        }
    }

    // get_confirmations must recover a pending AskUserQuestion as a question card
    // (its options), not an empty/allow-deny card — else a page refresh loses the
    // question and the turn hangs. (Regression guard: get_confirmations used to
    // return an empty Vec unconditionally.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_confirmations_recovers_pending_ask_user_question() {
        let backend: Arc<dyn SessionBackend> = Arc::new(PendingPermBackend(aionui_session::PendingPermissionView {
            request_id: "req-recover".into(),
            tool_name: "AskUserQuestion".into(),
            // The BARE questions[] array — matching what claude_conn's
            // pending_permission_requests() actually stores
            // (`perm.input.get("questions").cloned()`). The old fixture carried
            // the {questions:[…]} wrapper, so the projection passed here while
            // silently degrading to Allow/Reject against the real backend
            // (caught live in the 2026-08-04 e2e).
            questions: Some(serde_json::json!([{
                "question": "Which?",
                "options": [{"label": "A"}, {"label": "B"}]
            }])),
        }));
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let confs = task.get_confirmations();
        assert_eq!(confs.len(), 1, "the pending permission must be recovered");
        assert_eq!(
            confs[0].call_id, "req-recover",
            "card id == request_id for live/recovered de-dup"
        );
        let labels: Vec<&str> = confs[0].options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["A", "B"],
            "recovered as the question's options, not allow/deny"
        );
    }

    // A pending ordinary tool permission recovers as the generic allow/deny card.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_confirmations_recovers_generic_permission() {
        let backend: Arc<dyn SessionBackend> = Arc::new(PendingPermBackend(aionui_session::PendingPermissionView {
            request_id: "req-tool".into(),
            tool_name: "Bash".into(),
            questions: None,
        }));
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let confs = task.get_confirmations();
        assert_eq!(confs.len(), 1);
        let vals: Vec<String> = confs[0]
            .options
            .iter()
            .filter_map(|o| o.value.as_str().map(str::to_owned))
            .collect();
        assert_eq!(vals, vec!["allow", "allow_always", "reject"]);
    }

    /// Backend whose capabilities advertise modes+models but whose current_* never
    /// changes — models the claude constraint that an in-band switch is NOT reflected
    /// in capabilities(). Proves set_config_option's optimistic override makes the
    /// response satisfy the frontend's Observed contract regardless.
    pub(super) struct StaticCapsBackend;

    #[async_trait::async_trait]
    impl SessionBackend for StaticCapsBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            use aionui_session::{ModeInfo, ModelInfo};
            Capabilities {
                available_modes: vec![
                    ModeInfo {
                        id: "default".into(),
                        name: "Default".into(),
                        description: None,
                    },
                    ModeInfo {
                        id: "plan".into(),
                        name: "Plan".into(),
                        description: None,
                    },
                ],
                current_mode: Some("default".into()),
                available_models: vec![
                    ModelInfo {
                        id: "opus".into(),
                        name: "Opus".into(),
                        description: None,
                        reasoning_efforts: vec![],
                    },
                    ModelInfo {
                        id: "sonnet".into(),
                        name: "Sonnet".into(),
                        description: None,
                        reasoning_efforts: vec![],
                    },
                ],
                current_model: Some("opus".into()),
                ..Default::default()
            }
        }
    }

    // set_config_option("mode") must return Observed with the requested value even
    // though capabilities().current_mode never moves — the optimistic override drives
    // the observed re-read. (Regression guard for the "switching mode → command_ack"
    // error the origin frontend rejects.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_config_option_mode_returns_observed_via_override() {
        let backend: Arc<dyn SessionBackend> = Arc::new(StaticCapsBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let resp = task.set_config_option("mode", "plan").await.unwrap();
        assert!(
            matches!(resp.confirmation, aionui_api_types::ConfigOptionConfirmation::Observed),
            "mode switch must be Observed, got {:?}",
            resp.confirmation
        );
        let opts = resp.config_options.expect("config_options present");
        let mode_opt = opts.iter().find(|o| o.id == "mode").expect("mode option");
        assert_eq!(
            mode_opt.current_value.as_deref(),
            Some("plan"),
            "current_value reflects the switch"
        );
    }

    /// A backend that advertises an effort axis with a current level, like claude does
    /// once `system/init` lands. Mirrors `StaticCapsBackend` otherwise.
    pub(super) struct EffortCapsBackend;

    #[async_trait::async_trait]
    impl SessionBackend for EffortCapsBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            use aionui_session::ModelInfo;
            Capabilities {
                available_models: vec![ModelInfo {
                    id: "opus".into(),
                    name: "Opus".into(),
                    description: None,
                    reasoning_efforts: vec!["low".into(), "high".into()],
                }],
                current_model: Some("opus".into()),
                // The user never picked this explicitly — it is what the CLI reported.
                current_effort: Some("high".into()),
                ..StaticCapsBackend.capabilities()
            }
        }
    }

    /// A backend that never announces a catalog, like agy: its modes are static, so it
    /// has nothing to push and only ever exposes them through `capabilities()`.
    pub(super) struct NoCatalogEventBackend;

    #[async_trait::async_trait]
    impl SessionBackend for NoCatalogEventBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            StaticCapsBackend.capabilities()
        }
    }

    /// A confirmation must reach the frontend even when the backend never emits
    /// `CatalogUpdated`.
    ///
    /// The pump re-projects the option snapshot from the last catalog it saw, but agy
    /// emits none at all (its modes are static — zero `CatalogUpdated` in that backend).
    /// Gating the confirmation on that catalog meant agy's frame was never sent, so the
    /// picker sat on "switching…" forever with no signal that could ever clear it — the
    /// user could not tell when, or whether, the switch had landed.
    ///
    /// REST is the missing supply: `get_config_options` holds the backend handle and the
    /// full catalog, and the frontend always reads it before switching.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_backend_without_catalog_events_still_confirms() {
        let backend: Arc<dyn SessionBackend> = Arc::new(NoCatalogEventBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        // What the frontend does on mount — and the only place this backend's catalog
        // is ever visible.
        let _ = task.get_config_options().await.unwrap();

        let mut rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        let runtime = task.runtime_for_test();
        runtime.set_mode_override("plan".to_string());
        let Some((modes, models)) = runtime.last_catalog() else {
            panic!("reading config options must leave the pump a catalog to re-project");
        };
        emit_config_options_snapshot(&modes, &models, runtime);

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Ok(ev) = rx.recv().await {
                if let AgentStreamEvent::AcpConfigOption(v) = ev {
                    return Some(v);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .expect("a confirmation frame must be emitted");

        let mode = frame
            .get("config_options")
            .and_then(|v| v.as_array())
            .and_then(|a| {
                a.iter()
                    .find(|o| o.get("category").and_then(|c| c.as_str()) == Some("mode"))
            })
            .expect("the mode axis must ride the frame");
        assert_eq!(mode.get("current_value").and_then(|v| v.as_str()), Some("plan"));
    }

    /// A confirmation frame must not blank out the OTHER axes it re-sends.
    ///
    /// The frontend REPLACES its whole snapshot on `acp_config_option`, so every axis in
    /// that frame overwrites what the picker had. The pump resolves each highlight from
    /// the runtime's optimistic overrides, which are `None` for an axis the user never
    /// touched — so re-projecting after a mode confirmation wiped the effort level that
    /// REST had correctly reported from `capabilities().current_effort`, and the "思考强度"
    /// picker went blank on every mode switch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_confirmation_frame_preserves_the_effort_level() {
        use aionui_session::{ModeInfo, ModelInfo};
        let backend: Arc<dyn SessionBackend> = Arc::new(EffortCapsBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        // The frontend always reads REST first; that is where the effort level becomes
        // known, and it is the value the confirmation frame must not contradict.
        let rest = task.get_config_options().await.unwrap();
        assert_eq!(
            rest.config_options
                .iter()
                .find(|o| o.category.as_deref() == Some("thought_level"))
                .and_then(|o| o.current_value.as_deref()),
            Some("high"),
            "precondition: REST reports the effort level from capabilities"
        );

        let mut rx = crate::agent_task::IAgentTask::subscribe(task.as_ref());
        task.runtime_for_test().set_last_catalog(
            vec![ModeInfo {
                id: "plan".into(),
                name: "Plan".into(),
                description: None,
            }],
            vec![ModelInfo {
                id: "opus".into(),
                name: "Opus".into(),
                description: None,
                reasoning_efforts: vec!["low".into(), "high".into()],
            }],
        );
        emit_config_options_snapshot(
            &[ModeInfo {
                id: "plan".into(),
                name: "Plan".into(),
                description: None,
            }],
            &[ModelInfo {
                id: "opus".into(),
                name: "Opus".into(),
                description: None,
                reasoning_efforts: vec!["low".into(), "high".into()],
            }],
            task.runtime_for_test(),
        );

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Ok(ev) = rx.recv().await {
                if let AgentStreamEvent::AcpConfigOption(v) = ev {
                    return Some(v);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .expect("a config-option frame");

        let effort = frame
            .get("config_options")
            .and_then(|v| v.as_array())
            .and_then(|a| {
                a.iter()
                    .find(|o| o.get("category").and_then(|c| c.as_str()) == Some("thought_level"))
            })
            .expect("the effort axis must ride the frame");
        assert_eq!(
            effort.get("current_value").and_then(|v| v.as_str()),
            Some("high"),
            "the pushed frame must not blank the effort level the user can see"
        );
    }

    /// A backend that applies a mode switch only from the NEXT turn, e.g. codex
    /// ("Override the approval policy for subsequent turns" —
    /// samples/codex-cli/0.146.0/schema/v2/ThreadSettingsUpdateParams.json), or claude
    /// while a turn is in flight (the control frame is queued and drained before the
    /// next prompt).
    pub(super) struct NextTurnEffectBackend;

    #[async_trait::async_trait]
    impl SessionBackend for NextTurnEffectBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                mode_switch_effect: aionui_session::ModeSwitchEffect::NextTurn,
                ..StaticCapsBackend.capabilities()
            }
        }
    }

    /// When the backend cannot apply the switch until the next turn, the response must
    /// SAY so instead of reporting `Observed`.
    ///
    /// `Observed` here was self-fulfilling: the task cached the requested value as an
    /// optimistic override and then read it straight back, so the frontend was told the
    /// switch had landed while the agent was still enforcing the old mode — the whole
    /// point of this change. The reported `current_value` must likewise stay on the mode
    /// actually in force, because that is what the picker shows as "the permission you
    /// have right now".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_next_turn_backend_reports_pending_not_observed() {
        let backend: Arc<dyn SessionBackend> = Arc::new(NextTurnEffectBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let resp = task.set_config_option("mode", "plan").await.unwrap();
        assert!(
            matches!(
                resp.confirmation,
                aionui_api_types::ConfigOptionConfirmation::PendingNextTurn
            ),
            "a next-turn backend must report PendingNextTurn, got {:?}",
            resp.confirmation
        );
        let opts = resp.config_options.expect("config_options present");
        let mode_opt = opts.iter().find(|o| o.id == "mode").expect("mode option");
        assert_eq!(
            mode_opt.current_value.as_deref(),
            Some("default"),
            "current_value must stay on the mode still in force, not jump to the request"
        );
    }

    // Same for model — critical because claude gives set_model NO confirmation wire,
    // so ONLY the override can make it read back as observed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_config_option_model_returns_observed_via_override() {
        let backend: Arc<dyn SessionBackend> = Arc::new(StaticCapsBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        let resp = task.set_config_option("model", "sonnet").await.unwrap();
        assert!(
            matches!(resp.confirmation, aionui_api_types::ConfigOptionConfirmation::Observed),
            "model switch must be Observed, got {:?}",
            resp.confirmation
        );
        // And get_model reflects the override too (picker highlight follows).
        let m = task.get_model().await.unwrap().model_info.expect("model_info");
        assert_eq!(m.current_model_id.as_deref(), Some("sonnet"));
    }

    // #3: a runtime switch to a value NOT in the advertised catalog is REJECTED
    // (bad_request), not silently dropped and not dispatched — the user's chosen
    // reject-and-report behavior. Non-empty catalog that omits the value → reject.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn set_config_option_rejects_invalid_mode_and_model() {
        let backend: Arc<dyn SessionBackend> = Arc::new(StaticCapsBackend);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );

        let mode_err = task
            .set_config_option("mode", "no-such-mode")
            .await
            .expect_err("a mode outside the catalog must be rejected");
        assert!(
            matches!(mode_err, AgentError::BadRequest(_)),
            "invalid mode → BadRequest, got {mode_err:?}"
        );

        let model_err = task
            .set_config_option("model", "no-such-model")
            .await
            .expect_err("a model outside the catalog must be rejected");
        assert!(
            matches!(model_err, AgentError::BadRequest(_)),
            "invalid model → BadRequest, got {model_err:?}"
        );

        // The optimistic overrides must NOT have moved (nothing was dispatched).
        assert!(
            task.runtime.mode_override().is_none() && task.runtime.model_override().is_none(),
            "a rejected switch must not set an optimistic override"
        );
    }

    // codex ToolOutputDelta (streamed command stdout) must surface as tool_call
    // frames carrying the CUMULATIVE output (the frontend REPLACES output on merge,
    // so sending raw deltas would show only the last chunk). Each frame keys on the
    // item_id so the frontend appends to the right tool.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tool_output_delta_accumulates_cumulative_output() {
        let script = vec![
            env(SessionEvent::ToolOutputDelta {
                item_id: "call_0".into(),
                text: "line-1\n".into(),
            }),
            env(SessionEvent::ToolOutputDelta {
                item_id: "call_0".into(),
                text: "line-2\n".into(),
            }),
        ];
        let frames = drain_script(script).await;
        let outputs: Vec<String> = frames
            .iter()
            .filter_map(|f| match f {
                AgentStreamEvent::ToolCall(d) if d.call_id == "call_0" => d.output.clone(),
                _ => None,
            })
            .collect();
        // Two frames: first the 1st chunk, then the cumulative 1st+2nd (not just "line-2").
        assert_eq!(outputs, vec!["line-1\n".to_string(), "line-1\nline-2\n".to_string()]);
    }

    // ── Defect 1: process-reap on task drop ───────────────────────────────
    // Faithfully models `ClaudeSessionBackend`: `events()` subscribes to a
    // broadcast `Sender` the backend struct OWNS, so the event stream stays open
    // (pending, never Closed) exactly as long as the backend is alive — and reaping
    // the child CLI happens in the backend's `Drop`. If `spawn_event_pump` captured a
    // backend `Arc`, that Arc would keep `event_tx` alive after the task Arc is
    // dropped, so the stream would never Close, the pump loop would never exit, the
    // backend would never Drop, and the child CLI would leak. This test proves the
    // pump holds ONLY the stream: dropping the sole task Arc must fire the backend's
    // Drop (i.e. reap) promptly.
    struct ReapBackend {
        // Owning this sender keeps `events()` subscribers pending while the backend
        // lives, mirroring the real backend's `event_tx` field.
        event_tx: broadcast::Sender<SessionEnvelope>,
        // Fired from `Drop` — stands in for "the child process was reaped".
        reap_signal: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl SessionBackend for ReapBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            // Subscribe here (like ClaudeSessionBackend::events): the returned stream
            // captures ONLY the Receiver, never `self`. It yields nothing and only
            // ends when every Sender — i.e. the field below — is dropped.
            let rx = self.event_tx.subscribe();
            futures_util::stream::unfold(rx, |mut rx| async move {
                match rx.recv().await {
                    Ok(env) => Some((env, rx)),
                    Err(_) => None,
                }
            })
            .boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
    }

    impl Drop for ReapBackend {
        fn drop(&mut self) {
            if let Some(tx) = self.reap_signal.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    }

    #[tokio::test]
    async fn marked_session_reap_ready_waits_for_terminal_and_background_settlement() {
        use std::time::Duration;

        for keep_background in [false, true] {
            let (event_tx, _) = broadcast::channel(8);
            let backend = Arc::new(ReapBackend {
                event_tx: event_tx.clone(),
                reap_signal: std::sync::Mutex::new(None),
            });
            let task = SessionAgentTask::new(
                AgentType::Antigravity,
                "conv-1".into(),
                "user-1".into(),
                "/w".into(),
                backend,
                None,
            );
            let mut events = task.subscribe();
            task.runtime.set_status(ConversationStatus::Running);
            task.mark_reap_on_turn_end();
            assert!(task.reap_on_turn_end());
            let mut ready = task.wait_reap_ready().unwrap();
            assert!(futures_util::poll!(ready.as_mut()).is_pending());

            if keep_background {
                event_tx
                    .send(env(SessionEvent::ToolCall {
                        tool_use_id: "call-detached".into(),
                        name: "commandExecution".into(),
                        subagent: aionui_session::SubagentKind::Inline,
                        input: serde_json::json!({ "type": "commandExecution", "source": "unifiedExecStartup" }),
                        parent_tool_use_id: None,
                    }))
                    .unwrap();
            }
            event_tx
                .send(env(SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                }))
                .unwrap();

            if keep_background {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while !matches!(events.recv().await.unwrap(), AgentStreamEvent::Finish(_)) {}
                })
                .await
                .expect("turn terminal must be published while the detached tool is live");
                assert_eq!(task.status(), Some(ConversationStatus::Finished));
                assert_eq!(task.live_background_tasks(), 1);
                assert!(futures_util::poll!(ready.as_mut()).is_pending());

                event_tx
                    .send(env(SessionEvent::ToolResult {
                        tool_use_id: "call-detached".into(),
                        is_error: false,
                        content: vec![],
                        parent_tool_use_id: None,
                    }))
                    .unwrap();
            }

            tokio::time::timeout(Duration::from_secs(2), ready)
                .await
                .expect("the pump must notify after final settlement");
            assert_eq!(task.status(), Some(ConversationStatus::Finished));
            assert_eq!(task.live_background_tasks(), 0);
            let mut settled_frame_published = false;
            while let Ok(event) = events.try_recv() {
                settled_frame_published |= match event {
                    AgentStreamEvent::Finish(_) => !keep_background,
                    AgentStreamEvent::ToolCall(data) => {
                        keep_background && data.call_id == "call-detached" && data.status == ToolCallStatus::Completed
                    }
                    _ => false,
                };
            }
            assert!(settled_frame_published);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_task_reaps_backend() {
        let (reaped_tx, reaped_rx) = tokio::sync::oneshot::channel();
        let (event_tx, _keep) = broadcast::channel(8);
        let backend: Arc<dyn SessionBackend> = Arc::new(ReapBackend {
            event_tx,
            reap_signal: std::sync::Mutex::new(Some(reaped_tx)),
        });
        // `_keep` is dropped here, so the ONLY remaining Sender is the backend's field
        // — the reap now hinges purely on the backend being dropped.
        drop(_keep);
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        // Let the pump subscribe and settle into its await.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Drop the sole strong task Arc. Post-fix, this drops `task.backend` (the only
        // long-lived backend Arc) → ReapBackend::drop fires. Pre-fix, the pump held a
        // backend Arc and this would hang.
        drop(task);

        tokio::time::timeout(std::time::Duration::from_secs(2), reaped_rx)
            .await
            .expect("backend must be dropped (reaped) promptly after the task Arc is dropped")
            .expect("reap signal delivered");
    }

    // Build a persisted-handshake value in the SHAPE `spawn_catalog_writeback` stores
    // (the top-level `{available_models:[{id,label}], current_model_id}` column shape).
    fn handshake_with_catalog() -> aionui_api_types::AgentHandshake {
        aionui_api_types::AgentHandshake {
            available_models: Some(serde_json::json!({
                "available_models": [
                    {"id": "opus", "label": "Opus"},
                    {"id": "sonnet", "label": "Sonnet"},
                ],
                "current_model_id": "sonnet",
            })),
            available_modes: Some(serde_json::json!({
                "available_modes": [
                    {"id": "default", "name": "Default"},
                    {"id": "plan", "name": "Plan"},
                ],
                "current_mode_id": "plan",
            })),
            ..Default::default()
        }
    }

    // Cold-start resume: the backend's live capabilities() is still empty (initialize
    // round-trip not landed), but the persisted-handshake preload populates the picker
    // so it is NOT blank. This is the fix for "session-port history-open shows an empty
    // model list for ~seconds while ACP's persisted preload keeps it filled".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn preload_serves_catalog_when_live_capabilities_empty() {
        // ScriptBackend has empty capabilities() → live catalog is absent.
        let backend: Arc<dyn SessionBackend> = Arc::new(ScriptBackend(Vec::new()));
        let task = SessionAgentTask::new_with_preload(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &handshake_with_catalog(),
            None,
            None,
        );

        // get_model serves the preloaded catalog + persisted current model.
        let m = task
            .get_model()
            .await
            .unwrap()
            .model_info
            .expect("model_info from preload");
        assert_eq!(
            m.available_models.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["opus", "sonnet"],
        );
        assert_eq!(m.current_model_id.as_deref(), Some("sonnet"));

        // get_config_options renders both mode+model selects from the preload.
        let opts = task.get_config_options().await.unwrap().config_options;
        let model_opt = opts
            .iter()
            .find(|o| o.id == "model")
            .expect("model select from preload");
        assert_eq!(
            model_opt.options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
            vec!["opus", "sonnet"],
        );
        assert_eq!(model_opt.current_value.as_deref(), Some("sonnet"));
        let mode_opt = opts.iter().find(|o| o.id == "mode").expect("mode select from preload");
        assert_eq!(mode_opt.current_value.as_deref(), Some("plan"));

        // mode() serves the preloaded current mode.
        assert_eq!(task.mode().await.unwrap().mode, "plan");
    }

    // The live catalog OVERWRITES the preload the instant it is present: even though a
    // (stale) preload is supplied, a backend with non-empty capabilities() serves the
    // live values — matching ACP's "fill-when-empty, live-overwrites" semantics and
    // preventing a stale persisted catalog from masking a fresh engine's model list.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_capabilities_overwrite_stale_preload() {
        use super::pump_tests::StaticCapsBackend;
        // Preload advertises a codex-shaped catalog; live StaticCapsBackend advertises
        // opus/sonnet with current=opus. Live must win on every axis.
        let stale = aionui_api_types::AgentHandshake {
            available_models: Some(serde_json::json!({
                "available_models": [{"id": "stale-model", "label": "Stale"}],
                "current_model_id": "stale-model",
            })),
            ..Default::default()
        };
        let backend: Arc<dyn SessionBackend> = Arc::new(StaticCapsBackend);
        let task = SessionAgentTask::new_with_preload(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &stale,
            None,
            None,
        );
        let m = task.get_model().await.unwrap().model_info.expect("model_info");
        assert_eq!(
            m.available_models.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["opus", "sonnet"],
            "live capabilities must overwrite the stale preload"
        );
        assert_eq!(m.current_model_id.as_deref(), Some("opus"));
    }

    // Cold-start pre-init: the backend has already seeded `current_model`/`current_mode`
    // from the RESOLVED snapshot (claude_conn spawn: `caps.current_model = config.model`,
    // config.model = persisted `current_model_id`), but `available_models` is still empty
    // (the initialize round-trip has not landed). The persisted-handshake preload's
    // current is STALE (frozen at the prior session's write-back, which does not re-run on
    // a mid-turn switch). The picker must show the backend's snapshot-seeded current — the
    // model claude actually runs — NOT the stale preload current, even though the LIST is
    // served from preload in this same window. This is the per-axis-independent fallback.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn caps_current_wins_over_stale_preload_while_list_is_empty() {
        // Backend: current seeded (user last switched to opus), but lists still empty.
        struct CurrentOnlyBackend;
        #[async_trait::async_trait]
        impl SessionBackend for CurrentOnlyBackend {
            async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
                Ok(CommandReceipt {
                    accepted: true,
                    admission: Admission::NoTurn,
                    turn_gen: 0,
                })
            }
            fn events(&self) -> BoxStream<'static, SessionEnvelope> {
                use futures_util::StreamExt as _;
                futures_util::stream::empty().boxed()
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities {
                    current_model: Some("opus".into()),
                    current_mode: Some("default".into()),
                    ..Default::default()
                }
            }
        }

        // Preload (prior write-back) still says sonnet/plan — the pre-switch values.
        let backend: Arc<dyn SessionBackend> = Arc::new(CurrentOnlyBackend);
        let task = SessionAgentTask::new_with_preload(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &handshake_with_catalog(),
            None,
            None,
        );

        let m = task.get_model().await.unwrap().model_info.expect("model_info");
        // LIST comes from the preload (backend list is empty pre-init)...
        assert_eq!(
            m.available_models.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            vec!["opus", "sonnet"],
            "list falls back to preload while the backend list is empty"
        );
        // ...but the CURRENT is the backend's snapshot-seeded model, NOT the stale preload.
        assert_eq!(
            m.current_model_id.as_deref(),
            Some("opus"),
            "current_model must be the backend's snapshot-seeded value, not the stale preload's sonnet"
        );

        let opts = task.get_config_options().await.unwrap().config_options;
        let model_opt = opts.iter().find(|o| o.id == "model").expect("model select");
        assert_eq!(model_opt.current_value.as_deref(), Some("opus"));
        let mode_opt = opts.iter().find(|o| o.id == "mode").expect("mode select");
        assert_eq!(
            mode_opt.current_value.as_deref(),
            Some("default"),
            "current_mode must be the backend's snapshot-seeded value, not the stale preload's plan"
        );
        assert_eq!(task.mode().await.unwrap().mode, "default");
    }
}

/// Layer D force-kill regression (spec §10.1/§10.2/§10.3/§10.7, plan §5 T4–T6):
/// the direct-CLI `SessionAgentTask` kill path. Before this fix `kill` was a
/// Drop-only no-op that silently failed while an orchestrator held an `Arc`
/// clone of the task (ELECTRON-3RW). These tests pin the fixed behavior: a
/// `UserCancelTimeout` kill emits a clean `Finish` AND really terminates the
/// backend, even with an external `Arc` held; and it is idempotent + isolated
/// from the non-force-kill reasons.
#[cfg(test)]
mod force_kill_tests {
    use super::*;
    use crate::agent_task::{AgentInstance, IAgentTask};
    use crate::types::SendMessageData;
    use aionui_common::{AgentKillReason, ConversationStatus};
    use aionui_session::{
        Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope,
    };
    use futures_util::stream::BoxStream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A backend whose `events()` NEVER terminates (the turn stays in flight —
    /// no natural `Finish`, exactly the workflow-in-progress window), and whose
    /// `terminate()` bumps a shared counter so the force-kill delegation is
    /// observable without a real process.
    struct TerminateCountingBackend {
        terminate_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl SessionBackend for TerminateCountingBackend {
        async fn dispatch(&self, c: Command) -> Result<CommandReceipt, BackendError> {
            let admission = match c {
                Command::Send { .. } => Admission::Started,
                _ => Admission::NoTurn,
            };
            Ok(CommandReceipt {
                accepted: true,
                admission,
                turn_gen: 1,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            // Never yields → the turn never converges on its own; only kill can.
            futures_util::stream::pending().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities::default()
        }
        async fn terminate(&self) {
            self.terminate_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Task-1 brief: `SessionAgentTask::supports_midturn_delivery` must read
    /// straight through to the backend's declared capability bit — no
    /// reinterpretation, no default override.
    struct MidturnCapableBackend {
        supports_midturn_delivery: bool,
    }

    #[async_trait::async_trait]
    impl SessionBackend for MidturnCapableBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 1,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_midturn_delivery: self.supports_midturn_delivery,
                ..Capabilities::default()
            }
        }
    }

    #[tokio::test]
    async fn supports_midturn_delivery_reads_through_backend_capabilities() {
        for expected in [true, false] {
            let backend: Arc<dyn SessionBackend> = Arc::new(MidturnCapableBackend {
                supports_midturn_delivery: expected,
            });
            let task = SessionAgentTask::new(
                AgentType::Acp,
                "conv-1".into(),
                "user-1".into(),
                "/w".into(),
                backend,
                None,
            );
            assert_eq!(IAgentTask::supports_midturn_delivery(task.as_ref()), expected);
        }
    }

    fn build_task_with_counter() -> (Arc<SessionAgentTask>, Arc<AtomicUsize>) {
        let counter = Arc::new(AtomicUsize::new(0));
        let backend: Arc<dyn SessionBackend> = Arc::new(TerminateCountingBackend {
            terminate_calls: Arc::clone(&counter),
        });
        let task = SessionAgentTask::new(
            AgentType::Acp,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
        );
        (task, counter)
    }

    /// Drive a turn to `Running` (emits `Start` on the runtime channel).
    async fn start_turn(task: &SessionAgentTask) {
        IAgentTask::send_message(
            task,
            SendMessageData {
                content: "hello".into(),
                msg_id: "m1".into(),
                turn_id: None,
                files: Vec::new(),
                inject_skills: Vec::new(),
            },
        )
        .await
        .expect("send accepted");
    }

    /// Return the next TERMINAL frame (`Finish`/`Error`), skipping lifecycle
    /// frames like `Start`. `None` if none arrives within the bounded window.
    async fn next_terminal(rx: &mut broadcast::Receiver<AgentStreamEvent>) -> Option<AgentStreamEvent> {
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
                Ok(Ok(ev)) => match ev {
                    AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_) => return Some(ev),
                    _ => continue,
                },
                _ => return None,
            }
        }
    }

    /// T4: `UserCancelTimeout` on the Session path forces a clean `Finish` AND a
    /// real backend `terminate`, even while an external `Arc<SessionAgentTask>`
    /// (the orchestrator) is still held — the case the old Drop-only kill missed.
    #[tokio::test]
    async fn user_cancel_timeout_forces_clean_finish_and_terminate_with_external_arc() {
        let (task, counter) = build_task_with_counter();
        let mut rx = IAgentTask::subscribe(task.as_ref());
        start_turn(task.as_ref()).await;
        assert_eq!(
            IAgentTask::status(task.as_ref()),
            Some(ConversationStatus::Running),
            "turn should be in flight before kill"
        );

        // An orchestrator legitimately holds a clone of the Arc for the whole turn.
        let orchestrator_hold = Arc::clone(&task);

        let inst = AgentInstance::Session(Arc::clone(&task));
        inst.kill_and_wait(Some(AgentKillReason::UserCancelTimeout)).await;

        // (a) clean Finish broadcast — NOT a crash Error.
        let terminal = next_terminal(&mut rx).await.expect("a terminal frame after kill");
        assert!(
            matches!(terminal, AgentStreamEvent::Finish(_)),
            "kill must broadcast a clean Finish (not Error), got {terminal:?}"
        );
        // (b) runtime converged to Finished.
        assert_eq!(IAgentTask::status(task.as_ref()), Some(ConversationStatus::Finished));
        // (c) backend really terminated once — independent of the still-held Arc.
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "backend.terminate must be awaited exactly once"
        );
        assert!(
            Arc::strong_count(&task) >= 2,
            "orchestrator still holds the Arc — Drop did NOT fire, yet terminate ran"
        );

        drop(orchestrator_hold);
        drop(inst);
    }

    #[tokio::test]
    async fn stalled_kill_emits_only_nonretryable_error_then_terminates() {
        let (task, counter) = build_task_with_counter();
        let mut rx = IAgentTask::subscribe(task.as_ref());
        start_turn(task.as_ref()).await;
        let inst = AgentInstance::Session(task.clone());
        inst.kill_and_wait(Some(AgentKillReason::TurnStalled)).await;
        assert!(
            matches!(next_terminal(&mut rx).await,Some(AgentStreamEvent::Error(e)) if e.code==Some(aionui_api_types::AgentErrorCode::UserAgentTurnStalled) && e.retryable==Some(false))
        );
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        task.runtime.emit_finish_once();
        assert!(next_terminal(&mut rx).await.is_none());
    }

    /// T5: idempotence — a repeated force-kill (or a late real Finish) does not
    /// re-broadcast; status stays `Finished`.
    #[tokio::test]
    async fn repeated_user_cancel_kill_does_not_double_broadcast() {
        let (task, _counter) = build_task_with_counter();
        let mut rx = IAgentTask::subscribe(task.as_ref());
        start_turn(task.as_ref()).await;

        let inst = AgentInstance::Session(Arc::clone(&task));
        inst.kill_and_wait(Some(AgentKillReason::UserCancelTimeout)).await;
        let first = next_terminal(&mut rx).await.expect("first Finish");
        assert!(matches!(first, AgentStreamEvent::Finish(_)));
        assert_eq!(IAgentTask::status(task.as_ref()), Some(ConversationStatus::Finished));

        // Second force-kill → emit_finish_once is a no-op in the Finished state.
        inst.kill_and_wait(Some(AgentKillReason::UserCancelTimeout)).await;
        let again = next_terminal(&mut rx).await;
        assert!(again.is_none(), "no second Finish broadcast, got {again:?}");
        assert_eq!(IAgentTask::status(task.as_ref()), Some(ConversationStatus::Finished));
    }

    #[tokio::test]
    async fn runtime_restart_forces_clean_finish_and_terminates_backend() {
        let (task, counter) = build_task_with_counter();
        let mut rx = IAgentTask::subscribe(task.as_ref());
        start_turn(task.as_ref()).await;

        let inst = AgentInstance::Session(Arc::clone(&task));
        inst.kill_and_wait(Some(AgentKillReason::RuntimeRestart)).await;

        let terminal = next_terminal(&mut rx).await.expect("a terminal frame after restart");
        assert!(
            matches!(terminal, AgentStreamEvent::Finish(_)),
            "runtime restart must finish the turn without an Error frame, got {terminal:?}"
        );
        assert_eq!(IAgentTask::status(task.as_ref()), Some(ConversationStatus::Finished));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    /// Closed-loop R6 / 23 `P-2`: every kill reason (including `IdleTimeout`,
    /// `TeamContextReset`, `ConversationContextReset`, `ConversationDeleted`,
    /// `TeamMcpRebuild`, and shutdown `None`) explicitly terminates the backend
    /// even when external `Arc` clones remain alive; warmup-only idle/rebuild
    /// teardown does not emit a phantom `Finish` frame.
    #[tokio::test]
    async fn all_kill_reasons_explicitly_terminate_backend_even_with_external_arc() {
        let reasons = [
            Some(AgentKillReason::IdleTimeout),
            Some(AgentKillReason::TeamContextReset),
            Some(AgentKillReason::ConversationContextReset),
            Some(AgentKillReason::ConversationDeleted),
            Some(AgentKillReason::TeamMcpRebuild),
            Some(AgentKillReason::TeamDeleted),
            Some(AgentKillReason::SessionRevoked),
            Some(AgentKillReason::Archived),
            None,
        ];
        for reason in reasons {
            let (task, counter) = build_task_with_counter();
            let mut rx = IAgentTask::subscribe(task.as_ref());
            start_turn(task.as_ref()).await;
            let external_hold = Arc::clone(&task);

            let inst = AgentInstance::Session(Arc::clone(&task));
            inst.kill_and_wait(reason).await;

            assert_eq!(
                counter.load(Ordering::SeqCst),
                1,
                "reason {reason:?} must explicitly await backend.terminate()"
            );
            let terminal = next_terminal(&mut rx).await;
            assert!(
                matches!(terminal, Some(AgentStreamEvent::Finish(_))),
                "running turn killed with {reason:?} must converge cleanly, got {terminal:?}"
            );
            drop(external_hold);
        }

        // Warmup-only (status == None) IdleTimeout / TeamMcpRebuild terminates backend
        // without broadcasting a spurious Finish event.
        for reason in [
            Some(AgentKillReason::IdleTimeout),
            Some(AgentKillReason::TeamMcpRebuild),
        ] {
            let (task, counter) = build_task_with_counter();
            let mut rx = IAgentTask::subscribe(task.as_ref());
            let external_hold = Arc::clone(&task);
            let inst = AgentInstance::Session(Arc::clone(&task));
            inst.kill_and_wait(reason).await;

            assert_eq!(counter.load(Ordering::SeqCst), 1);
            assert!(
                next_terminal(&mut rx).await.is_none(),
                "warmup-only {reason:?} must not emit a phantom Finish"
            );
            drop(external_hold);
        }
    }
}

#[cfg(test)]
mod cold_start_effort_tests {
    //! A resumed conversation rebuilds its pickers from the persisted catalog
    //! before the live handshake lands. That catalog carried only `{id,label}`,
    //! so the thought-level group was missing until the user left the
    //! conversation and came back — nothing re-publishes config options when
    //! the handshake arrives. Present since #609 moved claude/codex onto the
    //! direct-CLI path.
    use super::*;

    fn handshake_with(models: serde_json::Value) -> aionui_api_types::AgentHandshake {
        aionui_api_types::AgentHandshake {
            available_models: Some(models),
            ..Default::default()
        }
    }

    #[test]
    fn a_persisted_catalog_round_trips_per_model_efforts() {
        let caps = aionui_session::Capabilities {
            available_models: vec![aionui_session::ModelInfo {
                id: "opus".into(),
                name: "Opus".into(),
                description: None,
                reasoning_efforts: vec!["low".into(), "high".into()],
            }],
            current_model: Some("opus".into()),
            ..Default::default()
        };
        let partial = catalog_partial_from_caps(&caps).expect("catalog");
        let preload = CatalogPreload::from_handshake(&partial);

        assert_eq!(
            preload.available_models[0].reasoning_efforts,
            vec!["low".to_owned(), "high".to_owned()],
            "efforts must survive the write/read round trip, or a resumed \
             conversation opens without a thought-level picker"
        );
        // The whole point: this is what feeds the picker.
        assert_eq!(
            resolve_current_model_efforts(&preload.available_models, Some("opus")),
            vec!["low".to_owned(), "high".to_owned()]
        );
    }

    #[test]
    fn the_catalog_offers_an_effort_option() {
        // The new-conversation screen builds its effort picker from
        // `config_options` alone — `buildAgentRuntimeThoughtLevelOption` has no
        // fallback to a top-level column the way mode does, so without this the
        // control is absent exactly where the choice is made.
        let caps = aionui_session::Capabilities {
            available_models: vec![aionui_session::ModelInfo {
                id: "gpt-5.6-sol".into(),
                name: "GPT-5.6-Sol".into(),
                description: None,
                reasoning_efforts: vec!["low".into(), "high".into()],
            }],
            current_model: Some("gpt-5.6-sol".into()),
            current_effort: Some("high".into()),
            ..Default::default()
        };
        let partial = catalog_partial_from_caps(&caps).expect("catalog");
        let effort = partial
            .config_options
            .as_ref()
            .and_then(|v| v.as_array())
            .and_then(|a| {
                a.iter()
                    .find(|o| o.get("category").and_then(|v| v.as_str()) == Some("thought_level"))
            })
            .expect("an effort option must be offered")
            .clone();
        assert_eq!(effort["id"], "reasoning_effort");
        // Agent-level catalog: a session's current level must not leak into it
        // as everyone's default.
        assert!(effort["currentValue"].is_null(), "{effort}");
        assert_eq!(effort["options"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_backend_with_no_effort_axis_offers_no_option() {
        // agy folds effort into the model id; an empty select renders a dead
        // control.
        let caps = aionui_session::Capabilities {
            available_models: vec![aionui_session::ModelInfo {
                id: "gemini-3.6-flash-low".into(),
                name: "gemini-3.6-flash-low".into(),
                description: None,
                reasoning_efforts: Vec::new(),
            }],
            ..Default::default()
        };
        let partial = catalog_partial_from_caps(&caps).expect("catalog");
        let has_effort = partial
            .config_options
            .as_ref()
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .any(|o| o.get("category").and_then(|v| v.as_str()) == Some("thought_level"))
            })
            .unwrap_or(false);
        assert!(!has_effort, "{:?}", partial.config_options);
    }

    #[test]
    fn a_model_without_efforts_writes_no_key() {
        // agy folds effort into the model id and codex has no effort axis;
        // writing an empty array for them would change the stored column for
        // every backend to fix one.
        let caps = aionui_session::Capabilities {
            available_models: vec![aionui_session::ModelInfo {
                id: "gemini-3.6-flash-low".into(),
                name: "gemini-3.6-flash-low".into(),
                description: None,
                reasoning_efforts: Vec::new(),
            }],
            ..Default::default()
        };
        let partial = catalog_partial_from_caps(&caps).expect("catalog");
        let entry = &partial.available_models.as_ref().unwrap()["available_models"][0];
        assert!(entry.get("reasoning_efforts").is_none(), "{entry}");
    }

    #[test]
    fn a_catalog_written_before_this_field_still_loads() {
        // Every row already in the database predates the field.
        let preload = CatalogPreload::from_handshake(&handshake_with(serde_json::json!({
            "available_models": [{"id": "opus", "label": "Opus"}],
            "current_model_id": "opus",
        })));
        assert_eq!(preload.available_models.len(), 1);
        assert!(preload.available_models[0].reasoning_efforts.is_empty());
    }
}

#[cfg(test)]
mod catalog_writeback_tests {
    //! When a backend discovers models LATE. agy runs `agy models` off the open
    //! path (~3s cold, slower on a bad network), so the write-back must keep
    //! watching well past the point where modes are already known.
    use super::*;
    use aionui_session::{Admission, Capabilities, CommandReceipt, ModeInfo, ModelInfo};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// `catalog_partial_from_caps` nests the list under its own key alongside
    /// `current_*`, so reach through that wrapper rather than the outer value.
    fn nested_len(field: Option<&serde_json::Value>, key: &str) -> usize {
        field
            .and_then(|v| v.get(key))
            .and_then(|v| v.as_array())
            .map(|a| a.len())
            .unwrap_or(0)
    }

    /// Reports modes immediately and models only after `polls_before_models`
    /// calls to `capabilities()` — the write-back polls every 50ms, so the
    /// count sets how late discovery lands.
    struct LateModelsBackend {
        polls: AtomicUsize,
        polls_before_models: usize,
    }

    #[async_trait::async_trait]
    impl SessionBackend for LateModelsBackend {
        async fn dispatch(&self, _c: Command) -> Result<CommandReceipt, BackendError> {
            Ok(CommandReceipt {
                accepted: true,
                admission: Admission::NoTurn,
                turn_gen: 0,
            })
        }
        fn events(&self) -> BoxStream<'static, SessionEnvelope> {
            use futures_util::StreamExt as _;
            futures_util::stream::empty().boxed()
        }
        fn capabilities(&self) -> Capabilities {
            let n = self.polls.fetch_add(1, Ordering::SeqCst);
            let available_models = if n >= self.polls_before_models {
                vec![ModelInfo {
                    id: "gemini-3.6-flash-high".into(),
                    name: "gemini-3.6-flash-high".into(),
                    description: None,
                    reasoning_efforts: Vec::new(),
                }]
            } else {
                Vec::new()
            };
            Capabilities {
                available_modes: vec![ModeInfo {
                    id: "default".into(),
                    name: "Default".into(),
                    description: None,
                }],
                available_models,
                ..Default::default()
            }
        }
    }

    /// Drain the channel until a message carrying models arrives, or the
    /// write-back gives up. Returns every message it saw.
    async fn collect_until_models(
        rx: &mut tokio::sync::mpsc::Receiver<crate::registry::CatalogSyncMessage>,
    ) -> Vec<crate::registry::CatalogSyncMessage> {
        let mut seen = Vec::new();
        while let Some(msg) = rx.recv().await {
            let has_models = nested_len(msg.handshake.available_models.as_ref(), "available_models") > 0;
            seen.push(msg);
            if has_models {
                break;
            }
        }
        seen
    }

    #[tokio::test(start_paused = true)]
    async fn models_discovered_after_the_interim_publish_still_reach_the_catalog() {
        // 200 polls ≈ 10s: past the interim publish, well inside the model
        // window. Before this fix the write-back stopped at 5s and the model
        // picker stayed empty for the whole session with no error anywhere.
        let backend = Arc::new(LateModelsBackend {
            polls: AtomicUsize::new(0),
            polls_before_models: 200,
        });
        let (tx, mut rx) = crate::registry::catalog_channel_for_test(16);
        spawn_catalog_writeback("agent-1".into(), "user-1".into(), backend, tx);

        let seen = collect_until_models(&mut rx).await;
        let last = seen.last().expect("write-back published nothing at all");
        assert_eq!(
            nested_len(last.handshake.available_models.as_ref(), "available_models"),
            1,
            "late-discovered models never reached the catalog; saw {} message(s)",
            seen.len()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_backend_that_never_reports_models_still_publishes_its_modes() {
        // claude/codex fill capabilities from the handshake and may legitimately
        // have no model list. Waiting for the longer model window must not stop
        // their modes from landing.
        let backend = Arc::new(LateModelsBackend {
            polls: AtomicUsize::new(0),
            polls_before_models: usize::MAX,
        });
        let (tx, mut rx) = crate::registry::catalog_channel_for_test(16);
        spawn_catalog_writeback("agent-2".into(), "user-2".into(), backend, tx);

        let msg = rx.recv().await.expect("modes were never published");
        assert_eq!(msg.agent_metadata_id, "agent-2");
        assert!(
            nested_len(msg.handshake.available_modes.as_ref(), "available_modes") > 0,
            "expected the modes-only partial to be published"
        );
    }

    #[test]
    fn detached_exec_calls_are_recognised_by_codex_item_source() {
        use serde_json::json;
        // Live-captured shape (codex 0.145.0): every commandExecution item the
        // model launches carries `source: "unifiedExecStartup"`.
        let startup = json!({
            "type": "commandExecution",
            "command": "/bin/zsh -lc 'bun run build'",
            "status": "inProgress",
            "source": "unifiedExecStartup"
        });
        assert!(super::is_detached_exec_call(Some(&startup)));
        let interaction = json!({ "type": "commandExecution", "source": "unifiedExecInteraction" });
        assert!(super::is_detached_exec_call(Some(&interaction)));

        // Foreground/other sources and non-codex tools must still be cancelled
        // at turn end (an orphaned card would otherwise spin forever).
        assert!(!super::is_detached_exec_call(Some(&json!({ "source": "agent" }))));
        assert!(!super::is_detached_exec_call(Some(&json!({ "source": "userShell" }))));
        assert!(!super::is_detached_exec_call(Some(&json!({ "command": "ls" }))));
        assert!(!super::is_detached_exec_call(None));
    }

    #[tokio::test]
    async fn antigravity_instance_excludes_untrusted_team_mcp_and_preserves_acp_model_past_stale_catalog() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        // Seed a stale cached `agent_metadata` catalog that lacks `"claude-opus-4-6-thinking"`.
        let mut meta = super::build_mapping_tests::test_metadata(Some("antigravity"), None);
        meta.yolo_id = Some("yolo".into());
        meta.handshake.available_models = Some(json!({
            "available_models": [{ "id": "gemini-2.5-flash", "label": "Gemini 2.5 Flash" }],
            "current_model_id": "gemini-2.5-flash"
        }));
        let config = AcpBuildExtra {
            backend: Some("antigravity".into()),
            current_model_id: Some("claude-opus-4-6-thinking".into()),
            // Simulate a historical/legacy `extra` row carrying `team_mcp_stdio_config`.
            team_mcp_stdio_config: Some(aionui_api_types::TeamMcpStdioConfig {
                team_id: "team-1".into(),
                binary_path: "/opt/aioncore".into(),
                port: 19999,
                token: "secret-team-token".into(),
                slot_id: "slot-1".into(),
            }),
            session_mcp_servers: vec![aionui_api_types::SessionMcpServer {
                id: "mcp-team-collision".into(),
                name: aionui_api_types::TEAM_MCP_SERVER_NAME.into(),
                transport: aionui_api_types::SessionMcpTransport::Stdio {
                    command: "/opt/aioncore".into(),
                    args: vec!["mcp-team-stdio".into()],
                    env: Default::default(),
                },
            }],
            ..Default::default()
        };

        let spawner = Arc::new(super::build_mapping_tests::RecordingFailSpawner::default());
        let broadcaster: Arc<dyn EventBroadcaster> = Arc::new(aionui_realtime::BroadcastEventBus::new(16));

        let acp_err = build_antigravity_instance_with_transport(
            SessionBuildInputs {
                dynamic_mcp_server: None,
                conversation_id: "conv-r8-r13".into(),
                user_id: "u1".into(),
                workspace: dir.path().to_string_lossy().into_owned(),
                config: &config,
                metadata: &meta,
                skill_delivery: crate::factory::ResolvedSkillDelivery::default(),
                session_snapshot: None,
                backend_session_id: None,
                anchor_ticket: None,
                mcp_server_repo: None,
                runtime_env: &[],
                broadcaster: Arc::clone(&broadcaster),
                catalog_writeback: None,
                acp_session_repo: None,
                prompt_dump_dir: None,
                permission_hook_body: None,
                antigravity_hook: None,
            },
            spawner.clone(),
            true,
            false,
        )
        .await;
        assert!(acp_err.is_err());
        assert!(spawner.last_command().is_some());

        // Directly verify both `🔴 #13` (ACP model preserved past stale cached `agent_metadata`)
        // AND `🔴 #14` (`team_mcp_stdio_config` + `aionui-team` stripped, user MCP retained)!
        let mut config_with_user_mcp = config.clone();
        config_with_user_mcp
            .session_mcp_servers
            .push(aionui_api_types::SessionMcpServer {
                id: "mcp-user-docs".into(),
                name: "user-docs-mcp".into(),
                transport: aionui_api_types::SessionMcpTransport::Stdio {
                    command: "npx".into(),
                    args: vec!["-y".into(), "docs-mcp".into()],
                    env: Default::default(),
                },
            });
        let (_spec, _mode, generic_filtered) = spec_mode_model("conv-r8-r13", None, &config_with_user_mcp, None, &meta);
        assert_eq!(
            generic_filtered, None,
            "precondition: the generic model resolver filters out this explicit selection"
        );
        let (antigravity_model, antigravity_mcp_servers) =
            resolve_antigravity_model_and_mcp_specs(&config_with_user_mcp, None, Vec::new());
        assert_eq!(
            antigravity_model.as_deref(),
            Some("claude-opus-4-6-thinking"),
            "both Antigravity transports must preserve the explicit model past a stale catalog"
        );
        assert_eq!(antigravity_mcp_servers.len(), 1);
        assert_eq!(antigravity_mcp_servers[0].name, "user-docs-mcp");
        assert!(
            antigravity_mcp_servers
                .iter()
                .all(|s| s.name != aionui_api_types::TEAM_MCP_SERVER_NAME),
            "Antigravity must NEVER inject aionui-team stdio MCP in Ticket 19"
        );

        // Both transports drop the historical UI placeholder.
        let mut placeholder_cfg = config.clone();
        placeholder_cfg.current_model_id = Some("default".into());
        let (placeholder_model, _) = resolve_antigravity_model_and_mcp_specs(&placeholder_cfg, None, Vec::new());
        assert_eq!(placeholder_model, None);
    }

    #[tokio::test]
    async fn initial_bound_session_id_persists_and_mid_conversation_errors_preserve_anchor() {
        use aionui_session::{Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope, SessionEvent};

        struct PreboundBackend {
            tx: broadcast::Sender<SessionEnvelope>,
            terminated: std::sync::atomic::AtomicBool,
        }
        #[async_trait::async_trait]
        impl SessionBackend for PreboundBackend {
            async fn dispatch(&self, _cmd: Command) -> Result<CommandReceipt, aionui_session::BackendError> {
                Ok(CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, SessionEnvelope> {
                let rx = self.tx.subscribe();
                Box::pin(futures_util::stream::unfold(rx, |mut rx| async move {
                    rx.recv().await.ok().map(|e| (e, rx))
                }))
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities::default()
            }
            async fn terminate(&self) {
                self.terminated.store(true, Ordering::SeqCst);
            }
            fn is_terminated(&self) -> bool {
                self.terminated.load(Ordering::SeqCst)
            }
            fn current_backend_session_id(&self) -> Option<String> {
                Some("prebound-agy-sid-1".into())
            }
        }

        let (acp_repo, db) = super::persist_tests::seeded_repo().await;

        let (tx, _) = broadcast::channel(32);
        let backend = Arc::new(PreboundBackend {
            tx: tx.clone(),
            terminated: std::sync::atomic::AtomicBool::new(false),
        });
        let task = SessionAgentTask::new(
            AgentType::Antigravity,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            Some(Arc::clone(&acp_repo)),
        );

        // 1) `🔴 #11`: `prebound-agy-sid-1` (bound BEFORE `events()` subscribed) MUST be persisted!
        for _ in 0..40 {
            if acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref()
                == Some("prebound-agy-sid-1")
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref(),
            Some("prebound-agy-sid-1"),
            "BackendBound occurring before events() subscription must still persist session_id"
        );

        // 2) `🔴 #12`: Once Turn 1 completes cleanly, a Turn 2 error whose text happens to mention
        //    `unknown session` MUST NOT wipe the valid conversation anchor!
        let _ = tx.send(SessionEnvelope {
            session_id: "conv-1".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: "ok".into(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::EndTurn,
            },
        });
        let _ = tx.send(SessionEnvelope {
            session_id: "conv-1".into(),
            turn_gen: 2,
            event: SessionEvent::TurnResult {
                is_error: true,
                api_error_status: None,
                result_text: "tool error: external API reported unknown session xyz".into(),
                epoch: 2,
                outcome: aionui_session::TurnOutcome::Failed,
            },
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref(),
            Some("prebound-agy-sid-1"),
            "mid-conversation error after a completed turn must NEVER clear the live resume anchor"
        );

        // 3) `🔴 #11`: `kill_and_wait` terminates backend AND joins the event pump cleanly!
        task.kill_and_wait(Some(AgentKillReason::IdleTimeout)).await;
        assert!(task.pump_handle.lock().await.is_none());
        db.close().await;
    }

    #[tokio::test]
    async fn resume_rejected_during_dispatch_clears_once_and_fork_preserves_parent() {
        use futures_util::StreamExt as _;

        struct RejectingBackend {
            resume: bool,
            proven: std::sync::atomic::AtomicBool,
        }

        #[async_trait::async_trait]
        impl SessionBackend for RejectingBackend {
            async fn dispatch(&self, command: Command) -> Result<aionui_session::CommandReceipt, BackendError> {
                assert!(matches!(command, Command::Send { .. }));
                self.proven.store(self.resume, Ordering::SeqCst);
                Err(BackendError::SessionNotFound(
                    "no rollout found for thread id dead-sid".into(),
                ))
            }

            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                futures_util::stream::pending().boxed()
            }

            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }

            fn has_positive_resume_failure_proof(&self) -> bool {
                self.proven.load(Ordering::SeqCst)
            }
        }

        let (repo, _db) = crate::session_agent::persist_tests::seeded_repo().await;
        for resume in [true, false] {
            repo.update_session_id_for_user("user-1", "conv-1", "dead-sid")
                .await
                .unwrap();
            let spec = if resume {
                aionui_session::SessionSpec::Resume {
                    session_id: "conv-1".into(),
                    backend_session_id: Some("dead-sid".into()),
                }
            } else {
                aionui_session::SessionSpec::Fork {
                    session_id: "conv-1".into(),
                    parent_backend_session_id: "dead-sid".into(),
                    at_turn_id: None,
                }
            };
            let task = SessionAgentTask::new_with_preload_and_origin(
                AgentType::Acp,
                "conv-1".into(),
                "user-1".into(),
                "/w".into(),
                Arc::new(RejectingBackend {
                    resume,
                    proven: std::sync::atomic::AtomicBool::new(false),
                }),
                Some(repo.clone()),
                &aionui_api_types::AgentHandshake::default(),
                None,
                None,
                SessionAnchorOrigin::from_spec(&spec),
            );
            let mut events = task.subscribe();
            let err = task
                .send_message(SendMessageData {
                    content: "ping".into(),
                    msg_id: "msg-1".into(),
                    turn_id: None,
                    files: Vec::new(),
                    inject_skills: Vec::new(),
                })
                .await
                .unwrap_err();
            assert_eq!(
                err.code(),
                Some(aionui_api_types::AgentErrorCode::UserAgentSessionNotFound)
            );
            let anchor = repo.get_for_user("user-1", "conv-1").await.unwrap().unwrap().session_id;
            assert_eq!(anchor.as_deref(), (!resume).then_some("dead-sid"));
            assert!(!task.clear_dead_resume_anchor_if_proven().await.unwrap());
            let tips: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
                .filter_map(|event| match event {
                    AgentStreamEvent::Tips(tip) => Some(tip.content),
                    _ => None,
                })
                .collect();
            assert_eq!(tips.len(), usize::from(resume));
            if resume {
                assert_eq!(tips[0], DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT);
            }
            task.kill_and_wait(None).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fresh_session_turn_error_preserves_anchor_and_stale_g1_cas_never_clears_g2_anchor() {
        let (acp_repo, db) = crate::session_agent::persist_tests::seeded_repo().await;

        // Part A (`B15`): a `Fresh` session binds `fresh-sid-1` and then Turn 1 fails with
        // `"No conversation found"` (e.g. tool output or transient error) — MUST NOT clear!
        let fresh_guard = SessionAnchorGuard::new(SessionAnchorOrigin::Fresh);
        let _ = fresh_guard
            .try_bind_session_id(Some(acp_repo.as_ref()), "user-1", "conv-1", "fresh-sid-1", None)
            .await;
        assert_eq!(
            acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref(),
            Some("fresh-sid-1")
        );
        let dead_like_turn_err = SessionEvent::TurnResult {
            is_error: true,
            api_error_status: None,
            result_text: "No conversation found with session ID: xyz".into(),
            epoch: 1,
            outcome: aionui_session::TurnOutcome::Failed,
        };
        persist_side_effects_scoped(
            acp_repo.as_ref(),
            "user-1",
            "conv-1",
            &dead_like_turn_err,
            true,
            &fresh_guard,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref(),
            Some("fresh-sid-1"),
            "Fresh session must NEVER clear its newly bound session_id on a turn-1 error (B15)"
        );

        // Part B (`B13`): G1 opened as `Resume("sid-g1")`, then G2 rotated DB to `"sid-g2"`.
        // A late dead-anchor clear or stale bind from G1 MUST leave `"sid-g2"` intact via CAS!
        acp_repo
            .update_session_id_for_user("user-1", "conv-1", "sid-g2")
            .await
            .unwrap();
        let g1_guard = SessionAnchorGuard::new(SessionAnchorOrigin::Resume("sid-g1".into()));
        let _ = g1_guard
            .try_clear_dead_anchor(acp_repo.as_ref(), "user-1", "conv-1", None)
            .await;
        let _ = g1_guard
            .try_bind_session_id(Some(acp_repo.as_ref()), "user-1", "conv-1", "sid-g1-late", None)
            .await;
        assert_eq!(
            acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref(),
            Some("sid-g2"),
            "stale G1 CAS operations must NEVER clear or overwrite G2's session_id (B13)"
        );

        // Part C (`B15`): Resumed `AcpSessionBackend` whose `session/resume` SUCCEEDED
        // (`resume_error_flag == false`) and Turn 1 `session/prompt` fails with
        // `"No conversation found"` before any visible output MUST preserve `"sid-g2"`!
        struct ResumedAcpBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
            resume_err_flag: Arc<std::sync::atomic::AtomicBool>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for ResumedAcpBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            fn current_backend_session_id(&self) -> Option<String> {
                Some("sid-g2".into())
            }
            fn has_positive_resume_failure_proof(&self) -> bool {
                self.resume_err_flag.load(Ordering::SeqCst)
            }
        }
        let (ev_tx, _) = tokio::sync::broadcast::channel(16);
        let resume_err_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let resumed_backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(ResumedAcpBackend {
            tx: ev_tx.clone(),
            resume_err_flag: Arc::clone(&resume_err_flag),
        });
        let resumed_task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Antigravity,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            resumed_backend,
            Some(acp_repo.clone()),
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Resume("sid-g2".into()),
        );
        // Emit a Turn-1 prompt error with matching text while `resume_err_flag == false`:
        let _ = ev_tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-1".into(),
            turn_gen: 1,
            event: dead_like_turn_err.clone(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(
            acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref(),
            Some("sid-g2"),
            "post-resume Turn-1 prompt error with resume_error_flag=false must NEVER wipe anchor (B15)"
        );
        resumed_task.kill_and_wait(None).await;

        // Part C2 (`B13`): after `kill_and_wait` drains and revokes `anchor_guard`,
        // even a late `try_clear_dead_anchor` on that revoked generation MUST be a no-op
        // even when SQLite still holds the same `"sid-g2"`.
        assert_eq!(
            resumed_task
                .anchor_guard
                .try_clear_dead_anchor(acp_repo.as_ref(), "user-1", "conv-1", None)
                .await,
            Err(AnchorBindingError::AnchorCasConflict)
        );
        assert_eq!(
            acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .as_deref(),
            Some("sid-g2"),
            "revoked generation's late anchor clear must be rejected at persistence boundary (B13)"
        );

        // Part D (`B15`): on a fresh `Resume("sid-g2")` task whose `session/resume`
        // handshake genuinely fails (`turn_gen == 0`, `resume_err_flag == true`),
        // the event pump clears `"sid-g2"` via CAS so the next turn opens Fresh!
        let (ev_tx2, _) = tokio::sync::broadcast::channel(16);
        let resume_err_flag2 = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let failing_resume_backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(ResumedAcpBackend {
            tx: ev_tx2.clone(),
            resume_err_flag: Arc::clone(&resume_err_flag2),
        });
        let failing_resume_task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Antigravity,
            "conv-1".into(),
            "user-1".into(),
            "/w".into(),
            failing_resume_backend,
            Some(acp_repo.clone()),
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Resume("sid-g2".into()),
        );
        let mut resume_events = failing_resume_task.subscribe();
        let mut resume_failure = dead_like_turn_err;
        if let SessionEvent::TurnResult { outcome, .. } = &mut resume_failure {
            *outcome = aionui_session::TurnOutcome::ResumeFailed;
        }
        let _ = ev_tx2.send(aionui_session::SessionEnvelope {
            session_id: "conv-1".into(),
            turn_gen: 0,
            event: resume_failure,
        });
        let mut cleared = false;
        for _ in 0..40 {
            if acp_repo
                .get_for_user("user-1", "conv-1")
                .await
                .unwrap()
                .and_then(|r| r.session_id)
                .is_none()
            {
                cleared = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            cleared,
            "confirmed session/resume failure (resume_error_flag=true) must clear dead anchor via CAS (B15)"
        );
        let tips = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut tips = Vec::new();
            loop {
                match resume_events.recv().await.unwrap() {
                    AgentStreamEvent::Tips(tip) => tips.push(tip.content),
                    AgentStreamEvent::Error(_) => break tips,
                    _ => {}
                }
            }
        })
        .await
        .expect("the persisted clear must be announced before the terminal");
        assert_eq!(tips, [DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT.to_owned()]);
        assert_eq!(
            failing_resume_task
                .anchor_guard
                .try_clear_dead_anchor(acp_repo.as_ref(), "user-1", "conv-1", None)
                .await,
            Ok(false)
        );
        assert!(
            !std::iter::from_fn(|| resume_events.try_recv().ok())
                .any(|event| matches!(event, AgentStreamEvent::Tips(tip)
                if tip.content == DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT))
        );
        failing_resume_task.kill_and_wait(None).await;
        db.close().await;
    }

    /// Ticket 24 guard 4: When the upper conversation layer holds a running
    /// `StreamRelay` (`status == Running`) and the user clicks Stop (`cancel`),
    /// if the backend authoritatively reports `has_active_turn() == false` after
    /// `Command::Cancel` (e.g. Codex `active_turn_id == None && !turn_in_flight`),
    /// `SessionAgentTask::cancel` must converge immediately by emitting `Finish`
    /// instead of stranding the relay for the 15s `UserCancelTimeout` force-kill.
    #[tokio::test]
    async fn cancel_when_backend_has_no_active_turn_emits_finish_without_watchdog() {
        struct IdleOnCancelBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for IdleOnCancelBackend {
            async fn dispatch(
                &self,
                cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                let admission = match cmd {
                    aionui_session::Command::Send { .. } => aionui_session::Admission::NoTurn,
                    _ => aionui_session::Admission::NoTurn,
                };
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn has_active_turn(&self) -> bool {
                false
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(16);
        let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(IdleOnCancelBackend { tx });
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Acp,
            "conv-orphan-cancel".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );
        let mut rx = task.subscribe();
        task.send_message(SendMessageData {
            content: "stuck".into(),
            msg_id: "m-stuck".into(),
            turn_id: Some("t-stuck".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("send accepted");
        assert_eq!(task.status(), Some(ConversationStatus::Running));

        task.cancel().await.expect("cancel accepted");

        let saw_finish = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(
            saw_finish,
            "cancel with no active backend turn must emit Finish immediately so StreamRelay exits without waiting 15s"
        );
        assert_eq!(task.status(), Some(ConversationStatus::Finished));
        task.kill_and_wait(None).await;
    }

    /// Ticket 24 guard 5: When a flight-period `send_message` folds into a live
    /// backend turn (`Admission::NoTurn`, `turn_gen` unchanged) after an earlier
    /// `TurnResult` in the same `turn_gen` had already set `terminal_result_seen`,
    /// `session-pump` must re-arm so the merged turn's `TurnResult` emits `Finish`
    /// instead of being swallowed as a duplicate terminal.
    #[tokio::test]
    async fn noturn_send_rearms_pump_so_merged_turn_terminal_is_not_swallowed() {
        struct MergedTurnBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for MergedTurnBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::NoTurn,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            fn can_fold_send_into_active_turn(&self) -> bool {
                true
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(16);
        let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(MergedTurnBackend { tx: tx.clone() });
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Acp,
            "conv-noturn-rearm".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );
        let mut rx = task.subscribe();

        // Turn 1 settles under turn_gen = 1 (`terminal_result_seen = true`).
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-noturn-rearm".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        let first_finish = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(first_finish, "precondition: first TurnResult emitted Finish");

        // Now user sends a follow-up that steers/merges as `Admission::NoTurn` (still turn_gen = 1).
        task.send_message(SendMessageData {
            content: "follow-up".into(),
            msg_id: "m-follow".into(),
            turn_id: Some("t-follow".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("noturn send accepted");

        // Merged turn finishes under the same turn_gen = 1 — must NOT be swallowed!
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-noturn-rearm".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        let second_finish = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(
            second_finish,
            "NoTurn send must re-arm terminal_result_seen so the merged turn's Finish is not swallowed"
        );
        task.kill_and_wait(None).await;
    }

    /// Ticket 03 guard: Back-to-back `TurnResult`s in the same `turn_gen` WITHOUT an
    /// intervening `Admission::NoTurn` `send_message` must still emit `Finish` only
    /// once, while an explicit `Admission::NoTurn` `send_message` re-arms the pump for
    /// one merged terminal (converging task status to `Finished`) and re-enables
    /// duplicate-terminal deduplication afterwards.
    #[tokio::test]
    async fn noturn_send_rearms_pump_once_and_preserves_same_gen_duplicate_terminal_dedup() {
        struct MergedTurnBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for MergedTurnBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::NoTurn,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            fn can_fold_send_into_active_turn(&self) -> bool {
                true
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(32);
        let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(MergedTurnBackend { tx: tx.clone() });
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Acp,
            "conv-noturn-dedup".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );
        let mut rx = task.subscribe();

        let send_turn_result = |tx: &tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>| {
            let _ = tx.send(aionui_session::SessionEnvelope {
                session_id: "conv-noturn-dedup".into(),
                turn_gen: 1,
                event: SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: String::new(),
                    epoch: 1,
                    outcome: aionui_session::TurnOutcome::default(),
                },
            });
        };
        let send_catalog_sentinel = |tx: &tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>| {
            let _ = tx.send(aionui_session::SessionEnvelope {
                session_id: "conv-noturn-dedup".into(),
                turn_gen: 1,
                event: SessionEvent::CatalogUpdated {
                    modes: vec![ModeInfo {
                        id: "auto".into(),
                        name: "Auto".into(),
                        description: None,
                    }],
                    models: vec![ModelInfo {
                        id: "gpt-5".into(),
                        name: "GPT-5".into(),
                        ..Default::default()
                    }],
                    slash_commands: vec![],
                },
            });
        };

        // 1. First TurnResult under turn_gen = 1 emits Finish once and converges status.
        send_turn_result(&tx);
        let first_finish = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(first_finish, "first TurnResult must emit Finish");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        // 2. Back-to-back duplicate TurnResult in turn_gen = 1 WITHOUT NoTurn send_message
        //    must be swallowed (zero extra Finish / Tips before the FIFO sentinel lands).
        send_turn_result(&tx);
        send_catalog_sentinel(&tx);
        let (saw_sentinel_1, extra_finishes_1, extra_tips_1) =
            tokio::time::timeout(std::time::Duration::from_millis(250), async {
                let mut finishes = 0usize;
                let mut tips = 0usize;
                while let Ok(ev) = rx.recv().await {
                    match ev {
                        AgentStreamEvent::Finish(_) => finishes += 1,
                        AgentStreamEvent::Tips(_) => tips += 1,
                        AgentStreamEvent::AcpConfigOption(_) => return (true, finishes, tips),
                        _ => {}
                    }
                }
                (false, finishes, tips)
            })
            .await
            .expect("catalog sentinel after duplicate TurnResult must arrive");
        assert!(saw_sentinel_1);
        assert_eq!(
            extra_finishes_1, 0,
            "duplicate same-gen TurnResult without NoTurn send must not emit a second Finish"
        );
        assert_eq!(
            extra_tips_1, 0,
            "duplicate same-gen TurnResult without NoTurn send must not emit a stray empty-turn Tip"
        );

        // 3. Admission::NoTurn send_message explicitly re-arms the pump for the merged turn,
        //    so a zero-content TurnResult under turn_gen = 1 emits Finish and converges status.
        task.send_message(SendMessageData {
            content: "merged follow-up".into(),
            msg_id: "m-merged".into(),
            turn_id: Some("t-merged".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("NoTurn send_message must succeed");

        send_turn_result(&tx);
        let merged_finish = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(merged_finish, "merged NoTurn turn must emit Finish");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        // 4. Another duplicate TurnResult in turn_gen = 1 after the merged turn settled
        //    must STILL be deduplicated (re-arm is consumed once per NoTurn send).
        send_turn_result(&tx);
        send_catalog_sentinel(&tx);
        let (saw_sentinel_2, extra_finishes_2) = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            let mut finishes = 0usize;
            while let Ok(ev) = rx.recv().await {
                match ev {
                    AgentStreamEvent::Finish(_) => finishes += 1,
                    AgentStreamEvent::AcpConfigOption(_) => return (true, finishes),
                    _ => {}
                }
            }
            (false, finishes)
        })
        .await
        .expect("second catalog sentinel must arrive");
        assert!(saw_sentinel_2);
        assert_eq!(
            extra_finishes_2, 0,
            "duplicate TurnResult after merged turn settled must remain deduplicated"
        );

        task.kill_and_wait(None).await;
    }

    /// Ticket 04 companion guard: When `backend.has_active_turn()` returns `true`
    /// (default `SessionBackend` contract used by `ClaudeSessionBackend`, or an ACP/Codex
    /// backend with a live wire turn still draining its cancelled response),
    /// `SessionAgentTask::cancel` must NOT emit a premature `Finish`; the running turn
    /// stays `Running` until the backend's real `TurnResult` arrives.
    #[tokio::test]
    async fn cancel_when_backend_has_active_turn_waits_for_real_terminal() {
        struct ActiveOnCancelBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for ActiveOnCancelBackend {
            async fn dispatch(
                &self,
                cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                let admission = match cmd {
                    aionui_session::Command::Send { .. } => aionui_session::Admission::Started,
                    _ => aionui_session::Admission::NoTurn,
                };
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            fn can_fold_send_into_active_turn(&self) -> bool {
                true
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(16);
        let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(ActiveOnCancelBackend { tx: tx.clone() });
        assert!(
            backend.has_active_turn().await,
            "default SessionBackend::has_active_turn() must remain true (Claude workflow drain contract)"
        );
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Acp,
            "conv-active-cancel".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );
        let mut rx = task.subscribe();
        task.send_message(SendMessageData {
            content: "background workflow".into(),
            msg_id: "m-active".into(),
            turn_id: Some("t-active".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("send accepted");
        assert_eq!(task.status(), Some(ConversationStatus::Running));

        task.cancel().await.expect("cancel accepted");

        let saw_premature_finish = tokio::time::timeout(std::time::Duration::from_millis(120), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(
            !saw_premature_finish,
            "cancel while backend has an active turn must NOT emit premature Finish"
        );
        assert_eq!(task.status(), Some(ConversationStatus::Running));

        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-active-cancel".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        let saw_real_finish = tokio::time::timeout(std::time::Duration::from_millis(250), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(saw_real_finish, "real cancelled TurnResult must emit Finish");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        task.kill_and_wait(None).await;
    }

    /// Ticket 05 guard: `EVENT_CHANNEL_CAPACITY` is widened to `4_096`, and
    /// `SessionAgentTask::subscribe_with_lag_probe` snapshots `baseline_seq` before
    /// subscribing so lagging subscribers recover `Finish` / `Error` from their own
    /// turn while never replaying an earlier turn's terminal.
    #[tokio::test]
    async fn session_runtime_lag_probe_tracks_4096_ring_and_isolates_baseline_seq() {
        assert_eq!(EVENT_CHANNEL_CAPACITY, 4_096);

        struct PassiveBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for PassiveBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(32);
        let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(PassiveBackend { tx: tx.clone() });
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Codex,
            "conv-lag-probe".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );

        let (mut rx1, probe1) = task.subscribe_with_lag_probe();
        let probe1 = probe1.expect("SessionAgentTask must return Some(probe)");
        assert!(probe1().is_none(), "probe must be empty before any turn finishes");

        // Turn 1 finishes cleanly.
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-lag-probe".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx1.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    break;
                }
            }
        })
        .await
        .expect("turn 1 Finish must arrive");
        assert!(
            matches!(probe1(), Some(AgentStreamEvent::Finish(_))),
            "turn 1 probe must recover turn 1 Finish"
        );

        // Turn 2 subscribes AFTER Turn 1 settled -> baseline_seq == 1.
        let (mut rx2, probe2) = task.subscribe_with_lag_probe();
        let probe2 = probe2.expect("SessionAgentTask must return Some(probe)");
        assert!(
            probe2().is_none(),
            "turn 2 probe must NOT replay turn 1 Finish while turn 2 has not terminated"
        );

        // Turn 2 finishes with an Error -> probe2 recovers AgentStreamEvent::Error.
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-lag-probe".into(),
            turn_gen: 2,
            event: SessionEvent::TurnResult {
                is_error: true,
                api_error_status: Some(500),
                result_text: "subagent upstream failure".into(),
                epoch: 2,
                outcome: aionui_session::TurnOutcome::Failed,
            },
        });
        let observed_err = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx2.recv().await {
                if let AgentStreamEvent::Error(err) = ev {
                    return err;
                }
            }
            panic!("rx2 closed before Error");
        })
        .await
        .expect("turn 2 Error must arrive");
        assert!(
            matches!(
                probe2(),
                Some(AgentStreamEvent::Error(ref recovered))
                    if recovered.message == observed_err.message && recovered.code == observed_err.code
            ),
            "turn 2 probe must recover exact turn 2 Error"
        );

        task.kill_and_wait(None).await;
    }

    /// L2 R1 Standards #1 + Spec #4: `LagTerminalProbe` and `SequencedLagTerminalProbe`
    /// hold only `Weak<SessionRuntime>`, so holding live probes after `kill()` + dropping
    /// `SessionAgentTask` never keeps `SessionRuntime` or `tx: broadcast::Sender` open.
    #[tokio::test]
    async fn session_runtime_lag_probe_weak_ref_closes_tx_on_kill_and_drop() {
        struct ClosableBackend {
            tx: std::sync::Mutex<Option<tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>>>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for ClosableBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self
                    .tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .expect("sender open")
                    .subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn terminate(&self) {
                let _ = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(16);
        let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(ClosableBackend {
            tx: std::sync::Mutex::new(Some(tx.clone())),
        });
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Codex,
            "conv-weak-lag-probe".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );

        let (mut rx_plain, lag_probe) = task.subscribe_with_lag_probe();
        let lag_probe = lag_probe.expect("lag_probe present");
        let agent_instance = crate::agent_task::AgentInstance::Session(Arc::clone(&task));
        let (mut rx_seq, baseline_seq, seq_probe) = agent_instance.subscribe_with_sequenced_lag_probe();
        let seq_probe = seq_probe.expect("sequenced lag_probe present");
        drop(agent_instance);
        assert_eq!(baseline_seq, 0);
        assert!(lag_probe().is_none());
        assert!(seq_probe(0).is_none());

        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-weak-lag-probe".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        drop(tx);

        for rx in [&mut rx_plain, &mut rx_seq] {
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while let Ok(ev) = rx.recv().await {
                    if matches!(ev, AgentStreamEvent::Finish(_)) {
                        break;
                    }
                }
            })
            .await
            .expect("Finish must arrive before kill");
        }
        assert!(matches!(lag_probe(), Some(AgentStreamEvent::Finish(_))));
        assert!(matches!(seq_probe(0), Some((1, AgentStreamEvent::Finish(_)))));
        assert!(
            seq_probe(1).is_none(),
            "sequenced probe must filter out seq <= min_exclusive_seq"
        );

        task.kill(None).expect("kill succeeds");
        drop(task);

        let closed_plain = tokio::time::timeout(std::time::Duration::from_secs(1), rx_plain.recv())
            .await
            .expect("rx_plain must resolve promptly after kill + drop");
        assert!(
            matches!(closed_plain, Err(broadcast::error::RecvError::Closed)),
            "holding LagTerminalProbe/SequencedLagTerminalProbe must not keep broadcast::Sender open: {closed_plain:?}"
        );
        let closed_seq = tokio::time::timeout(std::time::Duration::from_secs(1), rx_seq.recv())
            .await
            .expect("rx_seq must resolve promptly after kill + drop");
        assert!(matches!(closed_seq, Err(broadcast::error::RecvError::Closed)));
        assert!(lag_probe().is_none(), "Weak runtime must upgrade to None after drop");
        assert!(seq_probe(0).is_none(), "Weak runtime must upgrade to None after drop");
        drop((lag_probe, seq_probe));
    }

    /// L2 R1 Spec #3: Pre-dispatch baseline-gated `NoTurn` re-arm handles both races:
    /// (1) `TurnResult` emitted *inside* `backend.dispatch(Send)` before `Ok(NoTurn)` resumes
    ///     still emits the merged turn's `Finish`;
    /// (2) mid-turn `NoTurn` `Send` where `TurnResult` precedes a trailing same-`turn_gen`
    ///     `PromptAccepted` expires the re-arm guard as a no-op and keeps status `Finished`.
    #[tokio::test]
    async fn noturn_pre_dispatch_rearm_handles_inline_turn_result_and_trailing_prompt_accepted() {
        enum DispatchPlan {
            InlineTurnResultBeforeNoTurn {
                turn_gen: u64,
                emitted_notify: Arc<tokio::sync::Notify>,
                release_rx: tokio::sync::oneshot::Receiver<()>,
            },
            Immediate {
                admission: aionui_session::Admission,
                turn_gen: u64,
            },
        }
        struct ScriptedNoTurnBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
            plans: tokio::sync::Mutex<std::collections::VecDeque<DispatchPlan>>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for ScriptedNoTurnBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                let plan = self.plans.lock().await.pop_front().expect("scripted dispatch plan");
                match plan {
                    DispatchPlan::InlineTurnResultBeforeNoTurn {
                        turn_gen,
                        emitted_notify,
                        release_rx,
                    } => {
                        let _ = self.tx.send(aionui_session::SessionEnvelope {
                            session_id: "conv-noturn-races".into(),
                            turn_gen,
                            event: SessionEvent::TurnResult {
                                is_error: false,
                                api_error_status: None,
                                result_text: String::new(),
                                epoch: turn_gen,
                                outcome: aionui_session::TurnOutcome::default(),
                            },
                        });
                        emitted_notify.notify_waiters();
                        let _ = release_rx.await;
                        Ok(aionui_session::CommandReceipt {
                            accepted: true,
                            admission: aionui_session::Admission::NoTurn,
                            turn_gen,
                        })
                    }
                    DispatchPlan::Immediate { admission, turn_gen } => Ok(aionui_session::CommandReceipt {
                        accepted: true,
                        admission,
                        turn_gen,
                    }),
                }
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            fn can_fold_send_into_active_turn(&self) -> bool {
                true
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(32);
        let emitted_notify = Arc::new(tokio::sync::Notify::new());
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let mut plans = std::collections::VecDeque::new();
        plans.push_back(DispatchPlan::InlineTurnResultBeforeNoTurn {
            turn_gen: 1,
            emitted_notify: Arc::clone(&emitted_notify),
            release_rx,
        });
        plans.push_back(DispatchPlan::Immediate {
            admission: aionui_session::Admission::Started,
            turn_gen: 2,
        });
        plans.push_back(DispatchPlan::Immediate {
            admission: aionui_session::Admission::NoTurn,
            turn_gen: 2,
        });

        let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(ScriptedNoTurnBackend {
            tx: tx.clone(),
            plans: tokio::sync::Mutex::new(plans),
        });
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Codex,
            "conv-noturn-races".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );
        let mut rx = task.subscribe();

        // Settle initial turn_gen = 1 so `terminal_result_seen == true`.
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-noturn-races".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    break;
                }
            }
        })
        .await
        .expect("initial turn_gen=1 Finish must arrive");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        // Race (1): `TurnResult(turn_gen=1)` arrives INSIDE `dispatch(Send)` BEFORE `send_message` resumes.
        let notified = emitted_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let task_for_send = Arc::clone(&task);
        let send_handle = tokio::spawn(async move {
            task_for_send
                .send_message(SendMessageData {
                    content: "merged inline".into(),
                    msg_id: "m-inline".into(),
                    turn_id: Some("t-inline".into()),
                    files: vec![],
                    inject_skills: vec![],
                })
                .await
        });
        notified.await;

        // Observe the second Finish WHILE `dispatch(Send)` is still suspended on `release_rx`!
        let inline_finish = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(
            inline_finish,
            "pre-dispatch NoTurn guard must re-arm pump even before dispatch().await returns"
        );
        assert!(!send_handle.is_finished(), "dispatch(Send) was still in flight");

        let _ = release_tx.send(());
        send_handle
            .await
            .expect("join send task")
            .expect("NoTurn send succeeds");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        // Race (2): Start turn_gen = 2, fold a mid-turn `NoTurn` `Send` into it, then emit
        // `TurnResult(turn_gen=2)` BEFORE trailing `PromptAccepted(turn_gen=2)`.
        task.send_message(SendMessageData {
            content: "start turn 2".into(),
            msg_id: "m-t2".into(),
            turn_id: Some("t-2".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("turn 2 Started send succeeds");
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-noturn-races".into(),
            turn_gen: 2,
            event: SessionEvent::MessageDelta {
                item_id: "item-t2".into(),
                text: "working".into(),
            },
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Text(_)) {
                    break;
                }
            }
        })
        .await
        .expect("turn 2 Text must arrive");
        assert_eq!(task.status(), Some(ConversationStatus::Running));

        task.send_message(SendMessageData {
            content: "midturn steer via send".into(),
            msg_id: "m-t2-mid".into(),
            turn_id: Some("t-2-mid".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("turn 2 mid-turn NoTurn send succeeds");

        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-noturn-races".into(),
            turn_gen: 2,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 2,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    break;
                }
            }
        })
        .await
        .expect("turn 2 Finish must arrive");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        // Trailing `PromptAccepted` at the same `turn_gen = 2` + FIFO catalog sentinel.
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-noturn-races".into(),
            turn_gen: 2,
            event: SessionEvent::PromptAccepted {
                client_msg_id: "m-t2-mid".into(),
            },
        });
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-noturn-races".into(),
            turn_gen: 2,
            event: SessionEvent::CatalogUpdated {
                modes: vec![ModeInfo {
                    id: "auto".into(),
                    name: "Auto".into(),
                    description: None,
                }],
                models: vec![ModelInfo {
                    id: "gpt-5".into(),
                    name: "GPT-5".into(),
                    ..Default::default()
                }],
                slash_commands: vec![],
            },
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, AgentStreamEvent::AcpConfigOption(_)) {
                    break;
                }
            }
        })
        .await
        .expect("catalog sentinel after trailing PromptAccepted must arrive");
        assert_eq!(
            task.status(),
            Some(ConversationStatus::Finished),
            "trailing PromptAccepted after TurnResult must NOT flip status back to Running"
        );

        task.kill_and_wait(None).await;
    }

    /// L2 R1 Spec #2: When `deliver_midturn` fails with `"no active turn to steer"` and
    /// `!backend.has_active_turn()`, it awaits Turn 1's `TurnResult` flush through
    /// `spawn_event_pump` before returning so fallback Turn 2 never observes Turn 1's
    /// late `Finish`; and once Turn 1 has settled (`settled_turn_gens` contains `1`), any
    /// duplicate stale `TurnResult(turn_gen = 1)` is swallowed without emitting `Finish`.
    #[tokio::test]
    async fn deliver_midturn_flushes_pending_turn_result_and_swallows_stale_turn_gen() {
        struct MidturnFlushBackend {
            tx: tokio::sync::broadcast::Sender<aionui_session::SessionEnvelope>,
            next_turn_gen: AtomicU64,
            active_turn: std::sync::atomic::AtomicBool,
            steer_rejected_notify: Arc<tokio::sync::Notify>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for MidturnFlushBackend {
            async fn dispatch(
                &self,
                cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                match cmd {
                    aionui_session::Command::Send { .. } => {
                        self.active_turn.store(true, Ordering::SeqCst);
                        let turn_gen = self.next_turn_gen.fetch_add(1, Ordering::SeqCst) + 1;
                        Ok(aionui_session::CommandReceipt {
                            accepted: true,
                            admission: aionui_session::Admission::Started,
                            turn_gen,
                        })
                    }
                    aionui_session::Command::Steer { .. } => {
                        self.steer_rejected_notify.notify_waiters();
                        Err(aionui_session::BackendError::Transport(
                            "no active turn to steer".into(),
                        ))
                    }
                    _ => Ok(aionui_session::CommandReceipt {
                        accepted: true,
                        admission: aionui_session::Admission::NoTurn,
                        turn_gen: self.next_turn_gen.load(Ordering::SeqCst),
                    }),
                }
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                use futures_util::StreamExt as _;
                let rx = self.tx.subscribe();
                futures_util::stream::unfold(rx, |mut rx| async move {
                    loop {
                        match rx.recv().await {
                            Ok(env) => return Some((env, rx)),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                })
                .boxed()
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities {
                    supports_midturn_delivery: true,
                    ..Default::default()
                }
            }
            async fn has_active_turn(&self) -> bool {
                self.active_turn.load(Ordering::SeqCst)
            }
        }

        let (tx, _) = tokio::sync::broadcast::channel(32);
        let steer_rejected_notify = Arc::new(tokio::sync::Notify::new());
        let backend_impl = Arc::new(MidturnFlushBackend {
            tx: tx.clone(),
            next_turn_gen: AtomicU64::new(0),
            active_turn: std::sync::atomic::AtomicBool::new(false),
            steer_rejected_notify: Arc::clone(&steer_rejected_notify),
        });
        let backend: Arc<dyn aionui_session::SessionBackend> = backend_impl.clone();
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Codex,
            "conv-midturn-flush".into(),
            "user-1".into(),
            "/w".into(),
            backend,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );
        let mut rx1 = task.subscribe();

        // Start Turn 1 (`turn_gen = 1`).
        task.send_message(SendMessageData {
            content: "turn 1".into(),
            msg_id: "m-1".into(),
            turn_id: Some("t-1".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("turn 1 send succeeds");
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-midturn-flush".into(),
            turn_gen: 1,
            event: SessionEvent::MessageDelta {
                item_id: "item-1".into(),
                text: "turn 1 output".into(),
            },
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx1.recv().await {
                if matches!(ev, AgentStreamEvent::Text(_)) {
                    break;
                }
            }
        })
        .await
        .expect("turn 1 Text arrives");
        assert_eq!(task.status(), Some(ConversationStatus::Running));

        // Backend wire turn ends right before `deliver_midturn`, while Turn 1's `TurnResult`
        // has not yet reached `spawn_event_pump`.
        backend_impl.active_turn.store(false, Ordering::SeqCst);
        let steer_notified = steer_rejected_notify.notified();
        tokio::pin!(steer_notified);
        steer_notified.as_mut().enable();

        let task_for_midturn = Arc::clone(&task);
        let midturn_handle = tokio::spawn(async move {
            task_for_midturn
                .deliver_midturn(SendMessageData {
                    content: "follow-up".into(),
                    msg_id: "m-2".into(),
                    turn_id: Some("t-2".into()),
                    files: vec![],
                    inject_skills: vec![],
                })
                .await
        });

        steer_notified.await;
        tokio::task::yield_now().await;
        assert!(
            !midturn_handle.is_finished(),
            "deliver_midturn must wait for pending TurnResult(turn_gen=1) to flush before returning"
        );

        // Now pump Turn 1's delayed `TurnResult(turn_gen=1)`.
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-midturn-flush".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });

        let midturn_err = tokio::time::timeout(std::time::Duration::from_secs(1), midturn_handle)
            .await
            .expect("deliver_midturn must wake as soon as TurnResult flushes")
            .expect("join midturn task")
            .expect_err("deliver_midturn must preserve backend rejection");
        assert!(
            format!("{midturn_err:?}").contains("no active turn to steer"),
            "unexpected error: {midturn_err:?}"
        );

        // Subscribe fallback Turn 2 IMMEDIATELY upon `deliver_midturn` returning: Turn 1's
        // Finish must ALREADY have flushed onto `runtime.tx` (neither buffered in rx2 nor in probe2).
        let (mut rx2, probe2) = task.subscribe_with_lag_probe();
        let probe2 = probe2.expect("probe2 present");
        assert!(
            matches!(rx2.try_recv(), Err(broadcast::error::TryRecvError::Empty)),
            "Turn 1 Finish must have flushed before Turn 2 subscribed"
        );
        assert!(probe2().is_none(), "Turn 2 lag probe baseline must exclude Turn 1");

        // Start fallback Turn 2 (`turn_gen = 2`, updating `min_active_turn_gen = 2`),
        // then inject a stale `TurnResult(turn_gen = 1)` followed by live Turn 2 text.
        task.send_message(SendMessageData {
            content: "fallback turn 2".into(),
            msg_id: "m-2-fallback".into(),
            turn_id: Some("t-2-fallback".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("turn 2 send succeeds");
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-midturn-flush".into(),
            turn_gen: 1,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 1,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-midturn-flush".into(),
            turn_gen: 2,
            event: SessionEvent::MessageDelta {
                item_id: "item-2".into(),
                text: "turn 2 alive".into(),
            },
        });

        let finishes_before_turn2_text = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let mut finishes = 0usize;
            while let Ok(ev) = rx2.recv().await {
                match ev {
                    AgentStreamEvent::Finish(_) | AgentStreamEvent::Error(_) => finishes += 1,
                    AgentStreamEvent::Text(t) if t.content == "turn 2 alive" => return finishes,
                    _ => {}
                }
            }
            panic!("rx2 closed before turn 2 Text");
        })
        .await
        .expect("turn 2 Text must arrive");
        assert_eq!(
            finishes_before_turn2_text, 0,
            "stale TurnResult(turn_gen=1) below min_active_turn_gen=2 must be swallowed"
        );
        assert_eq!(task.status(), Some(ConversationStatus::Running));

        // Real Turn 2 `TurnResult(turn_gen = 2)` settles Turn 2 cleanly.
        let _ = tx.send(aionui_session::SessionEnvelope {
            session_id: "conv-midturn-flush".into(),
            turn_gen: 2,
            event: SessionEvent::TurnResult {
                is_error: false,
                api_error_status: None,
                result_text: String::new(),
                epoch: 2,
                outcome: aionui_session::TurnOutcome::default(),
            },
        });
        let saw_turn2_finish = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Ok(ev) = rx2.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(saw_turn2_finish, "Turn 2 real TurnResult must emit Finish");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        task.kill_and_wait(None).await;
    }

    /// L2 R2 Patch Regression #1: Over a real `ClaudeSessionBackend` replaying the verified
    /// `claude_2.1.220_background_bash_turn.ndjsonl` frames (line 38 `message_delta(end_turn)`
    /// followed by deferred duplicate line 40 `result(end_turn)`), if a new `send_message`
    /// enters `dispatch(Command::Send)` after line 38 settled Turn 1 and BEFORE `Started`
    /// returns, `!backend.can_fold_send_into_active_turn()` prevents pre-arming
    /// `PendingNoTurnRearmGuard` so line 40's duplicate `result` is swallowed and NEVER leaks
    /// an old `Finish` onto Turn 2's subscriber!
    #[tokio::test]
    async fn claude_deferred_duplicate_result_during_inflight_send_does_not_leak_finish() {
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::AsyncWriteExt as _;

        struct GatedSecondPromptStdin {
            inner: tokio::io::DuplexStream,
            completed_newlines: usize,
            gate_second_write: Arc<std::sync::atomic::AtomicBool>,
            second_entered: Arc<tokio::sync::Notify>,
            second_release: Arc<tokio::sync::Notify>,
            release_fut: Option<Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
        }

        impl tokio::io::AsyncWrite for GatedSecondPromptStdin {
            fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
                if self.gate_second_write.load(Ordering::SeqCst) && self.completed_newlines >= 1 {
                    if self.release_fut.is_none() {
                        self.second_entered.notify_waiters();
                        let release = Arc::clone(&self.second_release);
                        self.release_fut = Some(Box::pin(async move {
                            release.notified().await;
                        }));
                    }
                    if let Some(fut) = self.release_fut.as_mut() {
                        if fut.as_mut().poll(cx).is_pending() {
                            return Poll::Pending;
                        }
                        self.release_fut = None;
                        self.gate_second_write.store(false, Ordering::SeqCst);
                    }
                }
                let res = Pin::new(&mut self.inner).poll_write(cx, buf);
                if let Poll::Ready(Ok(n)) = &res {
                    self.completed_newlines += buf[..*n].iter().filter(|&&b| b == b'\n').count();
                }
                res
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        struct ClaudeDuplexIo {
            stdio: tokio::sync::Mutex<Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)>>,
        }

        #[async_trait::async_trait]
        impl aionui_session::AgentIo for ClaudeDuplexIo {
            async fn take_stdio(&self) -> Option<(aionui_process::BoxedStdin, aionui_process::BoxedStdout)> {
                self.stdio.lock().await.take()
            }
            async fn wait_for_exit(&self) -> Option<aionui_session::ExitStatusLite> {
                std::future::pending().await
            }
            async fn terminate_checked(&self) -> Result<(), String> {
                Ok(())
            }
        }

        const FIXTURE: &str =
            include_str!("../../aionui-session/tests/fixtures/claude_2.1.220_background_bash_turn.ndjsonl");
        let lines: Vec<&str> = FIXTURE.lines().collect();
        assert!(
            lines[37].contains(r#""stop_reason":"end_turn""#),
            "line 38 must be message_delta(end_turn)"
        );
        assert!(
            lines[39].contains(r#""type":"result""#),
            "line 40 must be deferred result(end_turn)"
        );

        let (stdin_write, _stdin_read) = tokio::io::duplex(64 * 1024);
        let (mut stdout_write, stdout_read) = tokio::io::duplex(256 * 1024);
        let gate_second_write = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let second_entered = Arc::new(tokio::sync::Notify::new());
        let second_release = Arc::new(tokio::sync::Notify::new());
        let gated_stdin = GatedSecondPromptStdin {
            inner: stdin_write,
            completed_newlines: 0,
            gate_second_write: Arc::clone(&gate_second_write),
            second_entered: Arc::clone(&second_entered),
            second_release: Arc::clone(&second_release),
            release_fut: None,
        };
        let io = Box::new(ClaudeDuplexIo {
            stdio: tokio::sync::Mutex::new(Some((Box::new(gated_stdin), Box::new(stdout_read)))),
        });

        let claude_backend = Arc::new(aionui_session::ClaudeSessionBackend::build_with_io("claude-r2-reg1", io).await);
        assert!(
            !aionui_session::SessionBackend::can_fold_send_into_active_turn(claude_backend.as_ref()),
            "ClaudeSessionBackend must NOT opt into can_fold_send_into_active_turn"
        );
        let backend_dyn: Arc<dyn aionui_session::SessionBackend> = claude_backend;
        let task = SessionAgentTask::new_with_preload_and_origin(
            AgentType::Acp,
            "conv-claude-dup-result".into(),
            "user-1".into(),
            "/w".into(),
            backend_dyn,
            None,
            &aionui_api_types::AgentHandshake::default(),
            None,
            None,
            SessionAnchorOrigin::Fresh,
        );
        let mut rx1 = task.subscribe();

        // 1. Dispatch Turn 1 (`turn_gen = 1`) and stream fixture lines 1..=39 (settling Turn 1 via line 38).
        task.send_message(SendMessageData {
            content: "launch bg bash".into(),
            msg_id: "m-claude-1".into(),
            turn_id: Some("t-claude-1".into()),
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .expect("Turn 1 send succeeds");

        for line in &lines[..39] {
            stdout_write.write_all(line.as_bytes()).await.unwrap();
            stdout_write.write_all(b"\n").await.unwrap();
        }
        stdout_write.flush().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Ok(ev) = rx1.recv().await {
                if matches!(ev, AgentStreamEvent::Finish(_)) {
                    break;
                }
            }
        })
        .await
        .expect("Turn 1 must settle on line 38 message_delta(end_turn)");
        assert_eq!(task.status(), Some(ConversationStatus::Finished));

        // 2. Subscribe Turn 2 (`subscribe_for_turn_relay`) and start Turn 2 `send_message`, pausing
        //    deterministically inside `ClaudeSessionBackend::dispatch(Send)` BEFORE `Started` returns!
        let (mut rx2, min_gen2, _probe2) = task.subscribe_for_turn_relay();
        assert_eq!(min_gen2, 2);
        let entered_notified = second_entered.notified();
        tokio::pin!(entered_notified);
        entered_notified.as_mut().enable();

        let task_for_t2 = Arc::clone(&task);
        let send2_handle = tokio::spawn(async move {
            task_for_t2
                .send_message(SendMessageData {
                    content: "turn 2 question".into(),
                    msg_id: "m-claude-2".into(),
                    turn_id: Some("t-claude-2".into()),
                    files: vec![],
                    inject_skills: vec![],
                })
                .await
        });
        entered_notified.await;
        assert!(
            !send2_handle.is_finished(),
            "Turn 2 send_message must still be suspended before Started receipt"
        );

        // 3. Inject line 40 (`type: result, stop_reason: end_turn`) at `turn_gen = 1` right inside
        //    this pre-Started window!
        stdout_write.write_all(lines[39].as_bytes()).await.unwrap();
        stdout_write.write_all(b"\n").await.unwrap();
        stdout_write.flush().await.unwrap();
        // Give reader + pump scheduler turns while Turn 2 is still gated, then release Turn 2 and
        // stream Turn 2's real reply so FIFO ordering proves zero Finish preceded Turn 2's reply!
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        second_release.notify_waiters();
        send2_handle
            .await
            .expect("join Turn 2 send")
            .expect("Turn 2 send succeeds");

        let turn2_frames = [
            r#"{"type":"system","subtype":"init","session_id":"a8311996-f5bb-4032-8de1-398fb5e8132b"}"#,
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"model":"claude-fable-5","id":"msg_turn_2_real","type":"message","role":"assistant","content":[],"stop_reason":null,"stop_sequence":null,"stop_details":null,"usage":{"input_tokens":1,"output_tokens":1}}},"session_id":"a8311996-f5bb-4032-8de1-398fb5e8132b","parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"session_id":"a8311996-f5bb-4032-8de1-398fb5e8132b","parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"TURN_2_REAL_REPLY"}},"session_id":"a8311996-f5bb-4032-8de1-398fb5e8132b","parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_stop","index":0},"session_id":"a8311996-f5bb-4032-8de1-398fb5e8132b","parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null,"stop_details":null},"usage":{"input_tokens":1,"output_tokens":5}},"session_id":"a8311996-f5bb-4032-8de1-398fb5e8132b","parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"message_stop"},"session_id":"a8311996-f5bb-4032-8de1-398fb5e8132b","parent_tool_use_id":null}"#,
        ];
        for frame in turn2_frames {
            stdout_write.write_all(frame.as_bytes()).await.unwrap();
            stdout_write.write_all(b"\n").await.unwrap();
        }
        stdout_write.flush().await.unwrap();

        let (finishes_before_text, saw_turn2_finish) = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut finishes_before = 0usize;
            let mut saw_text = false;
            while let Ok(ev) = rx2.recv().await {
                match ev {
                    AgentStreamEvent::Text(t) if t.content.contains("TURN_2_REAL_REPLY") => {
                        saw_text = true;
                    }
                    AgentStreamEvent::Finish(f) => {
                        if !saw_text {
                            finishes_before += 1;
                        } else {
                            assert_eq!(f.runtime_stream_gen, 2);
                            return (finishes_before, true);
                        }
                    }
                    _ => {}
                }
            }
            (finishes_before, false)
        })
        .await
        .expect("Turn 2 text and Finish must arrive");

        assert_eq!(
            finishes_before_text, 0,
            "Regression #1: Claude line 40 duplicate result during in-flight Send must NOT emit Finish before Turn 2 reply"
        );
        assert!(saw_turn2_finish, "Turn 2 real end_turn must settle Turn 2");
        task.kill_and_wait(None).await;
    }

    #[test]
    fn translate_context_compacted_is_internal_and_non_visible_output() {
        let translated = translate_event(
            SessionEvent::ContextCompacted {
                trigger: Some("auto".into()),
                pre_tokens: Some(150_000),
                post_tokens: Some(18_000),
            },
            "conv-compact-1",
            false,
        );
        assert_eq!(translated.len(), 1);
        match &translated[0] {
            AgentStreamEvent::ContextCompacted(data) => {
                assert_eq!(data.trigger.as_deref(), Some("auto"));
                assert_eq!(data.pre_tokens, Some(150_000));
                assert_eq!(data.post_tokens, Some(18_000));
            }
            other => panic!("expected AgentStreamEvent::ContextCompacted, got {other:?}"),
        }
        assert!(
            !event_is_user_visible_output(&translated[0]),
            "ContextCompacted must not count as user-visible reply output"
        );
    }
}

#[cfg(test)]
#[path = "session_agent/context_reset_tests.rs"]
mod context_reset_tests;
