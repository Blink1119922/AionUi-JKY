use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use aionui_ai_agent::AntigravityTransport;
use aionui_ai_agent::handoff_guard::{HandoffPathScope, HandoffTurnResult, VerifiedHandoffFile, verify_handoff_file};
use aionui_api_types::{
    ContextBindingState, ContextHandoffRetryRequest, ContextHandoffSkipRequest, ContextHandoffState,
    ContextResetDiagnostic as Diagnostic, ContextResetReceipt, ContextResetRequest, TeamContextResetResponse,
    TeamContextResetRuntimeStatus as RuntimeStatus, TeamContextResetStatus,
};
use aionui_db::pin_acp_handoff_anchor;

use super::auto_context_reset::ExpectedModuleLock;
use super::*;
use crate::mailbox::{Mailbox, is_wakeable_message};
use crate::provisioning::{TeamResetAnchorRequest, TeamResetWarmup};
use crate::session::attach_member_runtime_after_kill;
use crate::team_run::target_role_for;
use crate::tool_executor::TeamToolContext;

const RESET_TOOL: &str = "team_clear_agent_context";
pub(crate) const RETRY_HANDOFF_TOOL: &str = "team_retry_agent_handoff";
const FILE_CHANGED: &str = "The handoff file changed or became unavailable.";
const ATTACH_FAILED: &str = "Could not attach the new context.";
const BIND_FAILED: &str = "The handoff turn did not bind the new session.";

#[derive(Default)]
pub(super) struct TeamContextResets(DashMap<(String, String), Arc<SlotReset>>);

#[derive(Default)]
struct SlotReset {
    idle_check: Arc<tokio::sync::Mutex<()>>,
    operation: tokio::sync::Mutex<()>,
    history: Mutex<ResetHistory>,
}

#[derive(Default)]
struct ResetHistory {
    current: Option<ResetRecord>,
    keys: HashMap<String, (String, ResetAction)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResetAction {
    Reset,
    Retry,
    Skip,
}

#[derive(Clone)]
struct ResetRecord {
    outcome: TeamContextResetResponse,
    session_generation: String,
}

impl ResetRecord {
    fn handoff_is_current(&self, session: Option<&TeamSession>, slot_id: &str) -> bool {
        let state = &self.outcome.state;
        !matches!(
            state.handoff_state,
            ContextHandoffState::Dispatched
                | ContextHandoffState::PendingProbeConfirmation
                | ContextHandoffState::FailedAwaitingRetry
        ) || session.is_some_and(|session| {
            self.session_generation == session.generation()
                && session
                    .work_coordinator()
                    .context_reset_gate(slot_id)
                    .is_some_and(|gate| gate.request_id == state.request_id)
        })
    }
}

enum HandoffRecovery {
    Retry(ContextHandoffRetryRequest),
    Skip(ContextHandoffSkipRequest),
}

impl HandoffRecovery {
    fn action(&self) -> ResetAction {
        match self {
            Self::Retry(_) => ResetAction::Retry,
            Self::Skip(_) => ResetAction::Skip,
        }
    }

    fn key(&self) -> Result<Option<&str>, TeamError> {
        context_key(match self {
            Self::Retry(request) => request.idempotency_key.as_deref(),
            Self::Skip(request) => request.idempotency_key.as_deref(),
        })
    }
}

impl SlotReset {
    fn history(&self) -> std::sync::MutexGuard<'_, ResetHistory> {
        self.history.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn current(&self) -> Option<ResetRecord> {
        self.history().current.clone()
    }

    fn edit_receipt(
        &self,
        request_id: &str,
        edit: impl FnOnce(&mut TeamContextResetResponse),
    ) -> Result<TeamContextResetResponse, TeamError> {
        let mut history = self.history();
        let outcome = &mut history
            .current
            .as_mut()
            .ok_or(TeamError::ContextResetInterrupted)?
            .outcome;
        if outcome.state.request_id != request_id {
            return Err(TeamError::ContextResetInterrupted);
        }
        let before = outcome.clone();
        edit(outcome);
        if *outcome != before {
            outcome.state.state_version = before.state.state_version.saturating_add(1);
        }
        Ok(outcome.clone())
    }
}

pub(super) struct ResetTarget {
    team: Team,
    pub(super) agent: TeamAgent,
    user_id: String,
    caller: Option<TeamToolContext>,
    automatic: Option<AutomaticReset>,
    idle: Option<super::leader_idle::IdleDecision>,
}

struct AutomaticReset {
    expected_lock: ExpectedModuleLock,
    session_generation: String,
    handoff: Option<Arc<VerifiedHandoffFile>>,
}

impl ResetTarget {
    pub(super) fn for_member(user_id: &str, team: &Team, agent: &TeamAgent) -> Self {
        Self {
            user_id: user_id.into(),
            team: team.clone(),
            agent: agent.clone(),
            caller: None,
            automatic: None,
            idle: None,
        }
    }
    fn gate(&self, request_id: &str, handoff: Option<Arc<VerifiedHandoffFile>>) -> ContextResetGate {
        ContextResetGate {
            request_id: request_id.to_owned(),
            resume_paused: self.automatic.is_none() && self.idle.is_none(),
            _anchor_pin: handoff
                .as_ref()
                .map(|_| pin_acp_handoff_anchor(&self.agent.conversation_id, request_id)),
            handoff,
        }
    }

    fn unavailable(&self, availability: TeamContextResetAvailability) -> TeamError {
        TeamError::ContextResetUnavailable {
            team_id: self.team.id.clone(),
            slot_id: self.agent.slot_id.clone(),
            conversation_id: self.agent.conversation_id.clone(),
            availability,
        }
    }

    fn busy(&self) -> TeamError {
        TeamError::MemberBusy {
            team_id: self.team.id.clone(),
            slot_id: self.agent.slot_id.clone(),
            conversation_id: self.agent.conversation_id.clone(),
        }
    }

    fn unsupported(&self) -> TeamError {
        TeamError::MemberUnsupported {
            team_id: self.team.id.clone(),
            slot_id: self.agent.slot_id.clone(),
            conversation_id: self.agent.conversation_id.clone(),
            backend: self.agent.backend.clone(),
        }
    }

    fn rejection(&self, rejection: RuntimeRestartRejection) -> TeamError {
        match rejection {
            RuntimeRestartRejection::Busy => self.busy(),
            RuntimeRestartRejection::Removing => self.unavailable(TeamContextResetAvailability::Removing),
            RuntimeRestartRejection::SessionStopped => self.unavailable(TeamContextResetAvailability::SessionStopped),
        }
    }
}

pub(super) fn is_leader_context_reset_whitelisted_backend(agent: &TeamAgent) -> bool {
    agent.role == TeammateRole::Lead
        && agent
            .conversation_type
            .as_deref()
            .is_none_or(|kind| !kind.eq_ignore_ascii_case("aionrs"))
        && matches!(
            agent.backend.trim().to_ascii_lowercase().as_str(),
            "antigravity" | "codex" | "claude"
        )
}

impl TeamSessionService {
    pub(crate) async fn current_backend_session_anchor(&self, user_id: &str, conversation_id: &str) -> Option<String> {
        self.conversation_port
            .context_reset_anchor(user_id, conversation_id)
            .await
            .ok()
            .and_then(|(_, session_id)| session_id.filter(|id| !id.trim().is_empty()))
    }

    pub async fn reset_agent_context(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        request: ContextResetRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        self.reset_context(user_id, team_id, slot_id, request, false, None)
            .await
    }

    pub async fn reset_leader_context(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        request: ContextResetRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        self.reset_context(user_id, team_id, slot_id, request, true, None).await
    }

    pub(crate) async fn reset_agent_context_from_tool(
        &self,
        caller: &TeamToolContext,
        slot_id: &str,
        request: ContextResetRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        self.reset_context(
            &caller.seat.user_id,
            &caller.seat.team_id,
            slot_id,
            request,
            false,
            Some(caller),
        )
        .await
    }

    async fn reset_context(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        request: ContextResetRequest,
        leader: bool,
        caller: Option<&TeamToolContext>,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let target = self.reset_target(user_id, team_id, slot_id, caller).await?;
        crate::mcp::tools::authorize_tool_target(
            caller,
            aionui_api_types::TeamToolName::TeamClearAgentContext,
            &target.agent,
        )?;
        if leader {
            if !is_leader_context_reset_whitelisted_backend(&target.agent)
                || !self
                    .conversation_port
                    .supports_acp_context_reset(user_id, &target.agent.conversation_id)
                    .await?
            {
                return Err(target.unsupported());
            }
        } else if target.agent.role == TeammateRole::Lead {
            return Err(TeamError::ContextResetLeaderNotTargetable {
                team_id: target.team.id,
                slot_id: target.agent.slot_id,
                conversation_id: target.agent.conversation_id,
            });
        }
        self.spawn_context_reset(target, request).await
    }

    pub(super) async fn reset_automatic_context(
        &self,
        mut target: ResetTarget,
        session: &TeamSession,
        expected_lock: ExpectedModuleLock,
        request: ContextResetRequest,
        handoff: Option<Arc<VerifiedHandoffFile>>,
    ) -> Result<TeamContextResetResponse, TeamError> {
        if !expected_lock.is_current(target.agent.role, target.agent.deputy, &target.agent.context_governance) {
            return Err(TeamError::ContextResetInterrupted);
        }
        target.automatic = Some(AutomaticReset {
            expected_lock,
            session_generation: session.generation().to_owned(),
            handoff,
        });
        self.spawn_context_reset(target, request).await
    }

    pub(super) async fn reset_idle_leader(
        &self,
        user: &str,
        team: &Team,
        leader: &TeamAgent,
        decision: super::leader_idle::IdleDecision,
    ) -> Result<(), TeamError> {
        let mut target = ResetTarget::for_member(user, team, leader);
        target.idle = Some(decision);
        self.spawn_context_reset(target, ContextResetRequest::default()).await?;
        Ok(())
    }

    async fn verify_idle_reset(
        &self,
        target: &ResetTarget,
        session: Option<&TeamSession>,
        gate: Option<&str>,
    ) -> Result<(), TeamError> {
        let Some(decision) = target.idle else { return Ok(()) };
        let current = self.load_owned_team(&target.user_id, &target.team.id).await?;
        let same_lead = current.agents.iter().any(|agent| {
            agent.slot_id == target.agent.slot_id
                && agent.conversation_id == target.agent.conversation_id
                && agent.context_governance.context_reset_epoch == target.agent.context_governance.context_reset_epoch
                && is_leader_context_reset_whitelisted_backend(agent)
        });
        if !same_lead
            || !current.agents.iter().map(|a| &a.conversation_id).eq(target
                .team
                .agents
                .iter()
                .map(|a| &a.conversation_id))
            || self
                .idle_eligibility(&target.user_id, &current, session, decision.receipt.reset_at_ms, gate)
                .await?
                != Some(decision)
        {
            return Err(target.busy());
        }
        Ok(())
    }

    async fn spawn_context_reset(
        &self,
        target: ResetTarget,
        request: ContextResetRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let service = self.self_ref.upgrade().ok_or(TeamError::ContextResetInterrupted)?;
        // The client can disconnect after the conditional clear. Keep the
        // owner of the lease alive through runtime install and handoff.
        tokio::spawn(service.drive_context_reset(target, request))
            .await
            .map_err(|_| TeamError::ContextResetInterrupted)?
    }

    pub(super) async fn recover_committed_automatic_reset(
        &self,
        target: &ResetTarget,
        session: &TeamSession,
        expected_lock: &ExpectedModuleLock,
        key: &str,
    ) -> Result<bool, TeamError> {
        let slot = self.reset_slot(target);
        let _operation = slot.operation.try_lock().map_err(|_| TeamError::ContextResetInFlight)?;
        if self.capture_published_session(session).is_none() {
            return Err(TeamError::ContextResetInterrupted);
        }
        let (control, _) = self
            .conversation_port
            .context_reset_anchor(&target.user_id, &target.agent.conversation_id)
            .await?;
        if control.idempotency_scope.as_deref() != Some("team")
            || control.idempotency_key.as_deref() != Some(key)
            || control.active_reset_request_id.as_deref() != Some(key)
        {
            return Ok(false);
        }

        let deferred = self
            .unlock_committed_automatic_reset(&target.user_id, &target.team.id, &target.agent.slot_id, expected_lock)
            .await?;
        self.dispatch_deferred_task_wakes(
            &target.user_id,
            &target.team.id,
            &target.agent.slot_id,
            Some(session),
            &deferred,
        )
        .await;
        Ok(true)
    }

    pub(super) fn automatic_handoff_receipt(
        &self,
        session: &TeamSession,
        slot_id: &str,
        key: &str,
    ) -> Option<aionui_api_types::ContextResetReceipt> {
        let record = self
            .context_resets
            .0
            .get(&(session.team_id().to_owned(), slot_id.to_owned()))?
            .current()?;
        let state = &record.outcome.state;
        (state.request_id == key
            && (state.handoff_state != ContextHandoffState::PendingProbeConfirmation
                || record.handoff_is_current(Some(session), slot_id)))
        .then_some(record.outcome.state)
    }

    async fn unlock_after_committed_reset(&self, target: &ResetTarget, bump_epoch: bool) -> Vec<String> {
        if let Some(automatic) = &target.automatic {
            return match self
                .unlock_committed_automatic_reset(
                    &target.user_id,
                    &target.team.id,
                    &target.agent.slot_id,
                    &automatic.expected_lock,
                )
                .await
            {
                Ok(deferred) => deferred,
                Err(error) => {
                    warn!(
                        team_id = %target.team.id,
                        slot_id = %target.agent.slot_id,
                        error_kind = ?std::mem::discriminant(&error),
                        "could not finish automatic context reset governance after anchor commit"
                    );
                    Vec::new()
                }
            };
        }
        self.unlock_agent_after_context_reset(&target.user_id, &target.team.id, &target.agent.slot_id, bump_epoch)
            .await
    }

    fn drive_context_reset(
        self: Arc<Self>,
        target: ResetTarget,
        request: ContextResetRequest,
    ) -> Pin<Box<dyn Future<Output = Result<TeamContextResetResponse, TeamError>> + Send>> {
        Box::pin(async move { self.perform_context_reset(&target, request).await })
    }

    pub(super) async fn reset_target(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        caller: Option<&TeamToolContext>,
    ) -> Result<ResetTarget, TeamError> {
        let team = self.load_owned_team(user_id, team_id).await?;
        let agent = team
            .agents
            .iter()
            .find(|agent| agent.slot_id == slot_id)
            .cloned()
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        Ok(ResetTarget {
            team,
            agent,
            user_id: user_id.to_owned(),
            caller: caller.cloned(),
            automatic: None,
            idle: None,
        })
    }

    // A concurrent wake must not pass a sweep that has already started
    // draining the leader. No work-coordinator or membership lock is held here.
    pub(super) async fn serialize_idle_check(&self, team: &str, slot: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .context_resets
            .0
            .entry((team.to_owned(), slot.to_owned()))
            .or_default()
            .idle_check
            .clone();
        lock.lock_owned().await
    }

    fn reset_slot(&self, target: &ResetTarget) -> Arc<SlotReset> {
        self.context_resets
            .0
            .entry((target.team.id.clone(), target.agent.slot_id.clone()))
            .or_default()
            .clone()
    }

    async fn perform_context_reset(
        &self,
        target: &ResetTarget,
        request: ContextResetRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let ResetTarget {
            team,
            agent,
            user_id,
            caller,
            ..
        } = target;
        let slot_id = &agent.slot_id;
        let conversation_id = &agent.conversation_id;
        let key = context_key(request.idempotency_key.as_deref())?;
        let slot = self.reset_slot(target);
        let _operation = slot.operation.try_lock().map_err(|_| TeamError::ContextResetInFlight)?;
        let mut session = self.published_session(&team.id).ok();
        if let Some(automatic) = &target.automatic
            && session
                .as_ref()
                .is_none_or(|session| session.generation() != automatic.session_generation)
        {
            return Err(TeamError::ContextResetInterrupted);
        }
        let _caller_commit = if let Some(caller) = caller {
            let session = session
                .as_ref()
                .ok_or_else(|| target.unavailable(TeamContextResetAvailability::SessionStopped))?;
            let commit = caller
                .seats
                .begin_commit(&caller.seat)
                .await
                .ok_or(TeamError::SeatCredentialRevoked)?;
            session.verify_tool_caller(Some(caller), RESET_TOOL).await?;
            Some(commit)
        } else {
            None
        };

        let (control, backend_id) = self
            .conversation_port
            .context_reset_anchor(user_id, conversation_id)
            .await
            .map_err(|error| match error {
                TeamError::ContextResetRejected(Diagnostic::UnsupportedAgentType) => target.unsupported(),
                error => error,
            })?;
        if target.idle.is_some() && backend_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
            return Err(TeamError::ContextResetInterrupted);
        }
        let same_key = key.is_some_and(|key| {
            control.idempotency_scope.as_deref() == Some("team") && control.idempotency_key.as_deref() == Some(key)
        });
        if same_key && target.automatic.is_some() {
            // The automatic settle path reconciles committed keys before file
            // preflight. A racing reuse must leave that same anchor untouched.
            return Err(TeamError::ContextResetInterrupted);
        }
        let request_id = if same_key {
            control
                .active_reset_request_id
                .clone()
                .ok_or(TeamError::ContextResetInterrupted)?
        } else {
            key.map_or_else(generate_id, str::to_owned)
        };
        let prior = slot.current();
        if !same_key && key.is_some_and(|key| slot.history().keys.contains_key(key)) {
            return Err(target.busy());
        }
        if same_key && backend_id.is_some() {
            let live_status = match session.as_ref().map(|s| s.member_runtimes().snapshot(slot_id)) {
                Some(MemberRuntimeSnapshot::Ready) => RuntimeStatus::Ready,
                Some(MemberRuntimeSnapshot::Absent) | None => RuntimeStatus::Dormant,
                _ => RuntimeStatus::Failed,
            };
            if let Some(record) = &prior
                && record.outcome.state.request_id == request_id
                && record.handoff_is_current(session.as_deref(), slot_id)
            {
                return slot.edit_receipt(&request_id, |outcome| {
                    record_binding(outcome, backend_id);
                    if outcome.runtime_status == RuntimeStatus::Dormant && live_status == RuntimeStatus::Ready {
                        outcome.runtime_status = RuntimeStatus::Ready;
                    }
                });
            }
            let preparation = self
                .conversation_port
                .prepare_context_reset(user_id, conversation_id)
                .await
                .map_err(|_| TeamError::ContextResetInterrupted)?;
            let mut outcome = new_receipt(&request_id, &preparation.boot_generation.to_string(), None, 0);
            outcome.runtime_status = live_status;
            record_binding(&mut outcome, backend_id);
            return Ok(outcome);
        }
        let prior_gate = session
            .as_ref()
            .and_then(|session| session.work_coordinator().context_reset_gate(slot_id));
        if prior_gate.as_ref().is_some_and(|gate| gate.request_id != request_id) {
            return Err(target.busy());
        }
        let runtime_snapshot = if let Some(session) = &session {
            Some(check_reset_runtime(target, session).map_err(|error| after_clear_error(same_key, error))?)
        } else {
            None
        };
        let prep = self
            .conversation_port
            .prepare_context_reset(user_id, conversation_id)
            .await
            .map_err(|error| after_clear_error(same_key, error))?;
        let role_prompt = self
            .reset_role_prompt(team, agent, user_id)
            .await
            .map_err(|error| after_clear_error(same_key, error))?;
        let file = if same_key {
            let file = prior_gate.as_ref().and_then(|gate| gate.handoff.clone());
            if let Some(file) = &file {
                self.verify_retained_handoff_scope(target, file).await?;
                if !file.is_unchanged() {
                    slot.edit_receipt(&request_id, |outcome| {
                        set_handoff(outcome, ContextHandoffState::FailedAwaitingRetry, Some(FILE_CHANGED));
                    })?;
                    return Err(TeamError::ContextResetInterrupted);
                }
            }
            if file.is_none()
                && request
                    .handoff_path
                    .as_deref()
                    .is_some_and(|path| !path.trim().is_empty())
            {
                // The prior file selection was lost when the session stopped.
                // This request cannot establish a different file for a cleared anchor.
                return Err(TeamError::ContextResetInterrupted);
            }
            file
        } else if let Some(automatic) = &target.automatic {
            automatic.handoff.clone()
        } else {
            self.verify_reset_handoff(target, request.handoff_path.as_deref())
                .await?
        };
        let resuming_failed_attach = same_key
            && (prior_gate.is_some()
                || prior.as_ref().is_some_and(|record| {
                    record.outcome.state.request_id == request_id && record.outcome.state.failure_reason.is_some()
                }));
        let is_unmounted_runtime = match (&session, &runtime_snapshot) {
            (None, _) => true,
            (Some(_), Some(MemberRuntimeSnapshot::Absent | MemberRuntimeSnapshot::Failed { .. })) => {
                self.task_manager.get_task(conversation_id).is_none()
            }
            _ => false,
        };
        if file.is_none() && !resuming_failed_attach && (is_unmounted_runtime || target.idle.is_some()) {
            return self
                .perform_silent_dormant_context_reset(
                    target,
                    &slot,
                    session.as_ref(),
                    same_key,
                    &request_id,
                    &control,
                    backend_id,
                    &prep,
                    &role_prompt,
                )
                .await;
        }
        let gate = target.gate(&request_id, file.clone());
        if session.is_none() {
            self.ensure_session_inner_with_reset(&team.id, Some(user_id), Some((agent, &gate)))
                .await
                .map_err(|error| after_clear_error(same_key, error))?;
            session = self.published_session(&team.id).ok();
        }
        let session = session.ok_or(TeamError::ContextResetInterrupted)?;
        let initial_gate = session.work_coordinator().context_reset_gate(slot_id).is_some();
        let (lease, previous_runtime) = match Self::reserve_context_runtime(target, &session, &gate, initial_gate) {
            Ok(value) => value,
            Err(error) => {
                if !same_key {
                    session.release_context_reset(slot_id, &request_id);
                }
                return Err(after_clear_error(same_key, error));
            }
        };
        let mut killed = false;
        let clear = async {
            let unread = session.mailbox().peek_unread(&team.id, slot_id).await?;
            let has_deputy = session.scheduler().has_deputy().await;
            let unread_ids = unread
                .into_iter()
                .filter(|message| is_wakeable_message(message, slot_id, has_deputy))
                .map(|row| row.id)
                .collect::<Vec<_>>();
            let membership = self.add_agent_locks.entry(team.id.clone()).or_default().clone();
            {
                let _membership = membership.lock().await;
                self.verify_reset_role_prompt(target, &role_prompt).await?;
            }
            self.conversation_port
                .verify_context_reset_rules(user_id, conversation_id, &prep.rules_sha256)
                .await?;
            session.verify_tool_caller(caller.as_ref(), RESET_TOOL).await?;
            if !session.member_runtimes().owns_attach(&lease) {
                return Err(target.unavailable(TeamContextResetAvailability::Removing));
            }
            self.task_manager
                .kill_and_wait_checked(conversation_id, Some(AgentKillReason::TeamContextReset))
                .await
                .map_err(|_| target.busy())?;
            killed = true;
            // Finish writes already admitted by the old seat before changing its
            // anchor. Those writes can need the membership lock to complete.
            session.seats().revoke_and_fence(slot_id).await;
            let _membership = membership.lock().await;
            session.verify_tool_caller(caller.as_ref(), RESET_TOOL).await?;
            if !session.member_runtimes().owns_attach(&lease) {
                return Err(target.unavailable(TeamContextResetAvailability::SessionStopped));
            }
            self.verify_reset_role_prompt(target, &role_prompt).await?;
            let expected = control.ticket(backend_id);
            let ticket = self
                .conversation_port
                .commit_context_reset(
                    user_id,
                    conversation_id,
                    TeamResetAnchorRequest {
                        idle: None,
                        request_id: &request_id,
                        idempotency_key: Some(&request_id),
                        expected: &expected,
                        preparation: &prep,
                    },
                )
                .await?;
            Ok((ticket, unread_ids))
        }
        .await;
        let (ticket, unread_ids) = match clear {
            Ok(value) => value,
            Err(error) => {
                if killed && !same_key {
                    self.attach_context_runtime(target, &session, lease, None).await;
                } else {
                    session.member_runtimes().restore_restart(&lease, previous_runtime);
                }
                if !same_key {
                    session.release_context_reset(slot_id, &request_id);
                }
                return Err(after_clear_error(same_key, error));
            }
        };

        let (preserved_unread, role) = (unread_ids.len() as u64, target_role_for(agent.role));
        session
            .work_coordinator()
            .seed_context_reset_mailbox(slot_id, &request_id, role, &unread_ids);
        {
            let mut history = slot.history();
            if !same_key
                || history
                    .current
                    .as_ref()
                    .is_none_or(|record| record.outcome.state.request_id != request_id)
            {
                let mut outcome = new_receipt(
                    &request_id,
                    &prep.boot_generation.to_string(),
                    file.as_deref(),
                    preserved_unread,
                );
                if let Some(previous) = &history.current
                    && previous.outcome.state.boot_generation == outcome.state.boot_generation
                {
                    outcome.state.state_version = previous.outcome.state.state_version.saturating_add(1);
                }
                history.current = Some(ResetRecord {
                    outcome,
                    session_generation: session.generation().to_owned(),
                });
            } else if let Some(record) = &mut history.current {
                record.session_generation = session.generation().to_owned();
            }
            history
                .keys
                .insert(request_id.clone(), (request_id.clone(), ResetAction::Reset));
        }
        info!(team_id = %team.id, %slot_id, %conversation_id, %request_id, preserved_unread, "team context anchor cleared");
        self.broadcast_context_usage_reset(user_id, conversation_id);
        // Unlock module-completion lock immediately once the old context anchor
        // has been cleared (even if hot runtime attach subsequently fails).
        let deferred_wake_task_ids = self.unlock_after_committed_reset(target, !same_key).await;
        self.broadcast_agent_runtime_status(user_id, &team.id, agent, TeamAgentRuntimeStatus::Pending, None);
        let ready = self
            .attach_context_runtime(
                target,
                &session,
                lease,
                Some(TeamResetWarmup {
                    ticket: &ticket,
                    rules_sha256: &prep.rules_sha256,
                }),
            )
            .await;
        let bound = self.bound_for_ticket(target, &ticket).await;
        let needs_prewarm_binding = prep.transport == Some(AntigravityTransport::AgyAcp);
        let ready = ready && (!needs_prewarm_binding || bound.is_some());
        let mut outcome = slot.edit_receipt(&request_id, |outcome| {
            record_binding(outcome, bound);
            outcome.runtime_status = if ready {
                RuntimeStatus::Ready
            } else {
                RuntimeStatus::Failed
            };
            if !ready {
                set_handoff(
                    outcome,
                    if file.is_some() {
                        ContextHandoffState::FailedAwaitingRetry
                    } else {
                        ContextHandoffState::None
                    },
                    Some(ATTACH_FAILED),
                );
            }
        })?;
        if ready {
            if let Some(file) = file {
                outcome = self
                    .dispatch_team_handoff(target, &session, &slot, &ticket, &file, &role_prompt)
                    .await?;
            } else {
                slot.edit_receipt(&request_id, |outcome| {
                    set_handoff(outcome, ContextHandoffState::None, None)
                })?;
                self.update_preserved_unread(target, &session, &slot, &request_id).await;
                session.complete_context_reset(slot_id, &request_id);
            }
        } else if outcome.state.new_backend_session_id.is_none() {
            self.revoke_unbound_attempt(target, &ticket).await;
        }
        if !deferred_wake_task_ids.is_empty() {
            self.dispatch_deferred_task_wakes(user_id, &team.id, slot_id, Some(&session), &deferred_wake_task_ids)
                .await;
        }
        if let Err(error) = session
            .project_context_reset_notice(slot_id, outcome.runtime_status)
            .await
        {
            warn!(team_id = %team.id, %slot_id, %request_id, %error, "could not project context reset notice");
        }
        if key.is_some() && outcome.state.new_backend_session_id.is_none() && outcome.state.failure_reason.is_some() {
            // The client must keep the reset key until the cleared anchor is
            // usable. The slot snapshot still carries the failure reason.
            return Err(TeamError::ContextResetInterrupted);
        }
        slot.current()
            .map(|record| record.outcome)
            .ok_or(TeamError::ContextResetInterrupted)
    }

    #[allow(clippy::too_many_arguments)]
    async fn perform_silent_dormant_context_reset(
        &self,
        target: &ResetTarget,
        slot: &SlotReset,
        session: Option<&Arc<TeamSession>>,
        same_key: bool,
        request_id: &str,
        control: &aionui_db::AcpAnchorControl,
        backend_id: Option<String>,
        prep: &crate::provisioning::TeamResetPreparation,
        role_prompt: &str,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let ResetTarget {
            team,
            agent,
            user_id,
            caller,
            ..
        } = target;
        let slot_id = &agent.slot_id;
        let conversation_id = &agent.conversation_id;

        if same_key {
            let preserved_unread = self
                .peek_preserved_unread_count(target, session.map(Arc::as_ref))
                .await
                .unwrap_or(0);
            if let Some(record) = slot.current()
                && record.outcome.state.request_id == request_id
            {
                return slot.edit_receipt(request_id, |outcome| {
                    outcome.runtime_status = RuntimeStatus::Dormant;
                    outcome.state.preserved_unread_count = preserved_unread;
                });
            }
            let outcome = self.record_dormant_reset_receipt(
                slot,
                request_id,
                &prep.boot_generation.to_string(),
                preserved_unread,
                session.map_or("", |session| session.generation()),
            );
            return Ok(outcome);
        }

        // Cron runs through ConversationService, outside the team's queues.
        // Hold the same turn exclusions as a regular context reset until commit.
        let mut reservations = Vec::new();
        if target.idle.is_some() {
            for member in &team.agents {
                reservations.push(
                    self.conversation_port
                        .reserve_idle_conversation(&member.conversation_id, request_id)?,
                );
            }
        }
        let preserved_unread = if let Some(session) = session {
            let gate = target.gate(request_id, None);
            let (lease, previous_runtime) = match Self::reserve_context_runtime(target, session, &gate, false) {
                Ok(value) => value,
                Err(error) => {
                    session.release_context_reset(slot_id, request_id);
                    return Err(error);
                }
            };
            let clear = async {
                let unread_count = self.peek_preserved_unread_count(target, Some(session.as_ref())).await?;
                let membership = self.add_agent_locks.entry(team.id.clone()).or_default().clone();
                {
                    let _membership = membership.lock().await;
                    self.verify_reset_role_prompt(target, role_prompt).await?;
                    self.verify_idle_reset(target, Some(session), Some(request_id)).await?;
                }
                self.conversation_port
                    .verify_context_reset_rules(user_id, conversation_id, &prep.rules_sha256)
                    .await?;
                session.verify_tool_caller(caller.as_ref(), RESET_TOOL).await?;
                if !session.member_runtimes().owns_attach(&lease) {
                    return Err(target.unavailable(TeamContextResetAvailability::Removing));
                }
                if self.task_manager.get_task(conversation_id).is_some() {
                    self.task_manager
                        .kill_and_wait_checked(conversation_id, Some(AgentKillReason::TeamContextReset))
                        .await
                        .map_err(|_| target.busy())?;
                }
                session.seats().revoke_and_fence(slot_id).await;
                let _membership = membership.lock().await;
                session.verify_tool_caller(caller.as_ref(), RESET_TOOL).await?;
                if !session.member_runtimes().owns_attach(&lease) {
                    return Err(target.unavailable(TeamContextResetAvailability::SessionStopped));
                }
                self.verify_reset_role_prompt(target, role_prompt).await?;
                self.commit_dormant_reset(
                    target,
                    Some(session.as_ref()),
                    request_id,
                    &control.ticket(backend_id),
                    prep,
                )
                .await?;
                Ok::<u64, TeamError>(unread_count)
            }
            .await;
            // A failed DB commit preserves the anchor, but cannot restore a killed
            // runtime. Both paths must retire its event loop before releasing the
            // gate, or a mailbox wake will mistake Absent for Ready.
            let lost_runtime = target.idle.is_some()
                && matches!(previous_runtime, MemberRuntimeSnapshot::Ready)
                && self.task_manager.get_task(conversation_id).is_none();
            if !lost_runtime && let Err(error) = clear {
                session.member_runtimes().restore_restart(&lease, previous_runtime);
                session.release_context_reset(slot_id, request_id);
                return Err(error);
            }
            session.event_loops().remove(slot_id);
            let _ = session.scheduler().require_role_prompt(slot_id).await;
            if matches!(
                previous_runtime,
                MemberRuntimeSnapshot::Failed { .. } | MemberRuntimeSnapshot::Ready
            ) {
                let _ = session
                    .scheduler()
                    .set_status(slot_id, crate::types::TeammateStatus::Idle)
                    .await;
                let _ = session
                    .work_coordinator()
                    .set_runtime_constraint(slot_id, RuntimeConstraint::Starting { operation_id: 0 });
            }
            session.member_runtimes().commit_dormant(&lease);
            if clear.is_ok() {
                session.complete_context_reset(slot_id, request_id);
            } else {
                session.release_context_reset(slot_id, request_id);
            }
            self.broadcast_agent_runtime_status(user_id, &team.id, agent, TeamAgentRuntimeStatus::Dormant, None);
            clear?
        } else {
            let unread_count = self.peek_preserved_unread_count(target, None).await?;
            let membership = self.add_agent_locks.entry(team.id.clone()).or_default().clone();
            let _membership = membership.lock().await;
            if self.published_session(&team.id).is_ok() {
                return Err(target.busy());
            }
            self.verify_reset_role_prompt(target, role_prompt).await?;
            self.verify_idle_reset(target, None, None).await?;
            self.conversation_port
                .verify_context_reset_rules(user_id, conversation_id, &prep.rules_sha256)
                .await?;
            if self.task_manager.get_task(conversation_id).is_some() {
                self.task_manager
                    .kill_and_wait_checked(conversation_id, Some(AgentKillReason::TeamContextReset))
                    .await
                    .map_err(|_| target.busy())?;
            }
            self.commit_dormant_reset(target, None, request_id, &control.ticket(backend_id), prep)
                .await?;
            unread_count
        };

        let outcome = self.record_dormant_reset_receipt(
            slot,
            request_id,
            &prep.boot_generation.to_string(),
            preserved_unread,
            session.map_or("", |session| session.generation()),
        );
        info!(
            team_id = %team.id,
            %slot_id,
            %conversation_id,
            %request_id,
            preserved_unread,
            session_online = session.is_some(),
            "team context anchor cleared silently while dormant"
        );
        self.broadcast_context_usage_reset(user_id, conversation_id);
        let deferred_wake_task_ids = if target.idle.is_some() {
            Vec::new()
        } else {
            self.unlock_after_committed_reset(target, true).await
        };
        if let Err(error) = self
            .project_context_reset_notice_for_target(target, RuntimeStatus::Dormant)
            .await
        {
            warn!(team_id = %team.id, %slot_id, %request_id, %error, "could not project silent context reset notice");
        }
        if !deferred_wake_task_ids.is_empty() {
            self.dispatch_deferred_task_wakes(
                user_id,
                &team.id,
                slot_id,
                session.map(Arc::as_ref),
                &deferred_wake_task_ids,
            )
            .await;
        }
        Ok(outcome)
    }

    // Caller holds membership and slot locks. Persist the receipt in the same
    // SQLite transaction as the anchor CAS, before releasing the runtime gate.
    async fn commit_dormant_reset(
        &self,
        target: &ResetTarget,
        session: Option<&TeamSession>,
        request_id: &str,
        expected: &AcpAnchorTicket,
        prep: &crate::provisioning::TeamResetPreparation,
    ) -> Result<(), TeamError> {
        let user = &target.user_id;
        let team = &target.team.id;
        let change = if let Some(decision) = target.idle {
            self.verify_idle_reset(target, session, session.map(|_| request_id))
                .await?;
            let row = self.repo.get_team(user, team).await?.ok_or_else(|| target.busy())?;
            let mut updated = Team::from_row(&row)?;
            let lead = updated
                .agents
                .iter_mut()
                .find(|a| a.slot_id == target.agent.slot_id)
                .ok_or_else(|| target.busy())?;
            lead.context_governance.unlock_after_context_reset(true);
            lead.context_governance.last_auto_idle_reset = Some(decision.receipt);
            let lead = lead.clone();
            Some((
                aionui_db::LeaderIdleCommit {
                    team_id: team.clone(),
                    previous_agents: row.agents,
                    next_agents: serde_json::to_string(&updated.agents)?,
                    cutoff_ms: decision.receipt.reset_at_ms - i64::from(decision.receipt.idle_hours) * 3_600_000,
                    require_no_active_tasks: decision.require_no_active_tasks,
                },
                lead,
            ))
        } else {
            None
        };
        self.conversation_port
            .commit_context_reset(
                user,
                &target.agent.conversation_id,
                TeamResetAnchorRequest {
                    request_id,
                    idempotency_key: Some(request_id),
                    expected,
                    preparation: prep,
                    idle: change.as_ref().map(|(commit, _)| commit),
                },
            )
            .await?;
        if let Some((_, lead)) = change {
            self.publish_governance(user, team, &lead, true).await;
        }
        Ok(())
    }

    fn broadcast_context_usage_reset(&self, user_id: &str, conversation_id: &str) {
        let payload = serde_json::json!({
            "conversation_id": conversation_id,
            "user_id": user_id,
            "msg_id": "",
            "turn_id": "",
            "type": "acp_context_usage",
            "data": {
                "used": 0,
                "size": serde_json::Value::Null,
                "reset": true,
            },
            "hidden": false,
        });
        self.broadcaster
            .broadcast(aionui_api_types::WebSocketMessage::new("message.stream", payload));
    }

    fn record_dormant_reset_receipt(
        &self,
        slot: &SlotReset,
        request_id: &str,
        boot_generation: &str,
        preserved_unread: u64,
        session_generation: &str,
    ) -> TeamContextResetResponse {
        let mut history = slot.history();
        let mut outcome = new_receipt(request_id, boot_generation, None, preserved_unread);
        outcome.runtime_status = RuntimeStatus::Dormant;
        if let Some(previous) = &history.current
            && previous.outcome.state.boot_generation == outcome.state.boot_generation
        {
            outcome.state.state_version = previous.outcome.state.state_version.saturating_add(1);
        }
        history.current = Some(ResetRecord {
            outcome: outcome.clone(),
            session_generation: session_generation.to_owned(),
        });
        history
            .keys
            .insert(request_id.to_owned(), (request_id.to_owned(), ResetAction::Reset));
        outcome
    }

    async fn peek_preserved_unread_count(
        &self,
        target: &ResetTarget,
        session: Option<&TeamSession>,
    ) -> Result<u64, TeamError> {
        let team_id = &target.team.id;
        let slot_id = &target.agent.slot_id;
        let (unread, has_deputy) = if let Some(session) = session {
            (
                session.mailbox().peek_unread(team_id, slot_id).await?,
                session.scheduler().has_deputy().await,
            )
        } else {
            (
                Mailbox::new_for_user(self.repo.clone(), &target.user_id)
                    .peek_unread(team_id, slot_id)
                    .await?,
                crate::types::deputy_slot(&target.team.agents).is_some(),
            )
        };
        Ok(unread
            .iter()
            .filter(|message| is_wakeable_message(message, slot_id, has_deputy))
            .count() as u64)
    }

    async fn project_context_reset_notice_for_target(
        &self,
        target: &ResetTarget,
        runtime_status: RuntimeStatus,
    ) -> Result<(), TeamError> {
        let content = serde_json::to_string(&aionui_api_types::TeamContextResetNotice {
            last_auto_idle_reset: target.idle.map(|decision| decision.receipt),
            kind: "context_reset".to_owned(),
            member_name: target.agent.name.clone(),
            runtime_status,
        })?;
        let projection = crate::message_projection::TeamMessageProjection::new(
            self.projection_store.clone(),
            self.broadcaster.clone(),
        );
        projection
            .project(crate::message_projection::TeamProjectionRequest::team_system_visible(
                &target.user_id,
                &target.team.id,
                &target.agent.slot_id,
                &target.agent.conversation_id,
                content,
                generate_id(),
            ))
            .await?;
        Ok(())
    }

    /// The owner's existing runtime repair actions can continue a failed
    /// initial attach, even after the desktop has refreshed its reset key.
    pub(super) async fn resume_failed_context_reset(
        &self,
        session: &TeamSession,
        agent: &TeamAgent,
        recovery: Result<(), aionui_auth::ContextOwnerRequired>,
    ) -> Result<bool, TeamError> {
        let key = (session.team_id().to_owned(), agent.slot_id.clone());
        let Some(record) = self.context_resets.0.get(&key).and_then(|slot| slot.current()) else {
            return Ok(false);
        };
        let receipt = record.outcome.state;
        if record.session_generation != session.generation()
            || receipt.new_backend_session_id.is_some()
            || receipt.failure_reason.is_none()
            || session
                .work_coordinator()
                .context_reset_gate(&agent.slot_id)
                .is_none_or(|gate| gate.request_id != receipt.request_id)
        {
            return Ok(false);
        }
        recovery?;
        self.reset_context(
            session.user_id(),
            session.team_id(),
            &agent.slot_id,
            ContextResetRequest {
                handoff_path: None,
                idempotency_key: Some(receipt.request_id),
            },
            agent.role == TeammateRole::Lead,
            None,
        )
        .await?;
        Ok(true)
    }

    fn reserve_context_runtime(
        target: &ResetTarget,
        session: &TeamSession,
        gate: &ContextResetGate,
        resume: bool,
    ) -> Result<(AttachLease, MemberRuntimeSnapshot), TeamError> {
        let slot_id = &target.agent.slot_id;
        let previous = check_reset_runtime(target, session)?;
        session
            .work_coordinator()
            .begin_context_reset(slot_id, target_role_for(target.agent.role), gate, resume)
            .map_err(|error| target.rejection(error))?;
        match session.member_runtimes().reserve_restart(slot_id) {
            ReserveAttach::Start(lease) => Ok((lease, previous)),
            ReserveAttach::Join(_) | ReserveAttach::AlreadyReady => {
                Err(target.unavailable(TeamContextResetAvailability::Initializing))
            }
            ReserveAttach::Removing(_) => Err(target.unavailable(TeamContextResetAvailability::Removing)),
            ReserveAttach::SessionStopped => Err(target.unavailable(TeamContextResetAvailability::SessionStopped)),
        }
    }

    async fn attach_context_runtime(
        &self,
        target: &ResetTarget,
        session: &Arc<TeamSession>,
        lease: AttachLease,
        reset: Option<TeamResetWarmup<'_>>,
    ) -> bool {
        let Some(service) = self.self_ref.upgrade() else {
            return false;
        };
        attach_member_runtime_after_kill(
            service,
            session.clone(),
            target.user_id.clone(),
            target.agent.clone(),
            self.task_manager.clone(),
            lease,
            reset,
        )
        .await
            == AttachOutcome::Ready
    }

    async fn bound_for_ticket(&self, target: &ResetTarget, ticket: &AcpAnchorTicket) -> Option<String> {
        let (control, id) = self
            .conversation_port
            .context_reset_anchor(&target.user_id, &target.agent.conversation_id)
            .await
            .ok()?;
        control
            .ticket(id.clone())
            .same_attempt(ticket)
            .then_some(id)
            .flatten()
            .filter(|id| !id.trim().is_empty())
    }

    async fn revoke_unbound_attempt(&self, target: &ResetTarget, ticket: &AcpAnchorTicket) {
        if let Err(error) = self
            .conversation_port
            .revoke_context_reset_attempt(&target.user_id, &target.agent.conversation_id, ticket)
            .await
        {
            warn!(conversation_id = %target.agent.conversation_id, %error, "could not revoke unbound team context attempt");
        }
    }

    pub(super) async fn reset_role_prompt(
        &self,
        team: &Team,
        agent: &TeamAgent,
        user_id: &str,
    ) -> Result<String, TeamError> {
        let transport = self.provisioner().team_tool_transport(user_id, agent).await?;
        let prompt = match agent.role {
            TeammateRole::Lead => {
                crate::prompts::build_lead_prompt_for_transport(agent, &team.name, &team.agents, &[], transport)
            }
            TeammateRole::Teammate => {
                crate::prompts::build_teammate_prompt_for_transport(agent, &team.name, &team.agents, transport)
            }
        };
        if prompt.trim().is_empty() {
            return Err(TeamError::ContextResetRejected(Diagnostic::GuardFailedRulesUnavailable));
        }
        Ok(prompt)
    }

    // The caller holds the membership lock across this check and any anchor commit.
    async fn verify_reset_role_prompt(&self, target: &ResetTarget, expected: &str) -> Result<(), TeamError> {
        let current_team = self.load_owned_team(&target.user_id, &target.team.id).await?;
        let current_agent = current_team
            .agents
            .iter()
            .find(|member| {
                member.slot_id == target.agent.slot_id && member.conversation_id == target.agent.conversation_id
            })
            .ok_or_else(|| TeamError::AgentNotFound(target.agent.slot_id.clone()))?;
        if let Some(automatic) = &target.automatic {
            if !automatic.expected_lock.is_current(
                current_agent.role,
                current_agent.deputy,
                &current_agent.context_governance,
            ) {
                return Err(TeamError::ContextResetInterrupted);
            }
            if let Some(file) = &automatic.handoff {
                self.verify_retained_handoff_scope(target, file).await?;
                if !file.is_unchanged() {
                    return Err(TeamError::ContextResetRejected(Diagnostic::HandoffPathUnavailable));
                }
            }
        }
        let changed = || TeamError::ContextResetRejected(Diagnostic::GuardFailedRulesChanged);
        let current = self
            .reset_role_prompt(&current_team, current_agent, &target.user_id)
            .await
            .map_err(|_| changed())?;
        if current != expected {
            return Err(changed());
        }
        Ok(())
    }

    async fn verify_reset_handoff(
        &self,
        target: &ResetTarget,
        path: Option<&str>,
    ) -> Result<Option<Arc<VerifiedHandoffFile>>, TeamError> {
        let Some(path) = path.map(str::trim).filter(|path| !path.is_empty()) else {
            return Ok(None);
        };
        self.verify_reset_handoff_path(target, Path::new(path)).await.map(Some)
    }

    async fn verify_retained_handoff_scope(
        &self,
        target: &ResetTarget,
        original: &VerifiedHandoffFile,
    ) -> Result<(), TeamError> {
        let current = self.verify_reset_handoff_path(target, &original.requested_path).await?;
        // Scope must apply to the originally approved target, even if the name now points elsewhere.
        if current.canonical_path != original.canonical_path {
            return Err(TeamError::ContextResetRejected(
                Diagnostic::HandoffPathOutsideAllowedRoots,
            ));
        }
        Ok(())
    }

    pub(super) async fn verify_reset_handoff_path(
        &self,
        target: &ResetTarget,
        path: &Path,
    ) -> Result<Arc<VerifiedHandoffFile>, TeamError> {
        let workspace = self
            .conversation_port
            .conversation_workspace(&target.agent.conversation_id)
            .await?
            .filter(|path| !path.trim().is_empty())
            .ok_or(TeamError::ContextResetRejected(
                Diagnostic::HandoffPathOutsideAllowedRoots,
            ))?;
        let team_workspace = if target.team.workspace.trim().is_empty() {
            let lead = target
                .team
                .agents
                .iter()
                .find(|agent| agent.role == TeammateRole::Lead)
                .ok_or(TeamError::ContextResetRejected(
                    Diagnostic::HandoffPathOutsideAllowedRoots,
                ))?;
            self.conversation_port
                .conversation_workspace(&lead.conversation_id)
                .await?
                .filter(|path| !path.trim().is_empty())
                .ok_or(TeamError::ContextResetRejected(
                    Diagnostic::HandoffPathOutsideAllowedRoots,
                ))?
        } else {
            target.team.workspace.clone()
        };
        let caller_root = if let Some(caller) = &target.caller {
            self.conversation_port
                .conversation_workspace(&caller.seat.conversation_id)
                .await?
                .filter(|path| !path.trim().is_empty())
                .ok_or(TeamError::ContextResetRejected(
                    Diagnostic::HandoffPathOutsideAllowedRoots,
                ))?
        } else {
            team_workspace.clone()
        };
        verify_handoff_file(
            path,
            HandoffPathScope::Team {
                caller_root: Path::new(&caller_root),
                target_workspace: Path::new(&workspace),
                team_workspace: Path::new(&team_workspace),
            },
        )
        .map(Arc::new)
        .map_err(TeamError::ContextResetRejected)
    }

    async fn dispatch_team_handoff(
        &self,
        target: &ResetTarget,
        session: &TeamSession,
        slot: &SlotReset,
        ticket: &AcpAnchorTicket,
        file: &VerifiedHandoffFile,
        role_prompt: &str,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let request_id = ticket.request_id.as_deref().ok_or(TeamError::ContextResetInterrupted)?;
        let slot_id = &target.agent.slot_id;
        let conversation_id = &target.agent.conversation_id;
        let blocked = || {
            session
                .work_coordinator()
                .context_reset_gate(slot_id)
                .is_some_and(|gate| gate.request_id == request_id)
        };
        let outcome = if !file.is_unchanged() {
            HandoffTurnResult::Failed(FILE_CHANGED)
        } else if !blocked() {
            HandoffTurnResult::Failed("The team session stopped before the handoff.")
        } else {
            slot.edit_receipt(request_id, |outcome| {
                set_handoff(outcome, ContextHandoffState::Dispatched, None)
            })?;
            self.conversation_port
                .run_context_handoff(&target.user_id, conversation_id, ticket, file, role_prompt)
                .await
        };
        let bound = self.bound_for_ticket(target, ticket).await;
        let (state, failure) = match outcome {
            HandoffTurnResult::Failed(reason) => (ContextHandoffState::FailedAwaitingRetry, Some(reason)),
            _ if !blocked() => (
                ContextHandoffState::FailedAwaitingRetry,
                Some("The team session stopped during the handoff."),
            ),
            _ if bound.is_none() => (ContextHandoffState::FailedAwaitingRetry, Some(BIND_FAILED)),
            HandoffTurnResult::Read => (ContextHandoffState::VersionRead, None),
            HandoffTurnResult::Unconfirmed => (ContextHandoffState::PendingProbeConfirmation, None),
        };
        self.update_preserved_unread(target, session, slot, request_id).await;
        let receipt = slot.edit_receipt(request_id, |outcome| {
            record_binding(outcome, bound);
            set_handoff(outcome, state, failure);
        })?;
        if state == ContextHandoffState::VersionRead {
            session
                .scheduler()
                .set_handoff_role_prompt_anchor(
                    slot_id,
                    receipt.state.new_backend_session_id.clone(),
                    crate::types::deputy_slot(&target.team.agents).map(|agent| agent.slot_id.as_str()),
                )
                .await;
            session.complete_context_reset(slot_id, request_id);
        } else if receipt.state.new_backend_session_id.is_none() {
            self.revoke_unbound_attempt(target, ticket).await;
        }
        info!(team_id = %target.team.id, %slot_id, %request_id, ?state, "team context handoff settled");
        Ok(receipt)
    }

    async fn update_preserved_unread(
        &self,
        target: &ResetTarget,
        session: &TeamSession,
        slot: &SlotReset,
        request_id: &str,
    ) {
        if let Ok(count) = self.peek_preserved_unread_count(target, Some(session)).await {
            let _ = slot.edit_receipt(request_id, |outcome| outcome.state.preserved_unread_count = count);
        }
    }

    pub async fn retry_agent_handoff(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        request: ContextHandoffRetryRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let target = self.reset_target(user_id, team_id, slot_id, None).await?;
        self.recover_team_handoff(target, HandoffRecovery::Retry(request)).await
    }

    pub(crate) async fn retry_agent_handoff_from_tool(
        &self,
        caller: &TeamToolContext,
        slot_id: &str,
        request: ContextHandoffRetryRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let target = self
            .reset_target(&caller.seat.user_id, &caller.seat.team_id, slot_id, Some(caller))
            .await?;
        crate::mcp::tools::authorize_tool_target(
            Some(caller),
            aionui_api_types::TeamToolName::TeamRetryAgentHandoff,
            &target.agent,
        )?;
        self.recover_team_handoff(target, HandoffRecovery::Retry(request)).await
    }

    pub async fn skip_agent_handoff(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        request: ContextHandoffSkipRequest,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let target = self.reset_target(user_id, team_id, slot_id, None).await?;
        self.recover_team_handoff(target, HandoffRecovery::Skip(request)).await
    }

    async fn recover_team_handoff(
        &self,
        target: ResetTarget,
        recovery: HandoffRecovery,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let service = self.self_ref.upgrade().ok_or(TeamError::ContextResetInterrupted)?;
        tokio::spawn(async move { service.perform_handoff_recovery(&target, recovery).await })
            .await
            .map_err(|_| TeamError::ContextResetInterrupted)?
    }

    async fn perform_handoff_recovery(
        &self,
        target: &ResetTarget,
        recovery: HandoffRecovery,
    ) -> Result<TeamContextResetResponse, TeamError> {
        let slot = self.reset_slot(target);
        let _operation = slot.operation.try_lock().map_err(|_| TeamError::ContextResetInFlight)?;
        let ResetTarget {
            team,
            agent,
            user_id,
            caller,
            ..
        } = target;
        let slot_id = &agent.slot_id;
        let conversation_id = &agent.conversation_id;
        let session = self
            .published_session(&team.id)
            .map_err(|_| TeamError::ContextHandoffUnavailable)?;
        let _caller_commit = if let Some(caller) = caller {
            let commit = caller
                .seats
                .begin_commit(&caller.seat)
                .await
                .ok_or(TeamError::SeatCredentialRevoked)?;
            session.verify_tool_caller(Some(caller), RETRY_HANDOFF_TOOL).await?;
            Some(commit)
        } else {
            None
        };
        let record = slot.current().ok_or(TeamError::ContextHandoffUnavailable)?;
        let request_id = record.outcome.state.request_id.clone();
        if record.session_generation != session.generation() {
            return Err(TeamError::ContextHandoffUnavailable);
        }
        let key = recovery.key()?;
        let action = recovery.action();
        if let Some(key) = key
            && let Some((owner, applied)) = slot.history().keys.get(key)
        {
            return if owner == &request_id && *applied == action {
                Ok(record.outcome)
            } else {
                Err(TeamError::ContextHandoffUnavailable)
            };
        }
        if !matches!(
            record.outcome.state.handoff_state,
            ContextHandoffState::FailedAwaitingRetry | ContextHandoffState::PendingProbeConfirmation
        ) {
            return Err(TeamError::ContextHandoffUnavailable);
        }
        let gate = session
            .work_coordinator()
            .context_reset_gate(slot_id)
            .filter(|gate| gate.request_id == request_id)
            .ok_or(TeamError::ContextHandoffUnavailable)?;
        let original = gate.handoff.ok_or(TeamError::ContextHandoffUnavailable)?;
        let (control, id) = self
            .conversation_port
            .context_reset_anchor(user_id, conversation_id)
            .await
            .map_err(|_| TeamError::ContextResetInterrupted)?;
        let id = id
            .filter(|id| !id.trim().is_empty())
            .ok_or(TeamError::ContextHandoffUnavailable)?;
        if control.active_reset_request_id.as_deref() != Some(&request_id)
            || record
                .outcome
                .state
                .new_backend_session_id
                .as_ref()
                .is_some_and(|previous| previous != &id)
        {
            return Err(TeamError::ContextHandoffUnavailable);
        }
        let ticket = control.ticket(Some(id));
        let retry = match &recovery {
            HandoffRecovery::Retry(request) => {
                let replacement = self
                    .verify_reset_handoff(target, request.handoff_path.as_deref())
                    .await?;
                if replacement.is_none() {
                    self.verify_retained_handoff_scope(target, &original).await?;
                }
                let role_prompt = self
                    .reset_role_prompt(team, agent, user_id)
                    .await
                    .map_err(|_| TeamError::ContextResetInterrupted)?;
                Some((replacement, role_prompt))
            }
            HandoffRecovery::Skip(_) => None,
        };
        if !self.ensure_handoff_runtime(target, &session, &ticket).await {
            slot.edit_receipt(&request_id, |outcome| {
                outcome.runtime_status = RuntimeStatus::Failed;
                set_handoff(outcome, ContextHandoffState::FailedAwaitingRetry, Some(ATTACH_FAILED));
            })?;
            return Err(TeamError::ContextResetInterrupted);
        }
        slot.edit_receipt(&request_id, |outcome| outcome.runtime_status = RuntimeStatus::Ready)?;
        if let Some((replacement, role_prompt)) = retry {
            session.verify_tool_caller(caller.as_ref(), RETRY_HANDOFF_TOOL).await?;
            let file = if let Some(file) = replacement {
                if !session
                    .work_coordinator()
                    .replace_pending_handoff(slot_id, &request_id, file.clone())
                {
                    return Err(TeamError::ContextResetInterrupted);
                }
                slot.edit_receipt(&request_id, |outcome| {
                    outcome.state.handoff_path = Some(file.requested_path.to_string_lossy().into_owned());
                })?;
                file
            } else {
                original
            };
            let outcome = self
                .dispatch_team_handoff(target, &session, &slot, &ticket, &file, &role_prompt)
                .await?;
            if let Some(key) = key {
                slot.history().keys.insert(key.to_owned(), (request_id, action));
            }
            Ok(outcome)
        } else {
            self.update_preserved_unread(target, &session, &slot, &request_id).await;
            let outcome = slot.edit_receipt(&request_id, |outcome| {
                set_handoff(outcome, ContextHandoffState::Skipped, None)
            })?;
            if let Some(key) = key {
                slot.history().keys.insert(key.to_owned(), (request_id.clone(), action));
            }
            session.complete_context_reset(slot_id, &request_id);
            info!(team_id = %team.id, %slot_id, %request_id, "team owner skipped context handoff");
            Ok(outcome)
        }
    }

    async fn ensure_handoff_runtime(
        &self,
        target: &ResetTarget,
        session: &Arc<TeamSession>,
        ticket: &AcpAnchorTicket,
    ) -> bool {
        let agent = &target.agent;
        if matches!(
            session.member_runtimes().snapshot(&agent.slot_id),
            MemberRuntimeSnapshot::Ready
        ) && self.task_manager.get_task(&agent.conversation_id).is_some()
        {
            return true;
        }
        let Ok(prep) = self
            .conversation_port
            .prepare_context_reset(&target.user_id, &agent.conversation_id)
            .await
        else {
            return false;
        };
        let ReserveAttach::Start(lease) = session.member_runtimes().reserve_restart(&agent.slot_id) else {
            return false;
        };
        self.attach_context_runtime(
            target,
            session,
            lease,
            Some(TeamResetWarmup {
                ticket,
                rules_sha256: &prep.rules_sha256,
            }),
        )
        .await
    }

    pub(crate) async fn team_context_reset_snapshot(
        &self,
        user_id: &str,
        team_id: &str,
        agent: &TeamAgent,
    ) -> Option<aionui_api_types::TeamAgentContextResetState> {
        let slot = self
            .context_resets
            .0
            .get(&(team_id.to_owned(), agent.slot_id.clone()))?
            .clone();
        let record = slot.current()?;
        let request_id = &record.outcome.state.request_id;
        let session = self.published_session(team_id).ok();
        if !record.handoff_is_current(session.as_deref(), &agent.slot_id) {
            return None;
        }
        if let Ok((control, id)) = self
            .conversation_port
            .context_reset_anchor(user_id, &agent.conversation_id)
            .await
        {
            if control.active_reset_request_id.as_deref() != Some(request_id) {
                return None;
            }
            if let Some(id) = id.filter(|id| !id.trim().is_empty()) {
                let _ = slot.edit_receipt(request_id, |outcome| record_binding(outcome, Some(id)));
            }
        }
        slot.current()
            .map(|record| aionui_api_types::TeamAgentContextResetState {
                runtime_status: Some(record.outcome.runtime_status),
                state: record.outcome.state,
            })
    }
}

fn context_key(key: Option<&str>) -> Result<Option<&str>, TeamError> {
    let key = key.map(str::trim).filter(|key| !key.is_empty());
    if key.is_some_and(|key| key.len() > 128 || key.chars().any(char::is_control)) {
        return Err(TeamError::InvalidRequest(
            "Invalid context operation idempotency key".into(),
        ));
    }
    Ok(key)
}

fn after_clear_error(already_cleared: bool, error: TeamError) -> TeamError {
    if already_cleared {
        TeamError::ContextResetInterrupted
    } else {
        error
    }
}

fn check_reset_runtime(target: &ResetTarget, session: &TeamSession) -> Result<MemberRuntimeSnapshot, TeamError> {
    use TeamContextResetAvailability as Availability;
    match session.member_runtimes().snapshot(&target.agent.slot_id) {
        MemberRuntimeSnapshot::Attaching { .. } => Err(target.unavailable(Availability::Initializing)),
        MemberRuntimeSnapshot::Removing { .. } => Err(target.unavailable(Availability::Removing)),
        MemberRuntimeSnapshot::SessionStopped => Err(target.unavailable(Availability::SessionStopped)),
        snapshot => Ok(snapshot),
    }
}

fn new_receipt(
    request_id: &str,
    boot_generation: &str,
    file: Option<&VerifiedHandoffFile>,
    unread: u64,
) -> TeamContextResetResponse {
    TeamContextResetResponse {
        reset_status: TeamContextResetStatus::Completed,
        runtime_status: RuntimeStatus::Failed,
        state: ContextResetReceipt {
            request_id: request_id.to_owned(),
            binding_state: ContextBindingState::AnchorClearedAwaitingFirstTurn,
            new_backend_session_id: None,
            handoff_state: ContextHandoffState::None,
            handoff_path: file.map(|file| file.requested_path.to_string_lossy().into_owned()),
            preserved_unread_count: unread,
            boot_generation: boot_generation.to_owned(),
            state_version: 1,
            failure_reason: None,
        },
    }
}

fn record_binding(outcome: &mut TeamContextResetResponse, id: Option<String>) {
    if let Some(id) = id {
        outcome.state.binding_state = ContextBindingState::BackendBound;
        outcome.state.new_backend_session_id = Some(id);
    }
}

fn set_handoff(outcome: &mut TeamContextResetResponse, state: ContextHandoffState, failure: Option<&str>) {
    outcome.state.handoff_state = state;
    outcome.state.failure_reason = failure.map(str::to_owned);
}
