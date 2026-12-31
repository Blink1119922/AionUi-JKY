use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use aionui_ai_agent::handoff_guard::VerifiedHandoffFile;
use aionui_api_types::{
    TeamResetDeferred, TeamRunStatus, TeamRunTargetRole, TeamTurnActivity, TeamTurnEnd, TeamTurnEndCause, TeamTurnPhase,
};
use aionui_common::TurnEndCause;
use aionui_common::{DeliveryAttemptOutcome, generate_id, now_ms};
use std::sync::atomic::{AtomicBool, Ordering};
use tracing::{debug, info, warn};

use super::model::*;
use crate::TeamError;
use crate::work_source::WorkSource;

#[derive(Debug, Clone)]
pub(super) struct EnqueueLeaseRecord {
    pub(super) lease: EnqueueLease,
    binding: RunBinding,
}

#[derive(Debug, Clone)]
pub(super) struct ActiveBatch {
    stop: Option<StopIntent>,
    pub(super) activity: Option<TeamTurnActivity>,
    pub(super) published_backlog: Option<aionui_api_types::TeamTurnBacklog>,
    deliverable: Arc<AtomicBool>,
    turn_start: Option<i64>,
    pub(super) batch: WorkBatch,
    pub(super) turn_id: Option<String>,
    pub(super) started_at_ms: Option<aionui_common::TimestampMs>,
}

impl ActiveBatch {
    fn request_stop(&mut self, intent: StopIntent) -> bool {
        if self.stop.is_some() {
            return false;
        }
        self.stop = Some(intent);
        self.activity = Some(TeamTurnActivity {
            phase: TeamTurnPhase::Stopping,
            tool_name: None,
            tool_count: 0,
            since_ms: now_ms(),
            auto_stop_at_ms: None,
        });
        true
    }
}

pub(crate) struct TurnSettlement {
    pub status: TeamRunStatus,
    pub completion: Option<BatchCompletionResult>,
    pub failure: Option<BatchFailureResult>,
    pub interrupt: Option<BatchInterruptMetadata>,
    pub circuit_open: bool,
    pub hold_lock: bool,
    pub _guard: Option<TerminalSettlementGuard>,
}

#[derive(Debug, Clone)]
pub(super) struct ActiveSettlement {
    pub(super) slot_id: Option<String>,
    pub(super) label: String,
}

#[derive(Debug)]
pub(super) struct SlotState {
    pub(super) last_turn_end: Option<TeamTurnEnd>,
    stalls: u8,
    pub(super) role: TeamRunTargetRole,
    // Declared in claim order; see `SlotWorkCoordinator::next`.
    pub(super) foreground: VecDeque<String>,
    pub(super) control: VecDeque<String>,
    pub(super) directed: VecDeque<String>,
    pub(super) background: VecDeque<String>,
    pub(super) active: Option<ActiveBatch>,
    /// Per-batch reference-counted settling set (`R1` / `R6` / `B12` / `R10`).
    /// Never wiped by `remove_slot` so an in-flight batch settlement on a removed
    /// or overlapping slot stays visible to `try_stop_if_idle` until its own owner clears it.
    pub(super) settling_batches: BTreeMap<String, usize>,
    /// Independent of the runtime projection, which may be Ready before handoff.
    context_reset: Option<ContextResetGate>,
    runtime_restart: Option<u64>,
    pub(super) paused: bool,
    pub(super) runtime_constraint: RuntimeConstraint,
    known_unread_message_ids: HashSet<String>,
    delivery_failure_counts: HashMap<String, u8>,
    applied_mcp_fingerprint: Option<String>,
    pending_mcp_fingerprint: Option<String>,
    pending_team_tools_refresh: bool,
    mcp_refresh_in_progress: bool,
    removed: bool,
}

impl SlotState {
    fn new(role: TeamRunTargetRole) -> Self {
        Self {
            role,
            foreground: VecDeque::new(),
            control: VecDeque::new(),
            directed: VecDeque::new(),
            background: VecDeque::new(),
            active: None,
            last_turn_end: None,
            stalls: 0,
            settling_batches: BTreeMap::new(),
            context_reset: None,
            runtime_restart: None,
            paused: false,
            runtime_constraint: RuntimeConstraint::Starting { operation_id: 0 },
            known_unread_message_ids: HashSet::new(),
            delivery_failure_counts: HashMap::new(),
            applied_mcp_fingerprint: None,
            pending_mcp_fingerprint: None,
            pending_team_tools_refresh: false,
            mcp_refresh_in_progress: false,
            removed: false,
        }
    }

    fn queue(&self, priority: WorkPriority) -> &VecDeque<String> {
        match priority {
            WorkPriority::Foreground => &self.foreground,
            WorkPriority::Control => &self.control,
            WorkPriority::Directed => &self.directed,
            WorkPriority::Background => &self.background,
        }
    }

    fn queue_mut(&mut self, priority: WorkPriority) -> &mut VecDeque<String> {
        match priority {
            WorkPriority::Foreground => &mut self.foreground,
            WorkPriority::Control => &mut self.control,
            WorkPriority::Directed => &mut self.directed,
            WorkPriority::Background => &mut self.background,
        }
    }

    pub(super) fn queued_ids(&self) -> impl Iterator<Item = &String> {
        self.foreground
            .iter()
            .chain(self.control.iter())
            .chain(self.directed.iter())
            .chain(self.background.iter())
    }

    fn remove_queued(&mut self, intent_id: &str) {
        for queue in [
            &mut self.foreground,
            &mut self.control,
            &mut self.directed,
            &mut self.background,
        ] {
            queue.retain(|candidate| candidate != intent_id);
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ContextResetGate {
    pub(crate) request_id: String,
    // Keep the original trigger across handoff retries and skips.
    pub(crate) resume_paused: bool,
    pub(crate) handoff: Option<Arc<VerifiedHandoffFile>>,
    pub(crate) _anchor_pin: Option<aionui_db::AcpHandoffAnchorPin>,
}

#[derive(Default)]
pub(super) struct CoordinatorState {
    pub(super) slots: BTreeMap<String, SlotState>,
    pub(super) intents: HashMap<String, WorkIntent>,
    pub(super) enqueue_leases: HashMap<String, EnqueueLeaseRecord>,
    next_operation_id: u64,
    /// Irreversible session-stopped latch (`🔴 #10`): set under the coordinator lock
    /// by `stop()` and `try_stop_if_idle_with(...)` so no concurrent caller (even one
    /// writing back a stale `RuntimeConstraint::Ready` or touching a previously
    /// uninitialized dormant slot) can ever reopen or enqueue onto a retired generation.
    pub(super) stopped: bool,
    /// Monotonic token allocator for independent per-operation settlement guards (`R10`).
    pub(super) next_settlement_token: u64,
    /// Active settlement tokens (`B12` + `R10`), keyed by unique `u64` token so each
    /// in-flight mark-read / cancellation / terminal broadcast / leader notice holds
    /// its own independent token and `remove_slot` releases ONLY its own token.
    pub(super) active_settlements: BTreeMap<u64, ActiveSettlement>,
}

/// RAII per-settlement token guard (`B12` + `R10`): keeps an independent token
/// registered inside `CoordinatorState::active_settlements` across async mailbox
/// mark-read, active-turn cancellation, child-turn terminal broadcasts, and
/// required leader notices, removing ONLY its own token on `Drop`.
pub(crate) struct TerminalSettlementGuard {
    state: Arc<Mutex<CoordinatorState>>,
    token: u64,
    release_on_drop: bool,
}

impl TerminalSettlementGuard {
    /// A committed operation holds its token until every required side effect
    /// succeeds, even if its detached driver is interrupted.
    pub(crate) fn defer_release(mut self) -> Self {
        self.release_on_drop = false;
        self
    }

    pub(crate) fn complete(mut self) {
        self.release_on_drop = true;
    }
}

impl Drop for TerminalSettlementGuard {
    fn drop(&mut self) {
        if self.release_on_drop {
            let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            state.active_settlements.remove(&self.token);
        }
    }
}

pub(crate) struct SlotWorkCoordinator {
    team_id: String,
    pub(super) session_generation: String,
    pub(super) run_causality: Arc<dyn RunCausalityPort>,
    pub(super) state: Arc<Mutex<CoordinatorState>>,
}

impl SlotWorkCoordinator {
    pub(crate) fn new(team_id: String, session_generation: String, run_causality: Arc<dyn RunCausalityPort>) -> Self {
        Self {
            team_id,
            session_generation,
            run_causality,
            state: Arc::new(Mutex::new(CoordinatorState::default())),
        }
    }

    fn mint_settlement_guard(
        &self,
        state: &mut CoordinatorState,
        slot_id: Option<String>,
        label: impl Into<String>,
    ) -> TerminalSettlementGuard {
        state.next_settlement_token = state.next_settlement_token.saturating_add(1).max(1);
        let token = state.next_settlement_token;
        state.active_settlements.insert(
            token,
            ActiveSettlement {
                slot_id,
                label: label.into(),
            },
        );
        TerminalSettlementGuard {
            state: Arc::clone(&self.state),
            token,
            release_on_drop: true,
        }
    }

    pub(crate) fn acquire_enqueue(&self, request: EnqueueRequest) -> Result<EnqueueLease, TeamError> {
        let mut state = self.lock_state();
        self.acquire_enqueue_locked(&mut state, request)
    }

    pub(crate) fn reserve_settle_signal(
        &self,
        batch: &WorkBatch,
        target: &crate::types::TeamAgent,
    ) -> Result<Option<EnqueueLease>, TeamError> {
        let mut state = self.lock_state();
        // Keep ownership and inheritance under one lock. A cancelled batch must
        // never fall through to creating a fresh system run.
        if !self.is_current_batch(&state, batch)
            || state.slots[&batch.slot_id]
                .active
                .as_ref()
                .is_some_and(|a| a.stop.is_some())
        {
            return Ok(None);
        }
        self.acquire_enqueue_locked(
            &mut state,
            EnqueueRequest {
                slot_id: target.slot_id.clone(),
                role: crate::team_run::target_role_for(target.role),
                source: WorkSource::IdleNotification,
                binding: CausalBinding::InheritRunningBatch {
                    caller_slot_id: batch.slot_id.clone(),
                },
            },
        )
        .map(Some)
    }

    pub(crate) fn confirm_settle_signal(&self, lease: &EnqueueLease, participants: &[&str]) -> bool {
        let mut state = self.lock_state();
        // Exclude only this reservation from the normal idle barrier. Release
        // losing reservations atomically so concurrent finishers cannot both
        // see the other's lease and both skip the wake.
        let Some(record) = state.enqueue_leases.remove(&lease.lease_id) else {
            return false;
        };
        let owned = record.lease == *lease && lease.session_generation == self.session_generation;
        let busy = participants
            .iter()
            .any(|id| Self::context_reset_busy_locked(&state, id));
        if owned && busy {
            self.finish_enqueue_abort(state, record, "settle_participants_busy");
            return false;
        }
        state.enqueue_leases.insert(lease.lease_id.clone(), record);
        owned
    }

    fn acquire_enqueue_locked(
        &self,
        state: &mut CoordinatorState,
        request: EnqueueRequest,
    ) -> Result<EnqueueLease, TeamError> {
        if state.stopped {
            return Err(TeamError::InvalidRequest(format!(
                "Team session stopped for slot: {}",
                request.slot_id
            )));
        }
        let slot = state
            .slots
            .entry(request.slot_id.clone())
            .or_insert_with(|| SlotState::new(request.role.clone()));
        slot.role = request.role.clone();
        Self::validate_enqueue_constraint(&request.slot_id, slot)?;

        if request.source == WorkSource::CrossTeam
            && (slot.paused || Self::busy_except_gate(state, &request.slot_id, None))
        {
            return Err(TeamError::InvalidRequest("cross-team target busy".into()));
        }
        let binding = match &request.binding {
            CausalBinding::Background => RunBinding {
                team_run_id: None,
                created_new_run: false,
                user_intervention: false,
            },
            CausalBinding::InheritRunningBatch { caller_slot_id } => {
                let inherited = state
                    .slots
                    .get(caller_slot_id)
                    .and_then(|caller| caller.active.as_ref())
                    .and_then(|active| active.batch.team_run_ids.first().cloned());
                match inherited {
                    // Inherit the caller's active run when there is one.
                    Some(team_run_id) => RunBinding {
                        team_run_id: Some(team_run_id),
                        created_new_run: false,
                        user_intervention: false,
                    },
                    // No inheritable run: a run-scoped wake (send/shutdown) is a
                    // legitimate work initiation and must live in a run, so fall
                    // back to attach-or-create a SystemLifecycle run (same as
                    // SystemInitiated). Closes "no active team run for
                    // run-scoped wake" at the single enqueue choke-point.
                    None => self.run_causality.bind_system_enqueue(&request),
                }
            }
            CausalBinding::UserVisible | CausalBinding::ActiveRunOrBackground => {
                self.run_causality.bind_enqueue(&request)
            }
            CausalBinding::SystemInitiated { inherit_from } => {
                let inherited = inherit_from.as_ref().and_then(|caller_slot_id| {
                    state
                        .slots
                        .get(caller_slot_id)
                        .and_then(|caller| caller.active.as_ref())
                        .and_then(|active| active.batch.team_run_ids.first().cloned())
                });
                match inherited {
                    Some(team_run_id) => RunBinding {
                        team_run_id: Some(team_run_id),
                        created_new_run: false,
                        user_intervention: false,
                    },
                    None => self.run_causality.bind_system_enqueue(&request),
                }
            }
        };
        let lease = EnqueueLease {
            lease_id: generate_id(),
            session_generation: self.session_generation.clone(),
            slot_id: request.slot_id,
            role: request.role,
            source: request.source,
            team_run_id: binding.team_run_id.clone(),
        };
        state.enqueue_leases.insert(
            lease.lease_id.clone(),
            EnqueueLeaseRecord {
                lease: lease.clone(),
                binding,
            },
        );
        Ok(lease)
    }

    pub(crate) fn commit_enqueue(
        &self,
        lease: &EnqueueLease,
        mailbox_message_id: Option<String>,
    ) -> Result<EnqueueCommit, TeamError> {
        self.commit_work(lease, mailbox_message_id, None)
    }

    pub(crate) fn commit_cross_team(&self, lease: &EnqueueLease, id: String) -> Result<EnqueueCommit, TeamError> {
        self.commit_work(lease, None, Some(id))
    }

    fn commit_work(
        &self,
        lease: &EnqueueLease,
        mailbox_message_id: Option<String>,
        cross_team_notice_id: Option<String>,
    ) -> Result<EnqueueCommit, TeamError> {
        let mut state = self.lock_state();
        if state.stopped {
            return Err(TeamError::InvalidRequest(format!(
                "Team session stopped for slot: {}",
                lease.slot_id
            )));
        }
        let record = state
            .enqueue_leases
            .get(&lease.lease_id)
            .cloned()
            .ok_or_else(|| TeamError::InvalidRequest("enqueue lease is no longer active".into()))?;
        if record.lease != *lease || lease.session_generation != self.session_generation {
            return Err(TeamError::InvalidRequest("stale enqueue lease owner".into()));
        }
        if lease.source.requires_mailbox_message() && mailbox_message_id.is_none() {
            return Err(TeamError::InvalidRequest(format!(
                "{:?} requires a mailbox message",
                lease.source
            )));
        }

        let disposition = {
            let slot = state
                .slots
                .get(&lease.slot_id)
                .ok_or_else(|| TeamError::AgentNotFound(lease.slot_id.clone()))?;
            Self::validate_enqueue_constraint(&lease.slot_id, slot)?;
            if slot.paused && lease.source == WorkSource::IdleNotification {
                return Err(TeamError::InvalidRequest(format!(
                    "Settlement target paused: {}",
                    lease.slot_id
                )));
            }
            match slot.runtime_constraint {
                _ if slot.context_reset.is_some() => EnqueueDisposition::Queued,
                RuntimeConstraint::Starting { .. } => EnqueueDisposition::BlockedRuntimeStarting,
                RuntimeConstraint::Ready if slot.active.is_none() && slot.queued_ids().next().is_none() => {
                    EnqueueDisposition::Accepted
                }
                RuntimeConstraint::Ready => EnqueueDisposition::Queued,
                RuntimeConstraint::Failed { .. }
                | RuntimeConstraint::Removing { .. }
                | RuntimeConstraint::SessionStopped => unreachable!("validated above"),
            }
        };

        state.enqueue_leases.remove(&lease.lease_id);
        if let Some(message_id) = mailbox_message_id.as_ref()
            && let Some(recovery) = state
                .intents
                .values()
                .find(|intent| {
                    intent.slot_id == lease.slot_id
                        && intent.source == WorkSource::RecoveryDrain
                        && intent.mailbox_message_id.as_ref() == Some(message_id)
                        && intent.state == WorkIntentState::Queued
                })
                .map(|intent| intent.intent_id.clone())
        {
            // A scan can see the durable row before its original enqueue
            // commits. Keep the original run binding and priority exactly once.
            state.intents.remove(&recovery);
            if let Some(slot) = state.slots.get_mut(&lease.slot_id) {
                slot.remove_queued(&recovery);
            }
        }
        let intent_id = generate_id();
        let intent = WorkIntent {
            intent_id: intent_id.clone(),
            session_generation: self.session_generation.clone(),
            slot_id: lease.slot_id.clone(),
            role: lease.role.clone(),
            source: lease.source,
            priority: lease.source.priority(),
            cross_team_notice_id,
            mailbox_message_id: mailbox_message_id.clone(),
            team_run_id: lease.team_run_id.clone(),
            created_at_ms: now_ms(),
            state: WorkIntentState::Queued,
        };
        state.intents.insert(intent_id.clone(), intent.clone());
        let slot = state.slots.get_mut(&lease.slot_id).expect("validated slot exists");
        if lease.source.resumes_paused_slot() {
            slot.paused = false;
        }
        if let Some(message_id) = mailbox_message_id {
            slot.known_unread_message_ids.insert(message_id);
        }
        if lease.source == WorkSource::LeadIntervention {
            slot.queue_mut(intent.priority).push_front(intent_id.clone());
        } else {
            slot.queue_mut(intent.priority).push_back(intent_id.clone());
        }
        let slot_snapshot = Self::slot_snapshot_locked(&state, &lease.slot_id).expect("committed slot exists");
        let summaries = Self::run_summaries_locked(&state, lease.team_run_id.iter().cloned());
        drop(state);
        self.publish_run_summaries(summaries);
        self.publish_slot_work_snapshot(Some(slot_snapshot.clone()));

        info!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id = %lease.slot_id,
            intent_id = %intent_id,
            team_run_id = lease.team_run_id.as_deref().unwrap_or("background"),
            source = ?lease.source,
            priority = ?lease.source.priority(),
            "team work enqueue committed"
        );
        Ok(EnqueueCommit {
            intent_id,
            team_run_id: lease.team_run_id.clone(),
            disposition,
            slot: slot_snapshot,
        })
    }

    pub(crate) fn abort_enqueue(&self, lease: &EnqueueLease, classification: &'static str) -> CommitResult {
        let mut state = self.lock_state();
        let Some(record) = state.enqueue_leases.remove(&lease.lease_id) else {
            return CommitResult::StaleOwner;
        };
        if record.lease != *lease || lease.session_generation != self.session_generation {
            state.enqueue_leases.insert(record.lease.lease_id.clone(), record);
            return CommitResult::StaleOwner;
        }
        self.finish_enqueue_abort(state, record, classification);
        CommitResult::Committed
    }

    fn finish_enqueue_abort(
        &self,
        state: std::sync::MutexGuard<'_, CoordinatorState>,
        record: EnqueueLeaseRecord,
        classification: &'static str,
    ) {
        let lease = &record.lease;
        let remove_empty_run = lease.team_run_id.as_ref().is_some_and(|team_run_id| {
            !state
                .intents
                .values()
                .any(|intent| intent.team_run_id.as_ref() == Some(team_run_id))
                && !state
                    .enqueue_leases
                    .values()
                    .any(|candidate| candidate.lease.team_run_id.as_ref() == Some(team_run_id))
        });
        let slot_snapshot = Self::slot_snapshot_locked(&state, &lease.slot_id);
        let summaries = Self::run_summaries_locked(&state, lease.team_run_id.iter().cloned());
        drop(state);
        if remove_empty_run {
            self.run_causality.abort_binding(&record.binding);
        }
        self.publish_run_summaries(summaries);
        self.publish_slot_work_snapshot(slot_snapshot);
        debug!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id = %lease.slot_id,
            lease_id = %lease.lease_id,
            classification,
            "team work enqueue aborted"
        );
    }

    #[cfg(test)]
    pub(crate) fn reconcile_mailbox(
        &self,
        slot_id: &str,
        unread_message_ids: &[String],
        role: TeamRunTargetRole,
    ) -> ReconcileProjection {
        let stale_candidates = self.mailbox_reconcile_candidates(slot_id);
        self.reconcile_mailbox_snapshot(slot_id, unread_message_ids, role, &stale_candidates, &HashSet::new())
    }

    pub(crate) fn reconcile_mailbox_snapshot(
        &self,
        slot_id: &str,
        unread_message_ids: &[String],
        role: TeamRunTargetRole,
        stale_candidates: &HashSet<String>,
        passive_ids: &HashSet<&str>,
    ) -> ReconcileProjection {
        let mut state = self.lock_state();
        let unread = unread_message_ids.iter().cloned().collect::<HashSet<_>>();
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(role.clone()));
        if slot.context_reset.is_some() || slot.runtime_restart.is_some() || slot.removed {
            return ReconcileProjection {
                created_recovery_intent_ids: Vec::new(),
                retained_intent_ids: Vec::new(),
                cleared_stale_intent_ids: Vec::new(),
            };
        }
        slot.role = role.clone();
        slot.known_unread_message_ids = unread.clone();
        slot.delivery_failure_counts
            .retain(|message_id, _| unread.contains(message_id));

        let candidates = slot.queued_ids().cloned().collect::<Vec<_>>();
        let mut retained_intent_ids = Vec::new();
        let mut cleared_stale_intent_ids = Vec::new();
        for intent_id in candidates {
            let Some(intent) = state.intents.get_mut(&intent_id) else {
                continue;
            };
            let Some(message_id) = intent.mailbox_message_id.as_ref() else {
                retained_intent_ids.push(intent_id);
                continue;
            };
            if unread.contains(message_id) || !stale_candidates.contains(&intent_id) {
                retained_intent_ids.push(intent_id);
            } else {
                intent.state = WorkIntentState::Completed;
                cleared_stale_intent_ids.push(intent_id);
            }
        }
        if let Some(slot) = state.slots.get_mut(slot_id) {
            for intent_id in &cleared_stale_intent_ids {
                slot.remove_queued(intent_id);
            }
        }

        let mut created_recovery_intent_ids = Vec::new();
        for message_id in unread_message_ids {
            if passive_ids.contains(message_id.as_str()) {
                continue;
            }
            let already_owned = state.intents.values().any(|intent| {
                intent.slot_id == slot_id
                    && intent.mailbox_message_id.as_deref() == Some(message_id.as_str())
                    && !intent.state.is_terminal()
            });
            if already_owned {
                continue;
            }
            let intent_id = generate_id();
            state.intents.insert(
                intent_id.clone(),
                WorkIntent {
                    intent_id: intent_id.clone(),
                    session_generation: self.session_generation.clone(),
                    slot_id: slot_id.to_owned(),
                    role: role.clone(),
                    source: WorkSource::RecoveryDrain,
                    priority: WorkPriority::Background,
                    cross_team_notice_id: None,
                    mailbox_message_id: Some(message_id.clone()),
                    team_run_id: None,
                    created_at_ms: now_ms(),
                    state: WorkIntentState::Queued,
                },
            );
            state
                .slots
                .get_mut(slot_id)
                .expect("reconciled slot exists")
                .background
                .push_back(intent_id.clone());
            created_recovery_intent_ids.push(intent_id);
        }
        debug!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id,
            unread_count = unread_message_ids.len(),
            created_recovery_count = created_recovery_intent_ids.len(),
            cleared_stale_count = cleared_stale_intent_ids.len(),
            "team work mailbox reconciled"
        );
        ReconcileProjection {
            created_recovery_intent_ids,
            retained_intent_ids,
            cleared_stale_intent_ids,
        }
    }

    pub(crate) fn mailbox_reconcile_candidates(&self, slot_id: &str) -> HashSet<String> {
        let state = self.lock_state();
        state
            .slots
            .get(slot_id)
            .into_iter()
            .flat_map(SlotState::queued_ids)
            .filter(|intent_id| {
                state
                    .intents
                    .get(*intent_id)
                    .is_some_and(|intent| intent.mailbox_message_id.is_some())
            })
            .cloned()
            .collect()
    }

    pub(crate) fn next(&self, slot_id: &str) -> ReconcileDecision {
        let mut state = self.lock_state();
        let Some(slot) = state.slots.get(slot_id) else {
            return ReconcileDecision::Quiescent;
        };
        if slot.active.is_some() {
            return ReconcileDecision::WaitingForCompletion;
        }
        if slot.context_reset.is_some() {
            return ReconcileDecision::Blocked(slot.runtime_constraint.clone());
        }
        if let Some(operation_id) = slot.runtime_restart {
            return ReconcileDecision::Blocked(RuntimeConstraint::Starting { operation_id });
        }
        if !matches!(slot.runtime_constraint, RuntimeConstraint::Ready) {
            return ReconcileDecision::Blocked(slot.runtime_constraint.clone());
        }
        if slot.paused {
            return ReconcileDecision::Quiescent;
        }
        if !slot.settling_batches.is_empty() {
            return ReconcileDecision::Blocked(slot.runtime_constraint.clone());
        }

        // Control outranks Directed. Control carries only shutdown request /
        // rejection — at most a couple of messages per slot — so putting it first
        // cannot starve the directed lane, while the reverse is not true: teammate
        // traffic arrives continuously and would keep pushing a shutdown request
        // behind another round of work. A teammate that wants to finish what it is
        // holding can still answer `shutdown_rejected` with a reason; that is the
        // right place for that decision, not the lane order.
        let selected_priority = [
            WorkPriority::Foreground,
            WorkPriority::Control,
            WorkPriority::Directed,
            WorkPriority::Background,
        ]
        .into_iter()
        .find(|priority| !slot.queue(*priority).is_empty());
        let Some(priority) = selected_priority else {
            info!(
                team_id = %self.team_id,
                session_generation = %self.session_generation,
                slot_id,
                "team work slot quiescent"
            );
            return ReconcileDecision::Quiescent;
        };

        let queued_ids = slot.queue(priority).iter().cloned().collect::<Vec<_>>();
        // Turn-bearing intents in FIFO order. Cross-team work has its own durable inbox.
        let fifo_message_intent_ids = queued_ids
            .iter()
            .filter(|intent_id| {
                state
                    .intents
                    .get(*intent_id)
                    .is_some_and(|intent| intent.mailbox_message_id.is_some() || intent.cross_team_notice_id.is_some())
            })
            .cloned()
            .collect::<Vec<_>>();
        if fifo_message_intent_ids.is_empty() {
            return ReconcileDecision::SettleSignals(queued_ids);
        }

        // ELECTRON-3RN: isolate recognized slash commands into single-message
        // batches (FIFO, no preemption). The queue head decides:
        // - head is a `UserCommand` → this batch is exactly that one command, so
        //   the native op is not fed the rest of the turn (the flaw that ruled
        //   out option B);
        // - head is an ordinary message → merge the leading run of ordinary
        //   messages but STOP at the first `UserCommand` so a command is never
        //   folded into a plain batch (existing multi-message merge, bounded).
        let head_source = state
            .intents
            .get(&fifo_message_intent_ids[0])
            .map(|intent| intent.source);
        let head_is_isolated = matches!(
            head_source,
            Some(WorkSource::UserCommand | WorkSource::LeadIntervention | WorkSource::CrossTeam)
        );
        let (message_intent_ids, is_command) = if head_is_isolated {
            (
                vec![fifo_message_intent_ids[0].clone()],
                head_source == Some(WorkSource::UserCommand),
            )
        } else {
            let mut selected = Vec::new();
            for intent_id in &fifo_message_intent_ids {
                let is_batch_barrier = state.intents.get(intent_id).is_some_and(|intent| {
                    matches!(
                        intent.source,
                        WorkSource::UserCommand | WorkSource::LeadIntervention | WorkSource::CrossTeam
                    )
                });
                if is_batch_barrier {
                    break;
                }
                selected.push(intent_id.clone());
            }
            (selected, false)
        };

        state.next_operation_id = state.next_operation_id.saturating_add(1);
        let operation_id = state.next_operation_id;
        let batch_id = generate_id();
        let mut mailbox_message_ids = Vec::new();
        let mut team_run_ids = Vec::new();
        for intent_id in &message_intent_ids {
            let intent = state.intents.get_mut(intent_id).expect("queued intent exists");
            intent.state = WorkIntentState::Starting {
                batch_id: batch_id.clone(),
                operation_id,
            };
            if let Some(message_id) = &intent.mailbox_message_id {
                mailbox_message_ids.push(message_id.clone());
            }
            if let Some(team_run_id) = &intent.team_run_id
                && !team_run_ids.contains(team_run_id)
            {
                team_run_ids.push(team_run_id.clone());
            }
        }
        let batch = WorkBatch {
            batch_id,
            session_generation: self.session_generation.clone(),
            slot_id: slot_id.to_owned(),
            sources: message_intent_ids.iter().map(|id| state.intents[id].source).collect(),
            cross_team_notice_id: state.intents[&message_intent_ids[0]].cross_team_notice_id.clone(),
            intent_ids: message_intent_ids.clone(),
            mailbox_message_ids,
            observed_message_ids: Vec::new(),
            highest_priority: priority,
            team_run_ids: team_run_ids.clone(),
            operation_id,
            is_command,
        };
        let slot = state.slots.get_mut(slot_id).expect("selected slot exists");
        for intent_id in &message_intent_ids {
            slot.remove_queued(intent_id);
        }
        slot.active = Some(ActiveBatch {
            stop: None,
            activity: None,
            published_backlog: None,
            deliverable: Arc::default(),
            turn_start: None,
            batch: batch.clone(),
            turn_id: None,
            started_at_ms: None,
        });
        let slot_snapshot = Self::slot_snapshot_locked(&state, slot_id);
        let summaries = Self::run_summaries_locked(&state, team_run_ids);
        drop(state);
        self.publish_run_summaries(summaries);
        self.publish_slot_work_snapshot(slot_snapshot);
        info!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id,
            batch_id = %batch.batch_id,
            operation_id,
            intent_count = batch.intent_ids.len(),
            message_count = batch.mailbox_message_ids.len(),
            priority = ?batch.highest_priority,
            is_command = batch.is_command,
            "team work batch claimed"
        );
        ReconcileDecision::Claim(batch)
    }

    /// The batch that currently owns `slot_id`'s turn, if any. Captured at peek
    /// time so a later `observe_messages` can prove it is still talking about
    /// the same turn.
    pub(crate) fn active_batch_id(&self, slot_id: &str) -> Option<String> {
        self.lock_state()
            .slots
            .get(slot_id)
            .and_then(|slot| slot.active.as_ref())
            .map(|active| active.batch.batch_id.clone())
    }

    /// Bind mailbox rows observed through `team_read_messages` to the active
    /// turn. The binding is coordinator-local until the turn succeeds, so a
    /// failed, cancelled, or interrupted turn leaves every observed row unread
    /// and available to the existing retry/recovery path.
    ///
    /// `expected_batch_id` is the batch that owned the turn when the rows were
    /// read. A mismatch means the turn was replaced (cancelled, interrupted, or
    /// completed) while the tool call was in flight, so the rows must not be
    /// attributed to whatever batch happens to own the slot now — dropping the
    /// binding leaves them unread for the normal delivery path.
    pub(crate) fn observe_messages(
        &self,
        slot_id: &str,
        expected_batch_id: &str,
        message_ids: &[String],
    ) -> ObserveMessagesResult {
        let mut state = self.lock_state();
        let Some(active) = state.slots.get_mut(slot_id).and_then(|slot| slot.active.as_mut()) else {
            return ObserveMessagesResult {
                batch_id: None,
                observed_count: 0,
            };
        };
        if active.batch.batch_id != expected_batch_id {
            let current_batch_id = active.batch.batch_id.clone();
            drop(state);
            warn!(
                team_id = %self.team_id,
                session_generation = %self.session_generation,
                slot_id,
                expected_batch_id,
                current_batch_id,
                "team mailbox observation dropped; active turn was replaced"
            );
            return ObserveMessagesResult {
                batch_id: None,
                observed_count: 0,
            };
        }
        let original_ids = active.batch.mailbox_message_ids.iter().cloned().collect::<HashSet<_>>();
        let mut known_ids = active
            .batch
            .observed_message_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>();
        let mut observed_count = 0;
        for message_id in message_ids {
            if original_ids.contains(message_id) || !known_ids.insert(message_id.clone()) {
                continue;
            }
            active.batch.observed_message_ids.push(message_id.clone());
            observed_count += 1;
        }
        let batch_id = active.batch.batch_id.clone();
        drop(state);
        debug!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id,
            batch_id,
            observed_count,
            "team mailbox messages bound to active turn"
        );
        ObserveMessagesResult {
            batch_id: Some(batch_id),
            observed_count,
        }
    }

    pub(crate) fn mark_started(&self, batch: &WorkBatch, turn_id: &str) -> StartCommitResult {
        let mut state = self.lock_state();
        if !self.is_current_batch(&state, batch) {
            let was_cancelled = batch.intent_ids.iter().all(|intent_id| {
                state
                    .intents
                    .get(intent_id)
                    .is_some_and(|intent| matches!(intent.state, WorkIntentState::Cancelled { .. }))
            });
            if was_cancelled {
                return StartCommitResult::CancelImmediately;
            }
            self.log_stale_batch(batch, "mark_started");
            return StartCommitResult::StaleOwner;
        }
        state.slots.get_mut(&batch.slot_id).expect("current slot").last_turn_end = None;
        let cancel_immediately = state.slots.get(&batch.slot_id).is_some_and(|slot| {
            slot.paused
                || slot.active.as_ref().is_some_and(|a| a.stop.is_some())
                || !matches!(slot.runtime_constraint, RuntimeConstraint::Ready)
        });
        for intent_id in &batch.intent_ids {
            if let Some(intent) = state.intents.get_mut(intent_id) {
                intent.state = WorkIntentState::Running {
                    batch_id: batch.batch_id.clone(),
                    operation_id: batch.operation_id,
                    turn_id: turn_id.to_owned(),
                };
            }
        }
        if let Some(active) = state
            .slots
            .get_mut(&batch.slot_id)
            .and_then(|slot| slot.active.as_mut())
        {
            if cancel_immediately {
                active.request_stop(StopIntent::Cancel);
            }
            active.turn_id = Some(turn_id.to_owned());
            active.started_at_ms = Some(now_ms());
        }
        let slot_snapshot = Self::slot_snapshot_locked(&state, &batch.slot_id);
        let summaries = Self::run_summaries_locked(&state, batch.team_run_ids.iter().cloned());
        drop(state);
        self.publish_run_summaries(summaries);
        self.publish_slot_work_snapshot(slot_snapshot);
        if cancel_immediately {
            StartCommitResult::CancelImmediately
        } else {
            StartCommitResult::Accepted
        }
    }

    pub(crate) fn retry_start(&self, batch: &WorkBatch, classification: &'static str) -> CommitResult {
        let mut state = self.lock_state();
        if !self.is_current_batch(&state, batch) {
            self.log_stale_batch(batch, "retry_start");
            return CommitResult::StaleOwner;
        }
        for intent_id in &batch.intent_ids {
            if let Some(intent) = state.intents.get_mut(intent_id) {
                intent.state = WorkIntentState::Queued;
            }
        }
        let slot = state.slots.get_mut(&batch.slot_id).expect("current batch slot exists");
        slot.active = None;
        for intent_id in batch.intent_ids.iter().rev() {
            slot.queue_mut(batch.highest_priority).push_front(intent_id.clone());
        }
        let slot_snapshot = Self::slot_snapshot_locked(&state, &batch.slot_id);
        let summaries = Self::run_summaries_locked(&state, batch.team_run_ids.iter().cloned());
        drop(state);
        self.publish_run_summaries(summaries);
        self.publish_slot_work_snapshot(slot_snapshot);
        debug!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id = %batch.slot_id,
            batch_id = %batch.batch_id,
            operation_id = batch.operation_id,
            classification,
            "team work batch start will retry"
        );
        CommitResult::Committed
    }

    #[cfg(test)]
    pub(crate) fn complete_batch(&self, batch: &WorkBatch) -> CommitResult {
        let res = self.complete_batch_with_ack(batch);
        if res.commit_result == CommitResult::Committed {
            self.clear_settling_batch(&batch.slot_id, &batch.batch_id);
        }
        res.commit_result
    }

    #[cfg(test)]
    pub(crate) fn complete_batch_with_ack(&self, batch: &WorkBatch) -> BatchCompletionResult {
        self.complete_batch_inner(self.lock_state(), batch, false, WorkIntentState::Completed)
            .0
    }

    #[cfg(test)]
    pub(crate) fn complete_batch_for_settlement(
        &self,
        batch: &WorkBatch,
    ) -> (BatchCompletionResult, Option<TerminalSettlementGuard>) {
        self.complete_batch_inner(self.lock_state(), batch, true, WorkIntentState::Completed)
    }

    fn complete_batch_inner(
        &self,
        mut state: std::sync::MutexGuard<'_, CoordinatorState>,
        batch: &WorkBatch,
        track_settlement: bool,
        terminal: WorkIntentState,
    ) -> (BatchCompletionResult, Option<TerminalSettlementGuard>) {
        if !self.is_current_batch(&state, batch) {
            self.log_stale_batch(batch, "complete_batch_with_ack");
            return (
                BatchCompletionResult {
                    commit_result: CommitResult::StaleOwner,
                    ack_message_ids: Vec::new(),
                    team_run_ids: Vec::new(),
                },
                None,
            );
        }

        let active_batch = state
            .slots
            .get(&batch.slot_id)
            .and_then(|slot| slot.active.as_ref())
            .expect("current batch slot has active ownership")
            .batch
            .clone();
        let mut ack_message_ids = active_batch.mailbox_message_ids.clone();
        let observed_ids = if matches!(terminal, WorkIntentState::Completed) {
            for message_id in &active_batch.observed_message_ids {
                if !ack_message_ids.contains(message_id) {
                    ack_message_ids.push(message_id.clone());
                }
            }
            active_batch
                .observed_message_ids
                .iter()
                .cloned()
                .collect::<HashSet<_>>()
        } else {
            HashSet::new()
        };
        let mut completed_intent_ids = active_batch.intent_ids.iter().cloned().collect::<HashSet<_>>();
        let mut team_run_ids = active_batch.team_run_ids.clone();

        for intent in state.intents.values_mut() {
            let belongs_to_observed_message = intent.slot_id == batch.slot_id
                && intent
                    .mailbox_message_id
                    .as_ref()
                    .is_some_and(|message_id| observed_ids.contains(message_id));
            if completed_intent_ids.contains(&intent.intent_id)
                || (belongs_to_observed_message && !intent.state.is_terminal())
            {
                completed_intent_ids.insert(intent.intent_id.clone());
                if let Some(team_run_id) = &intent.team_run_id
                    && !team_run_ids.contains(team_run_id)
                {
                    team_run_ids.push(team_run_id.clone());
                }
                intent.state = terminal.clone();
            }
        }

        let slot = state.slots.get_mut(&batch.slot_id).expect("current batch slot exists");
        for intent_id in &completed_intent_ids {
            slot.remove_queued(intent_id);
        }
        slot.active = None;
        if track_settlement && !ack_message_ids.is_empty() {
            *slot.settling_batches.entry(batch.batch_id.clone()).or_insert(0) += 1;
        }
        for message_id in &ack_message_ids {
            slot.delivery_failure_counts.remove(message_id);
        }
        let settlement_guard = track_settlement
            .then(|| self.mint_settlement_guard(&mut state, Some(batch.slot_id.clone()), batch.batch_id.clone()));
        let slot_snapshot = Self::slot_snapshot_locked(&state, &batch.slot_id);
        let summaries = Self::run_summaries_locked(&state, team_run_ids.iter().cloned());
        drop(state);
        self.publish_run_summaries(summaries);
        self.publish_slot_work_snapshot(slot_snapshot);
        info!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id = %batch.slot_id,
            batch_id = %batch.batch_id,
            operation_id = batch.operation_id,
            ack_count = ack_message_ids.len(),
            observed_count = active_batch.observed_message_ids.len(),
            "team work batch terminal"
        );
        (
            BatchCompletionResult {
                commit_result: CommitResult::Committed,
                ack_message_ids,
                team_run_ids,
            },
            settlement_guard,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn fail_batch(&self, batch: &WorkBatch, classification: &'static str) -> BatchFailureResult {
        self.terminalize_batch(
            self.lock_state(),
            batch,
            WorkIntentState::Failed { classification },
            classification,
            DeliveryOutcome::Failed(DeliveryAttemptOutcome::default()),
            false,
        )
        .0
    }

    pub(crate) fn fail_batch_for_settlement(
        &self,
        batch: &WorkBatch,
        classification: &'static str,
        attempts: DeliveryAttemptOutcome,
    ) -> (BatchFailureResult, Option<TerminalSettlementGuard>) {
        self.terminalize_batch(
            self.lock_state(),
            batch,
            WorkIntentState::Failed { classification },
            classification,
            DeliveryOutcome::Failed(attempts),
            true,
        )
    }

    pub(crate) fn prior_delivery_attempts(&self, batch: &WorkBatch) -> u8 {
        self.lock_state()
            .slots
            .get(&batch.slot_id)
            .and_then(|slot| {
                batch
                    .delivery_keys()
                    .iter()
                    .filter_map(|key| slot.delivery_failure_counts.get(key))
                    .copied()
                    .max()
            })
            .unwrap_or(0)
    }

    #[allow(dead_code)]
    pub(crate) fn cancel_batch(&self, batch: &WorkBatch, classification: &'static str) -> CommitResult {
        self.cancel_batch_for_settlement(batch, classification).0
    }

    pub(crate) fn cancel_batch_for_settlement(
        &self,
        batch: &WorkBatch,
        classification: &'static str,
    ) -> (CommitResult, Option<TerminalSettlementGuard>) {
        // A cancelled batch never reached the agent, so it is not a failed delivery
        // attempt and must not consume the message's retry budget.
        let (res, guard) = self.terminalize_batch(
            self.lock_state(),
            batch,
            WorkIntentState::Cancelled { classification },
            classification,
            DeliveryOutcome::NotFailed,
            true,
        );
        (res.commit_result, guard)
    }

    pub(crate) fn stopping(&self, batch: &WorkBatch) -> bool {
        self.lock_state()
            .slots
            .get(&batch.slot_id)
            .and_then(|s| s.active.as_ref())
            .is_some_and(|a| a.batch.batch_id == batch.batch_id && a.stop.is_some())
    }

    // Select the disposition and release ownership under one lock. A cancel racing
    // with a real finish can never claim the successor or publish a second end.
    pub(crate) fn settle_turn(
        &self,
        batch: &WorkBatch,
        turn_id: &str,
        end: TurnEndCause,
        attempts: DeliveryAttemptOutcome,
    ) -> Option<TurnSettlement> {
        use TeamTurnEndCause as Cause;
        let mut state = self.lock_state();
        if !self.is_current_batch(&state, batch) {
            return None;
        }
        let slot = state.slots.get_mut(&batch.slot_id)?;
        let active = slot.active.as_ref()?;
        let cause = match (&active.stop, end) {
            (Some(StopIntent::Interrupt(_)), _) => Cause::Interrupted,
            (Some(StopIntent::Cancel), _) | (_, TurnEndCause::UserCancelled) => Cause::UserCancelled,
            (_, TurnEndCause::Completed) => Cause::Completed,
            (_, TurnEndCause::TurnStalled) => Cause::TurnStalled,
            (_, TurnEndCause::Disconnected | TurnEndCause::Failed) => Cause::Failed,
        };
        let interrupt = match active.stop.clone() {
            Some(StopIntent::Interrupt(meta)) => Some(meta),
            _ => None,
        };
        let delivered = active.deliverable.load(Ordering::Acquire);
        if !turn_id.is_empty() {
            slot.last_turn_end = Some(TeamTurnEnd {
                turn_id: turn_id.to_owned(),
                cause,
                at_ms: now_ms(),
                reset_deferred: None,
            });
        }
        match cause {
            Cause::TurnStalled => slot.stalls = slot.stalls.saturating_add(1),
            Cause::Completed => slot.stalls = 0,
            _ => {}
        }
        let circuit_open = cause == Cause::TurnStalled && slot.stalls >= 2;
        let hold_lock = circuit_open
            || matches!(cause, Cause::UserCancelled | Cause::Interrupted)
            || (cause == Cause::TurnStalled && !delivered);
        if circuit_open {
            slot.paused = true;
        }
        let (status, terminal) = match cause {
            Cause::Interrupted | Cause::UserCancelled => (
                TeamRunStatus::Cancelled,
                WorkIntentState::Cancelled {
                    classification: "turn_cancelled",
                },
            ),
            Cause::Completed => (TeamRunStatus::Completed, WorkIntentState::Completed),
            Cause::TurnStalled if delivered => (TeamRunStatus::Completed, WorkIntentState::Completed),
            Cause::TurnStalled | Cause::Failed => {
                let mut attempts = attempts;
                if cause == Cause::TurnStalled {
                    attempts.stop_delivery_replay = true;
                }
                let (failure, guard) = self.terminalize_batch(
                    state,
                    batch,
                    WorkIntentState::Failed {
                        classification: "turn_failed",
                    },
                    "turn_failed",
                    DeliveryOutcome::Failed(attempts),
                    true,
                );
                return Some(TurnSettlement {
                    status: TeamRunStatus::Failed,
                    completion: None,
                    failure: Some(failure),
                    interrupt,
                    circuit_open,
                    hold_lock,
                    _guard: guard,
                });
            }
        };
        let (completion, guard) = self.complete_batch_inner(state, batch, true, terminal);
        Some(TurnSettlement {
            status,
            completion: Some(completion),
            failure: None,
            interrupt,
            circuit_open,
            hold_lock,
            _guard: guard,
        })
    }

    pub(crate) fn request_stop(&self, batch: &WorkBatch, stop: StopIntent) -> Option<BatchCancelTarget> {
        let mut state = self.lock_state();
        if !self.is_current_batch(&state, batch) {
            return None;
        }
        let active = state.slots.get_mut(&batch.slot_id)?.active.as_mut()?;
        if !active.request_stop(stop) {
            return None;
        }
        let target = BatchCancelTarget {
            batch: batch.clone(),
            turn_id: active.turn_id.clone(),
        };
        let snapshot = Self::slot_snapshot_locked(&state, &batch.slot_id);
        drop(state);
        self.publish_slot_work_snapshot(snapshot);
        Some(target)
    }

    // A failed cancel has no drain timer. Keep the live turn retryable,
    // without changing ownership or the independently requested pause.
    pub(crate) fn stop_failed(&self, batch: &WorkBatch) {
        let mut state = self.lock_state();
        if !self.is_current_batch(&state, batch) {
            return;
        }
        let active = state.slots.get_mut(&batch.slot_id).unwrap().active.as_mut().unwrap();
        active.stop = None;
        active.activity = None;
        let snapshot = Self::slot_snapshot_locked(&state, &batch.slot_id);
        drop(state);
        self.publish_slot_work_snapshot(snapshot);
    }

    #[cfg(test)]
    pub(crate) fn interrupted_batch_count(&self) -> usize {
        self.lock_state()
            .slots
            .values()
            .filter(|s| {
                matches!(
                    s.active.as_ref().and_then(|a| a.stop.as_ref()),
                    Some(StopIntent::Interrupt(_))
                )
            })
            .count()
    }

    pub(crate) fn deliverable_flag(&self, batch: &WorkBatch, start: i64) -> Arc<AtomicBool> {
        let mut state = self.lock_state();
        if let Some(active) = state
            .slots
            .get_mut(&batch.slot_id)
            .and_then(|s| s.active.as_mut())
            .filter(|a| a.batch.batch_id == batch.batch_id)
        {
            active.turn_start = Some(start);
            return active.deliverable.clone();
        }
        Arc::default()
    }

    pub(crate) fn update_deliverable(&self, slot_id: &str, locked: Option<i64>) {
        if let Some(active) = self.lock_state().slots.get(slot_id).and_then(|s| s.active.as_ref()) {
            active.deliverable.store(
                locked.zip(active.turn_start).is_some_and(|(l, t)| l >= t),
                Ordering::Release,
            );
        }
    }

    pub(crate) fn update_activity(&self, batch: &WorkBatch, activity: Option<TeamTurnActivity>) {
        let mut state = self.lock_state();
        let Some(active) = state.slots.get_mut(&batch.slot_id).and_then(|s| s.active.as_mut()) else {
            return;
        };
        if active.batch.batch_id != batch.batch_id || active.stop.is_some() || active.activity == activity {
            return;
        }
        active.activity = activity;
        let snapshot = Self::slot_snapshot_locked(&state, &batch.slot_id);
        drop(state);
        self.publish_slot_work_snapshot(snapshot);
    }

    pub(crate) fn defer_reset(&self, slot_id: &str, reason: TeamResetDeferred) {
        let mut state = self.lock_state();
        let Some(slot) = state.slots.get_mut(slot_id) else {
            return;
        };
        if reason == TeamResetDeferred::Queued && slot.queued_ids().next().is_none() {
            return;
        }
        let Some(end) = slot.last_turn_end.as_mut() else { return };
        if end.reset_deferred == Some(reason) {
            return;
        }
        end.reset_deferred = Some(reason);
        info!(%slot_id,?reason,"automatic context reset deferred");
        let snapshot = Self::slot_snapshot_locked(&state, slot_id);
        drop(state);
        self.publish_slot_work_snapshot(snapshot);
    }

    pub(crate) fn is_active_batch(&self, batch: &WorkBatch, turn_id: Option<&str>) -> bool {
        let state = self.lock_state();
        self.is_current_batch(&state, batch)
            && state
                .slots
                .get(&batch.slot_id)
                .and_then(|slot| slot.active.as_ref())
                .is_some_and(|active| active.turn_id.as_deref() == turn_id)
    }

    /// Terminalize the slot's queued work so only `retained_message_id` survives,
    /// backing `TeamQueuedPolicy::Discard`. Returns the mailbox rows the caller
    /// must mark read.
    ///
    /// Control-lane work is exempt. Discard means "supersede the queued
    /// instructions", but the Control lane carries lifecycle protocol
    /// (`team_shutdown_agent` handshakes) rather than instructions, and dropping
    /// a queued shutdown request would strand that handshake forever with no
    /// retry path.
    #[allow(dead_code)]
    pub(crate) fn discard_queued_except(&self, slot_id: &str, retained_message_id: &str) -> Vec<String> {
        self.discard_queued_except_inner(slot_id, retained_message_id, false).0
    }

    pub(crate) fn discard_queued_except_for_settlement(
        &self,
        slot_id: &str,
        retained_message_id: &str,
    ) -> (Vec<String>, Option<TerminalSettlementGuard>) {
        self.discard_queued_except_inner(slot_id, retained_message_id, true)
    }

    fn discard_queued_except_inner(
        &self,
        slot_id: &str,
        retained_message_id: &str,
        track_settlement: bool,
    ) -> (Vec<String>, Option<TerminalSettlementGuard>) {
        let mut state = self.lock_state();
        let queued_ids = state
            .slots
            .get(slot_id)
            .map(|slot| slot.queued_ids().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut terminal_message_ids = Vec::new();
        let mut discard_ids = Vec::new();
        for intent_id in queued_ids {
            let Some(intent) = state.intents.get_mut(&intent_id) else {
                continue;
            };
            if intent.mailbox_message_id.as_deref() == Some(retained_message_id) {
                continue;
            }
            if intent.source.priority() == WorkPriority::Control {
                continue;
            }
            if let Some(message_id) = &intent.mailbox_message_id {
                terminal_message_ids.push(message_id.clone());
            }
            intent.state = WorkIntentState::Cancelled {
                classification: "lead_interrupt_discarded",
            };
            discard_ids.push(intent_id);
        }
        let mut settlement_guard = None;
        if let Some(slot) = state.slots.get_mut(slot_id) {
            for intent_id in discard_ids {
                slot.remove_queued(&intent_id);
            }
            if track_settlement && !terminal_message_ids.is_empty() {
                settlement_guard = Some(self.mint_settlement_guard(
                    &mut state,
                    Some(slot_id.to_owned()),
                    format!("discard_queued:{slot_id}"),
                ));
            }
        }
        let slot_snapshot = Self::slot_snapshot_locked(&state, slot_id);
        drop(state);
        self.publish_slot_work_snapshot(slot_snapshot);
        (terminal_message_ids, settlement_guard)
    }

    #[allow(dead_code)]
    pub(crate) fn cancel_run(&self, team_run_id: &str) -> CancelRunWorkResult {
        self.cancel_run_inner(team_run_id, false).0
    }

    pub(crate) fn cancel_run_for_settlement(
        &self,
        team_run_id: &str,
    ) -> (CancelRunWorkResult, Option<TerminalSettlementGuard>) {
        self.cancel_run_inner(team_run_id, true)
    }

    fn cancel_run_inner(
        &self,
        team_run_id: &str,
        track_settlement: bool,
    ) -> (CancelRunWorkResult, Option<TerminalSettlementGuard>) {
        let mut state = self.lock_state();
        let mut cancel_targets = Vec::new();
        let mut terminal_message_ids = Vec::new();
        let active_slots = state
            .slots
            .iter()
            .filter_map(|(slot_id, slot)| {
                let active = slot.active.as_ref()?;
                active
                    .batch
                    .intent_ids
                    .iter()
                    .any(|intent_id| {
                        state
                            .intents
                            .get(intent_id)
                            .is_some_and(|intent| intent.team_run_id.as_deref() == Some(team_run_id))
                    })
                    .then(|| (slot_id.clone(), active.clone()))
            })
            .collect::<Vec<_>>();
        for (slot_id, active) in active_slots {
            if state
                .slots
                .get_mut(&slot_id)
                .unwrap()
                .active
                .as_mut()
                .unwrap()
                .request_stop(StopIntent::Cancel)
            {
                cancel_targets.push(BatchCancelTarget {
                    batch: active.batch,
                    turn_id: active.turn_id,
                });
            }
        }

        let queued_ids = state
            .intents
            .values()
            .filter(|intent| {
                intent.team_run_id.as_deref() == Some(team_run_id) && matches!(intent.state, WorkIntentState::Queued)
            })
            .map(|intent| intent.intent_id.clone())
            .collect::<Vec<_>>();
        for intent_id in queued_ids {
            let slot_id = {
                let intent = state.intents.get_mut(&intent_id).expect("queued intent exists");
                if let Some(message_id) = &intent.mailbox_message_id {
                    terminal_message_ids.push(message_id.clone());
                }
                intent.state = WorkIntentState::Cancelled {
                    classification: "run_cancelled",
                };
                intent.slot_id.clone()
            };
            if let Some(slot) = state.slots.get_mut(&slot_id) {
                slot.remove_queued(&intent_id);
            }
        }
        let lease_ids = state
            .enqueue_leases
            .values()
            .filter(|record| record.lease.team_run_id.as_deref() == Some(team_run_id))
            .map(|record| record.lease.lease_id.clone())
            .collect::<Vec<_>>();
        for lease_id in lease_ids {
            state.enqueue_leases.remove(&lease_id);
        }
        let settlement_guard = if track_settlement && (!terminal_message_ids.is_empty() || !cancel_targets.is_empty()) {
            Some(self.mint_settlement_guard(&mut state, None, format!("cancel_run:{team_run_id}")))
        } else {
            None
        };
        let summary = Self::run_summary_locked(&state, team_run_id);
        let snapshots = cancel_targets
            .iter()
            .map(|t| Self::slot_snapshot_locked(&state, &t.batch.slot_id))
            .collect::<Vec<_>>();
        drop(state);
        for snapshot in snapshots {
            self.publish_slot_work_snapshot(snapshot);
        }
        self.run_causality.apply_work_summary(summary.clone());
        (
            CancelRunWorkResult {
                cancel_targets,
                terminal_message_ids,
                summary,
            },
            settlement_guard,
        )
    }

    pub(crate) fn complete_signals(&self, slot_id: &str, intent_ids: &[String]) -> CommitResult {
        let mut state = self.lock_state();
        let valid = intent_ids.iter().all(|intent_id| {
            state.intents.get(intent_id).is_some_and(|intent| {
                intent.slot_id == slot_id
                    && intent.mailbox_message_id.is_none()
                    && intent.cross_team_notice_id.is_none()
                    && intent.state == WorkIntentState::Queued
            })
        });
        if !valid {
            return CommitResult::Rejected;
        }
        let run_ids = intent_ids
            .iter()
            .filter_map(|intent_id| state.intents.get(intent_id)?.team_run_id.clone())
            .collect::<BTreeSet<_>>();
        for intent_id in intent_ids {
            if let Some(intent) = state.intents.get_mut(intent_id) {
                intent.state = WorkIntentState::Completed;
            }
            if let Some(slot) = state.slots.get_mut(slot_id) {
                slot.remove_queued(intent_id);
            }
        }
        let summaries = Self::run_summaries_locked(&state, run_ids);
        drop(state);
        self.publish_run_summaries(summaries);
        CommitResult::Committed
    }

    pub(crate) fn pause_slot(&self, slot_id: &str) -> PauseWorkResult {
        let mut state = self.lock_state();
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(TeamRunTargetRole::Teammate));
        slot.paused = true;
        let cancel_target = slot
            .active
            .as_mut()
            .and_then(|a| a.request_stop(StopIntent::Cancel).then_some(a))
            .map(|active| BatchCancelTarget {
                batch: active.batch.clone(),
                turn_id: active.turn_id.clone(),
            });
        let snapshot = Self::slot_snapshot_locked(&state, slot_id).expect("paused slot exists");
        drop(state);
        self.publish_slot_work_snapshot(Some(snapshot.clone()));
        PauseWorkResult {
            cancel_target,
            slot: snapshot,
        }
    }

    pub(crate) fn set_runtime_constraint(
        &self,
        slot_id: &str,
        constraint: RuntimeConstraint,
    ) -> RuntimeConstraintUpdate {
        self.set_runtime_constraint_inner(slot_id, constraint, false).0
    }

    pub(crate) fn set_runtime_constraint_for_settlement(
        &self,
        slot_id: &str,
        constraint: RuntimeConstraint,
    ) -> (RuntimeConstraintUpdate, Option<TerminalSettlementGuard>) {
        self.set_runtime_constraint_inner(slot_id, constraint, true)
    }

    fn set_runtime_constraint_inner(
        &self,
        slot_id: &str,
        constraint: RuntimeConstraint,
        track_settlement: bool,
    ) -> (RuntimeConstraintUpdate, Option<TerminalSettlementGuard>) {
        let mut state = self.lock_state();
        // `🔴 #10`: once this generation is stopped, clamp any stale write-back (such
        // as `publish_runtime_constraint` racing `try_stop_if_idle`) to `SessionStopped`!
        let constraint = if state.stopped {
            RuntimeConstraint::SessionStopped
        } else {
            constraint
        };
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(TeamRunTargetRole::Teammate));
        slot.runtime_constraint = constraint.clone();

        let mut terminal_message_ids = Vec::new();
        let mut affected_run_ids = BTreeSet::new();
        let mut settlement_guard = None;
        if matches!(constraint, RuntimeConstraint::SessionStopped)
            || (slot.context_reset.is_none() && matches!(constraint, RuntimeConstraint::Failed { .. }))
        {
            let intent_ids = state
                .intents
                .values()
                .filter(|intent| intent.slot_id == slot_id && !intent.state.is_terminal())
                .map(|intent| intent.intent_id.clone())
                .collect::<Vec<_>>();
            let classification = match constraint {
                RuntimeConstraint::Failed { classification, .. } => classification,
                RuntimeConstraint::SessionStopped => "session_stopped",
                _ => unreachable!(),
            };
            let mut requeue_background = Vec::new();
            for intent_id in intent_ids {
                let intent = state.intents.get_mut(&intent_id).expect("selected intent exists");
                if intent.team_run_id.is_none() && !matches!(constraint, RuntimeConstraint::SessionStopped) {
                    intent.state = WorkIntentState::Queued;
                    requeue_background.push((intent.priority, intent_id));
                    continue;
                }
                if let Some(team_run_id) = &intent.team_run_id {
                    affected_run_ids.insert(team_run_id.clone());
                }
                if let Some(message_id) = &intent.mailbox_message_id {
                    terminal_message_ids.push(message_id.clone());
                }
                intent.state = if matches!(constraint, RuntimeConstraint::SessionStopped) {
                    WorkIntentState::Cancelled { classification }
                } else {
                    WorkIntentState::Failed { classification }
                };
            }
            let slot = state.slots.get_mut(slot_id).expect("constrained slot exists");
            slot.foreground.clear();
            slot.directed.clear();
            slot.control.clear();
            slot.background.clear();
            slot.active = None;
            if matches!(constraint, RuntimeConstraint::SessionStopped) {
                slot.settling_batches.clear();
                slot.context_reset = None;
            }
            for (priority, intent_id) in requeue_background {
                slot.queue_mut(priority).push_back(intent_id);
            }
            if !matches!(constraint, RuntimeConstraint::SessionStopped)
                && track_settlement
                && !terminal_message_ids.is_empty()
            {
                settlement_guard = Some(self.mint_settlement_guard(
                    &mut state,
                    Some(slot_id.to_owned()),
                    format!("runtime_constraint:{slot_id}"),
                ));
            }
        }
        let affected_run_summaries = affected_run_ids
            .iter()
            .map(|run_id| Self::run_summary_locked(&state, run_id))
            .collect::<Vec<_>>();
        let slot = Self::slot_snapshot_locked(&state, slot_id).expect("constrained slot exists");
        drop(state);
        self.publish_run_summaries(affected_run_summaries.clone());
        self.publish_slot_work_snapshot(Some(slot.clone()));
        (
            RuntimeConstraintUpdate {
                slot,
                terminal_message_ids,
                affected_run_summaries,
            },
            settlement_guard,
        )
    }

    /// Atomically blocks new work for a runtime restart.
    ///
    /// The active-work check and `Starting` transition share the coordinator
    /// state lock with [`Self::next`]. Therefore either an existing batch wins
    /// and the restart is rejected, or the restart gate wins and no new batch
    /// can be claimed until the runtime becomes ready again.
    pub(crate) fn begin_runtime_restart(&self, slot_id: &str) -> Result<RuntimeRestartGate, RuntimeRestartRejection> {
        self.begin_runtime_restart_inner(slot_id, false, false)
    }

    pub(crate) fn begin_mcp_runtime_restart(
        &self,
        slot_id: &str,
    ) -> Result<RuntimeRestartGate, RuntimeRestartRejection> {
        self.begin_runtime_restart_inner(slot_id, true, false)
    }

    pub(crate) fn begin_driver_switch(
        &self,
        slot_id: &str,
        interrupt: bool,
    ) -> Result<RuntimeRestartGate, RuntimeRestartRejection> {
        self.begin_runtime_restart_inner(slot_id, true, interrupt)
    }

    pub(crate) fn driver_switch_settled(&self, slot_id: &str) -> bool {
        let state = self.lock_state();
        !Self::has_active_settlement(&state, slot_id)
            && state
                .slots
                .get(slot_id)
                .is_none_or(|s| s.active.is_none() && s.settling_batches.is_empty())
    }

    fn begin_runtime_restart_inner(
        &self,
        slot_id: &str,
        allow_queued: bool,
        interrupt: bool,
    ) -> Result<RuntimeRestartGate, RuntimeRestartRejection> {
        let mut state = self.lock_state();
        if state.stopped {
            return Err(RuntimeRestartRejection::SessionStopped);
        }
        let enqueuing = state
            .enqueue_leases
            .values()
            .any(|entry| entry.lease.slot_id == slot_id);
        let settling = Self::has_active_settlement(&state, slot_id);
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(TeamRunTargetRole::Teammate));
        if slot.context_reset.is_some()
            || slot.runtime_restart.is_some()
            || (!interrupt && (slot.active.is_some() || settling || !slot.settling_batches.is_empty()))
            || (!allow_queued && (enqueuing || slot.queued_ids().next().is_some()))
        {
            return Err(RuntimeRestartRejection::Busy);
        }
        match slot.runtime_constraint {
            RuntimeConstraint::Removing { .. } => return Err(RuntimeRestartRejection::Removing),
            RuntimeConstraint::SessionStopped => return Err(RuntimeRestartRejection::SessionStopped),
            RuntimeConstraint::Ready | RuntimeConstraint::Starting { .. } | RuntimeConstraint::Failed { .. } => {}
        }
        let previous_constraint = slot.runtime_constraint.clone();
        state.next_operation_id = state.next_operation_id.saturating_add(1);
        let operation_id = state.next_operation_id;
        let slot = state.slots.get_mut(slot_id).expect("restart-gated slot exists");
        slot.runtime_restart = Some(operation_id);
        slot.runtime_constraint = RuntimeConstraint::Starting { operation_id };
        let snapshot = Self::slot_snapshot_locked(&state, slot_id);
        drop(state);
        self.publish_slot_work_snapshot(snapshot);
        Ok(RuntimeRestartGate {
            operation_id,
            previous_constraint,
        })
    }

    pub(crate) fn request_mcp_refresh(&self, slot_id: &str, fingerprint: &str) -> McpRefreshDisposition {
        let mut state = self.lock_state();
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(TeamRunTargetRole::Teammate));
        if slot.applied_mcp_fingerprint.as_deref() == Some(fingerprint)
            || slot.pending_mcp_fingerprint.as_deref() == Some(fingerprint)
        {
            return McpRefreshDisposition::Unchanged;
        }
        if slot.context_reset.is_some()
            || slot.mcp_refresh_in_progress
            || slot.active.is_some()
            || slot.queued_ids().next().is_some()
            || !matches!(slot.runtime_constraint, RuntimeConstraint::Ready)
        {
            slot.pending_mcp_fingerprint = Some(fingerprint.to_owned());
            return McpRefreshDisposition::Deferred;
        }
        McpRefreshDisposition::RestartNow
    }

    pub(crate) fn defer_mcp_refresh(&self, slot_id: &str, fingerprint: &str) {
        let mut state = self.lock_state();
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(TeamRunTargetRole::Teammate));
        if slot.applied_mcp_fingerprint.as_deref() != Some(fingerprint) {
            slot.pending_mcp_fingerprint = Some(fingerprint.to_owned());
        }
    }

    pub(crate) fn mcp_refresh_in_progress(&self, slot_id: &str) -> bool {
        self.lock_state()
            .slots
            .get(slot_id)
            .is_some_and(|slot| slot.mcp_refresh_in_progress)
    }

    pub(crate) fn require_team_tools_refresh(&self, slot_id: &str) {
        let mut state = self.lock_state();
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(TeamRunTargetRole::Teammate));
        slot.pending_team_tools_refresh = true;
    }

    pub(crate) fn claim_pending_mcp_refresh(&self, slot_id: &str, ready: bool) -> Option<McpRefreshClaim> {
        let mut state = self.lock_state();
        let slot = state.slots.get_mut(slot_id)?;
        if slot.context_reset.is_some()
            || slot.runtime_restart.is_some()
            || slot.active.is_some()
            || slot.mcp_refresh_in_progress
        {
            return None;
        }
        let fingerprint = slot.pending_mcp_fingerprint.clone();
        let refresh_team_tools = ready && slot.pending_team_tools_refresh && slot.queued_ids().next().is_some();
        if fingerprint.is_none() && !refresh_team_tools {
            return None;
        }
        let includes_team_tools = std::mem::take(&mut slot.pending_team_tools_refresh);
        slot.mcp_refresh_in_progress = true;
        Some(McpRefreshClaim {
            fingerprint,
            includes_team_tools,
        })
    }

    pub(crate) fn complete_mcp_refresh(&self, slot_id: &str, fingerprint: &str) {
        let mut state = self.lock_state();
        let Some(slot) = state.slots.get_mut(slot_id) else {
            return;
        };
        slot.applied_mcp_fingerprint = Some(fingerprint.to_owned());
        if slot.pending_mcp_fingerprint.as_deref() == Some(fingerprint) {
            slot.pending_mcp_fingerprint = None;
        }
    }

    pub(crate) fn finish_mcp_refresh_claim(&self, slot_id: &str, claim: McpRefreshClaim, succeeded: bool) {
        let mut state = self.lock_state();
        let Some(slot) = state.slots.get_mut(slot_id) else {
            return;
        };
        if succeeded && slot.pending_mcp_fingerprint == claim.fingerprint {
            slot.pending_mcp_fingerprint = None;
        }
        if !succeeded && claim.fingerprint.is_some() && claim.includes_team_tools {
            slot.pending_team_tools_refresh = true;
        }
        slot.mcp_refresh_in_progress = false;
    }

    /// Roll back an unused restart gate without overwriting a newer runtime
    /// transition that may have taken ownership of the slot.
    pub(crate) fn abort_runtime_restart(&self, slot_id: &str, gate: &RuntimeRestartGate) {
        let mut state = self.lock_state();
        let Some(slot) = state.slots.get_mut(slot_id) else {
            return;
        };
        if slot.runtime_restart != Some(gate.operation_id) {
            return;
        }
        slot.runtime_restart = None;
        if slot.runtime_constraint
            != (RuntimeConstraint::Starting {
                operation_id: gate.operation_id,
            })
        {
            return;
        }
        slot.runtime_constraint = gate.previous_constraint.clone();
        let snapshot = Self::slot_snapshot_locked(&state, slot_id);
        drop(state);
        self.publish_slot_work_snapshot(snapshot);
    }

    pub(crate) fn finish_runtime_restart(&self, slot_id: &str, gate: &RuntimeRestartGate) {
        let mut state = self.lock_state();
        if let Some(slot) = state.slots.get_mut(slot_id)
            && slot.runtime_restart == Some(gate.operation_id)
        {
            slot.runtime_restart = None;
        }
    }

    #[allow(dead_code)]
    pub(crate) fn remove_slot(&self, slot_id: &str) -> RemoveWorkResult {
        self.remove_slot_inner(slot_id, false).0
    }

    pub(crate) fn remove_slot_for_settlement(
        &self,
        slot_id: &str,
    ) -> (RemoveWorkResult, Option<TerminalSettlementGuard>) {
        self.remove_slot_inner(slot_id, true)
    }

    fn remove_slot_inner(
        &self,
        slot_id: &str,
        track_settlement: bool,
    ) -> (RemoveWorkResult, Option<TerminalSettlementGuard>) {
        let mut state = self.lock_state();
        let cancel_target = state
            .slots
            .get(slot_id)
            .and_then(|slot| slot.active.as_ref())
            .map(|active| BatchCancelTarget {
                batch: active.batch.clone(),
                turn_id: active.turn_id.clone(),
            });
        let mut intent_ids = state
            .slots
            .get(slot_id)
            .into_iter()
            .flat_map(|slot| {
                slot.active
                    .iter()
                    .flat_map(|active| active.batch.intent_ids.iter())
                    .chain(slot.queued_ids())
            })
            .cloned()
            .collect::<Vec<_>>();
        let already_ordered = intent_ids.iter().cloned().collect::<HashSet<_>>();
        let mut remaining = state
            .intents
            .values()
            .filter(|intent| {
                intent.slot_id == slot_id && !intent.state.is_terminal() && !already_ordered.contains(&intent.intent_id)
            })
            .collect::<Vec<_>>();
        remaining.sort_by_key(|intent| (intent.created_at_ms, intent.intent_id.as_str()));
        intent_ids.extend(remaining.into_iter().map(|intent| intent.intent_id.clone()));
        let mut terminal_message_ids = Vec::new();
        let mut affected_run_ids = BTreeSet::new();
        for intent_id in intent_ids {
            let intent = state.intents.get_mut(&intent_id).expect("selected intent exists");
            if let Some(message_id) = &intent.mailbox_message_id {
                terminal_message_ids.push(message_id.clone());
            }
            if let Some(team_run_id) = &intent.team_run_id {
                affected_run_ids.insert(team_run_id.clone());
            }
            intent.state = WorkIntentState::Cancelled {
                classification: "slot_removed",
            };
        }
        if let Some(slot) = state.slots.get_mut(slot_id) {
            slot.foreground.clear();
            slot.directed.clear();
            slot.control.clear();
            slot.background.clear();
            slot.active = None;
            // `R10`: DO NOT clear `slot.settling_batches` or other active settlement
            // tokens here! Any concurrently settling batch on this slot retains its
            // own token/entry until its owner completes mark-read & notifications.
            slot.context_reset = None;
            slot.runtime_restart = None;
            slot.removed = true;
        }
        let settlement_guard = if track_settlement && !state.stopped {
            Some(self.mint_settlement_guard(&mut state, Some(slot_id.to_owned()), format!("remove_slot:{slot_id}")))
        } else {
            None
        };
        let affected_run_summaries = affected_run_ids
            .iter()
            .map(|run_id| Self::run_summary_locked(&state, run_id))
            .collect::<Vec<_>>();
        drop(state);
        self.publish_run_summaries(affected_run_summaries.clone());
        (
            RemoveWorkResult {
                cancel_target,
                terminal_message_ids,
                affected_run_summaries,
            },
            settlement_guard,
        )
    }

    pub(crate) fn stop(&self) -> Vec<RunWorkSummary> {
        let mut state = self.lock_state();
        state.stopped = true;
        state.active_settlements.clear();
        let run_ids = Self::all_run_ids(&state);
        for intent in state.intents.values_mut().filter(|intent| !intent.state.is_terminal()) {
            intent.state = WorkIntentState::Cancelled {
                classification: "session_stopped",
            };
        }
        for slot in state.slots.values_mut() {
            slot.foreground.clear();
            slot.directed.clear();
            slot.control.clear();
            slot.background.clear();
            slot.active = None;
            slot.settling_batches.clear();
            slot.context_reset = None;
            slot.runtime_restart = None;
            slot.runtime_constraint = RuntimeConstraint::SessionStopped;
        }
        state.enqueue_leases.clear();
        let summaries = run_ids
            .iter()
            .map(|run_id| Self::run_summary_locked(&state, run_id))
            .collect::<Vec<_>>();
        drop(state);
        self.publish_run_summaries(summaries.clone());
        summaries
    }

    /// Decrement/remove a batch's entry from `settling_batches` once durable mailbox mark-read completes (`R1`/`R6`/`R10`).
    pub(crate) fn clear_settling_batch(&self, slot_id: &str, batch_id: &str) {
        let mut state = self.lock_state();
        if let Some(slot) = state.slots.get_mut(slot_id)
            && let Some(count) = slot.settling_batches.get_mut(batch_id)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                slot.settling_batches.remove(batch_id);
            }
        }
    }

    /// Set or clear a settling batch id explicitly (used by settlement/reset gates and tests).
    #[allow(dead_code)]
    pub(crate) fn set_settling_batch_id(&self, slot_id: &str, batch_id: Option<String>) {
        let mut state = self.lock_state();
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(TeamRunTargetRole::Teammate));
        match batch_id {
            Some(id) => {
                slot.settling_batches.insert(id, 1);
            }
            None => {
                slot.settling_batches.clear();
            }
        }
    }

    pub(crate) fn begin_context_reset(
        &self,
        slot_id: &str,
        role: TeamRunTargetRole,
        gate: &ContextResetGate,
        resume: bool,
    ) -> Result<(), RuntimeRestartRejection> {
        let mut state = self.lock_state();
        if state.stopped {
            return Err(RuntimeRestartRejection::SessionStopped);
        }
        let busy = Self::reset_busy(&state, slot_id, None, true);
        let slot = state
            .slots
            .entry(slot_id.to_owned())
            .or_insert_with(|| SlotState::new(role));
        if slot.removed || matches!(slot.runtime_constraint, RuntimeConstraint::Removing { .. }) {
            return Err(RuntimeRestartRejection::Removing);
        }
        if resume
            && slot
                .context_reset
                .as_ref()
                .is_some_and(|current| current.request_id == gate.request_id)
        {
            return Ok(());
        }
        if busy {
            return Err(RuntimeRestartRejection::Busy);
        }
        slot.context_reset = Some(gate.clone());
        Ok(())
    }

    pub(crate) fn cross_team_paused(&self, id: &str) -> bool {
        self.lock_state().slots.get(id).is_some_and(|slot| slot.paused)
    }

    pub(crate) fn context_reset_busy(&self, slot_id: &str) -> bool {
        Self::context_reset_busy_locked(&self.lock_state(), slot_id)
    }

    fn context_reset_busy_locked(state: &CoordinatorState, slot_id: &str) -> bool {
        Self::busy_except_gate(state, slot_id, None)
    }

    pub(crate) fn busy_for_idle_reset(&self, agents: &[crate::types::TeamAgent], gate: Option<&str>) -> bool {
        let state = self.lock_state();
        state.stopped
            || agents.iter().any(|agent| {
                Self::busy_except_gate(
                    &state,
                    &agent.slot_id,
                    if agent.role == crate::types::TeammateRole::Lead {
                        gate
                    } else {
                        None
                    },
                )
            })
    }

    fn busy_except_gate(state: &CoordinatorState, slot_id: &str, gate: Option<&str>) -> bool {
        Self::reset_busy(state, slot_id, gate, false)
    }

    fn reset_busy(state: &CoordinatorState, slot_id: &str, gate: Option<&str>, allow_paused_queue: bool) -> bool {
        state.slots.get(slot_id).is_some_and(|slot| {
            slot.context_reset
                .as_ref()
                .is_some_and(|g| Some(g.request_id.as_str()) != gate)
                || slot.runtime_restart.is_some()
                || slot.active.is_some()
                || !slot.settling_batches.is_empty()
                || slot.mcp_refresh_in_progress
                || (!(allow_paused_queue && slot.paused) && slot.queued_ids().next().is_some())
        }) || Self::has_active_settlement(state, slot_id)
            || state
                .enqueue_leases
                .values()
                .any(|entry| entry.lease.slot_id == slot_id)
    }

    fn has_active_settlement(state: &CoordinatorState, slot_id: &str) -> bool {
        state
            .active_settlements
            .values()
            .any(|entry| entry.slot_id.as_deref().is_none_or(|target| target == slot_id))
    }

    pub(crate) fn context_reset_gate(&self, slot_id: &str) -> Option<ContextResetGate> {
        self.lock_state().slots.get(slot_id)?.context_reset.clone()
    }

    pub(crate) fn replace_pending_handoff(
        &self,
        slot_id: &str,
        request_id: &str,
        file: Arc<VerifiedHandoffFile>,
    ) -> bool {
        let mut state = self.lock_state();
        let Some(gate) = state
            .slots
            .get_mut(slot_id)
            .and_then(|slot| slot.context_reset.as_mut())
        else {
            return false;
        };
        if gate.request_id != request_id {
            return false;
        }
        gate.handoff = Some(file);
        true
    }

    /// Older durable rows precede newly queued background work in the same
    /// lane. A directed or foreground enqueue keeps its original priority.
    pub(crate) fn seed_context_reset_mailbox(
        &self,
        slot_id: &str,
        request_id: &str,
        role: TeamRunTargetRole,
        unread_ids: &[String],
    ) {
        let mut state = self.lock_state();
        if state
            .slots
            .get(slot_id)
            .and_then(|slot| slot.context_reset.as_ref())
            .is_none_or(|gate| gate.request_id != request_id)
        {
            return;
        }
        for message_id in unread_ids.iter().rev() {
            if state.intents.values().any(|intent| {
                intent.slot_id == slot_id
                    && intent.mailbox_message_id.as_ref() == Some(message_id)
                    && !intent.state.is_terminal()
            }) {
                continue;
            }
            let intent_id = generate_id();
            state.intents.insert(
                intent_id.clone(),
                WorkIntent {
                    intent_id: intent_id.clone(),
                    session_generation: self.session_generation.clone(),
                    slot_id: slot_id.to_owned(),
                    role: role.clone(),
                    source: WorkSource::RecoveryDrain,
                    priority: WorkPriority::Background,
                    cross_team_notice_id: None,
                    mailbox_message_id: Some(message_id.clone()),
                    team_run_id: None,
                    created_at_ms: now_ms(),
                    state: WorkIntentState::Queued,
                },
            );
            state
                .slots
                .get_mut(slot_id)
                .expect("reset slot exists")
                .background
                .push_front(intent_id);
        }
    }

    pub(crate) fn release_context_reset(&self, slot_id: &str, request_id: &str) {
        self.finish_context_reset(slot_id, request_id, false);
    }
    pub(crate) fn finish_context_reset(&self, slot_id: &str, request_id: &str, success: bool) {
        let mut state = self.lock_state();
        if let Some(slot) = state.slots.get_mut(slot_id)
            && let Some(gate) = slot.context_reset.take_if(|gate| gate.request_id == request_id)
        {
            if !success {
                return;
            }
            let resumed = gate.resume_paused && slot.paused;
            let cleared = slot
                .last_turn_end
                .as_mut()
                .and_then(|end| end.reset_deferred.take())
                .is_some();
            if resumed {
                slot.paused = false;
            }
            if resumed || cleared {
                let snapshot = Self::slot_snapshot_locked(&state, slot_id);
                drop(state);
                self.publish_slot_work_snapshot(snapshot);
            }
        }
    }

    /// Closed-loop R6 / M-R4: atomically re-verify under the coordinator mutex on
    /// `expected_generation` that EVERY slot has no `active` batch, no work in any
    /// of the 4 priority queues (including mailbox-less pure signals), no uncommitted
    /// `enqueue_leases` (`pending_enqueues`), no `settling_batch_id`, no
    /// `pending_handoff_first_turn`, and no in-progress MCP refresh; if and only if
    /// all are clear, transition all slots to `RuntimeConstraint::SessionStopped`
    /// before releasing the lock so no concurrent `acquire_enqueue` can slip into
    /// the retiring generation.
    #[allow(dead_code)]
    pub(crate) fn try_stop_if_idle(
        &self,
        expected_generation: &str,
    ) -> Result<Vec<RunWorkSummary>, IdleStopBusyReason> {
        self.try_stop_if_idle_with(expected_generation, || true)
    }

    pub(crate) fn try_stop_if_idle_with<F>(
        &self,
        expected_generation: &str,
        extra_idle_check: F,
    ) -> Result<Vec<RunWorkSummary>, IdleStopBusyReason>
    where
        F: FnOnce() -> bool,
    {
        let mut state = self.lock_state();
        if self.session_generation != expected_generation {
            return Err(IdleStopBusyReason::GenerationMismatch);
        }
        if !state.enqueue_leases.is_empty() {
            return Err(IdleStopBusyReason::PendingEnqueues {
                count: state.enqueue_leases.len(),
            });
        }
        if let Some((_, entry)) = state.active_settlements.iter().next() {
            return Err(IdleStopBusyReason::SettlingBatch {
                slot_id: entry.slot_id.clone().unwrap_or_else(|| "*".to_owned()),
                batch_id: entry.label.clone(),
            });
        }
        for (slot_id, slot) in &state.slots {
            if slot.runtime_restart.is_some() {
                return Err(IdleStopBusyReason::MemberRuntimeActive);
            }
            if slot.active.is_some() {
                return Err(IdleStopBusyReason::ActiveBatch {
                    slot_id: slot_id.clone(),
                });
            }
            if let Some((batch_id, _)) = slot.settling_batches.iter().next() {
                return Err(IdleStopBusyReason::SettlingBatch {
                    slot_id: slot_id.clone(),
                    batch_id: batch_id.clone(),
                });
            }
            if slot.context_reset.is_some() {
                return Err(IdleStopBusyReason::PendingHandoffFirstTurn {
                    slot_id: slot_id.clone(),
                });
            }
            if slot.mcp_refresh_in_progress {
                return Err(IdleStopBusyReason::McpRefreshInProgress {
                    slot_id: slot_id.clone(),
                });
            }
            for priority in [
                WorkPriority::Foreground,
                WorkPriority::Control,
                WorkPriority::Directed,
                WorkPriority::Background,
            ] {
                if let Some(head_id) = slot.queue(priority).front() {
                    let pure_signal = state.intents.get(head_id).is_some_and(|intent| {
                        intent.mailbox_message_id.is_none() && intent.cross_team_notice_id.is_none()
                    });
                    return Err(IdleStopBusyReason::QueuedWork {
                        slot_id: slot_id.clone(),
                        priority,
                        pure_signal,
                    });
                }
            }
        }
        if state.intents.values().any(|intent| !intent.state.is_terminal()) {
            return Err(IdleStopBusyReason::NonTerminalIntent);
        }
        // `🔴 #9`: evaluate caller-supplied member runtime / background-task / active-lease
        // predicate WHILE STILL HOLDING `state` mutex so no race window exists between
        // checking member liveness and irreversibly sealing `state.stopped = true`!
        if !extra_idle_check() {
            return Err(IdleStopBusyReason::MemberRuntimeActive);
        }

        state.stopped = true;
        let run_ids = Self::all_run_ids(&state);
        for slot in state.slots.values_mut() {
            slot.runtime_constraint = RuntimeConstraint::SessionStopped;
        }
        let summaries = run_ids
            .iter()
            .map(|run_id| Self::run_summary_locked(&state, run_id))
            .collect::<Vec<_>>();
        drop(state);
        self.publish_run_summaries(summaries.clone());
        Ok(summaries)
    }

    pub(crate) fn slot_snapshot(&self, slot_id: &str) -> Option<SlotWorkSnapshot> {
        Self::slot_snapshot_locked(&self.lock_state(), slot_id)
    }

    pub(crate) fn snapshot(&self) -> CoordinatorSnapshot {
        let state = self.lock_state();
        let slots = state
            .slots
            .keys()
            .filter_map(|slot_id| Self::slot_snapshot_locked(&state, slot_id))
            .collect();
        let active_run_summary = Self::all_run_ids(&state)
            .into_iter()
            .map(|run_id| Self::run_summary_locked(&state, &run_id))
            .find(|summary| {
                summary.queued_intent_count > 0
                    || summary.starting_batch_count > 0
                    || summary.running_batch_count > 0
                    || summary.active_enqueue_lease_count > 0
                    || summary.paused_intent_count > 0
            });
        CoordinatorSnapshot {
            session_generation: self.session_generation.clone(),
            slots,
            active_run_summary,
        }
    }

    #[cfg(test)]
    pub(super) fn intents_for_slot(&self, slot_id: &str) -> Vec<WorkIntent> {
        let state = self.lock_state();
        let mut intents = state
            .intents
            .values()
            .filter(|intent| intent.slot_id == slot_id)
            .cloned()
            .collect::<Vec<_>>();
        intents.sort_by_key(|intent| intent.created_at_ms);
        intents
    }

    /// Retire the current batch: mark its intents terminal, release the slot, and
    /// publish the resulting snapshots.
    ///
    /// `delivery` decides what happens to the per-message delivery retry counters,
    /// which is the ONLY thing that differs between a batch that ended cleanly and
    /// one that failed.
    fn terminalize_batch(
        &self,
        mut state: std::sync::MutexGuard<'_, CoordinatorState>,
        batch: &WorkBatch,
        terminal_state: WorkIntentState,
        classification: &'static str,
        delivery: DeliveryOutcome,
        track_settlement: bool,
    ) -> (BatchFailureResult, Option<TerminalSettlementGuard>) {
        if !self.is_current_batch(&state, batch) {
            self.log_stale_batch(batch, "terminalize_batch");
            return (
                BatchFailureResult {
                    commit_result: CommitResult::StaleOwner,
                    exhausted_message_ids: Vec::new(),
                },
                None,
            );
        }
        for intent_id in &batch.intent_ids {
            if let Some(intent) = state.intents.get_mut(intent_id) {
                intent.state = terminal_state.clone();
            }
        }
        let slot = state.slots.get_mut(&batch.slot_id).expect("current batch slot exists");
        slot.active = None;
        let mut exhausted_message_ids = Vec::new();
        match delivery {
            DeliveryOutcome::NotFailed => {
                for message_id in &batch.mailbox_message_ids {
                    slot.delivery_failure_counts.remove(message_id);
                }
            }
            DeliveryOutcome::Failed(attempts) => {
                if attempts.stop_delivery_replay && batch.mailbox_message_ids.is_empty() {
                    slot.paused = true;
                }
                // Only messages this batch actually tried to deliver count toward
                // the retry limit. Rows merely observed through
                // `team_read_messages` were never a delivery attempt, so they keep
                // their counter and stay unread — they accrue failures later if a
                // batch genuinely claims and fails to deliver them.
                for message_id in &batch.mailbox_message_ids {
                    let failure_count = slot.delivery_failure_counts.entry(message_id.clone()).or_default();
                    *failure_count = if attempts.stop_delivery_replay {
                        MAX_MESSAGE_DELIVERY_FAILURES
                    } else {
                        failure_count.saturating_add(attempts.attempts_consumed.max(1))
                    };
                    if *failure_count >= MAX_MESSAGE_DELIVERY_FAILURES {
                        exhausted_message_ids.push(message_id.clone());
                    }
                }
                if !exhausted_message_ids.is_empty() {
                    slot.paused = true;
                    // `B12` + `R10`: keep `settling_batches` populated until the caller
                    // finishes `mailbox.mark_read_batch` + leader exhaustion notification
                    // and calls `clear_settling_batch`, alongside the per-call token guard.
                    *slot.settling_batches.entry(batch.batch_id.clone()).or_insert(0) += 1;
                }
            }
        }
        let settlement_guard = track_settlement
            .then(|| self.mint_settlement_guard(&mut state, Some(batch.slot_id.clone()), batch.batch_id.clone()));
        let slot_snapshot = Self::slot_snapshot_locked(&state, &batch.slot_id);
        let summaries = Self::run_summaries_locked(&state, batch.team_run_ids.iter().cloned());
        drop(state);
        self.publish_run_summaries(summaries);
        self.publish_slot_work_snapshot(slot_snapshot);
        info!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            slot_id = %batch.slot_id,
            batch_id = %batch.batch_id,
            operation_id = batch.operation_id,
            classification,
            exhausted_message_count = exhausted_message_ids.len(),
            "team work batch terminal"
        );
        (
            BatchFailureResult {
                commit_result: CommitResult::Committed,
                exhausted_message_ids,
            },
            settlement_guard,
        )
    }

    fn validate_enqueue_constraint(slot_id: &str, slot: &SlotState) -> Result<(), TeamError> {
        if slot.removed {
            return Err(TeamError::InvalidRequest(format!("Team slot was removed: {slot_id}")));
        }
        match slot.runtime_constraint {
            RuntimeConstraint::Failed { .. } if slot.context_reset.is_some() => Ok(()),
            RuntimeConstraint::Ready | RuntimeConstraint::Starting { .. } => Ok(()),
            RuntimeConstraint::Failed { classification, .. } => Err(TeamError::InvalidRequest(format!(
                "Team slot runtime failed ({classification}): {slot_id}"
            ))),
            RuntimeConstraint::Removing { .. } => Err(TeamError::InvalidRequest(format!(
                "Team slot is being removed: {slot_id}"
            ))),
            RuntimeConstraint::SessionStopped => Err(TeamError::InvalidRequest(format!(
                "Team session stopped for slot: {slot_id}"
            ))),
        }
    }

    fn is_current_batch(&self, state: &CoordinatorState, batch: &WorkBatch) -> bool {
        batch.session_generation == self.session_generation
            && state
                .slots
                .get(&batch.slot_id)
                .and_then(|slot| slot.active.as_ref())
                .is_some_and(|active| {
                    active.batch.batch_id == batch.batch_id
                        && active.batch.operation_id == batch.operation_id
                        && active.batch.session_generation == batch.session_generation
                })
    }

    fn log_stale_batch(&self, batch: &WorkBatch, operation: &'static str) {
        warn!(
            team_id = %self.team_id,
            session_generation = %self.session_generation,
            submitted_generation = %batch.session_generation,
            slot_id = %batch.slot_id,
            batch_id = %batch.batch_id,
            operation_id = batch.operation_id,
            operation,
            "stale team work ownership rejected"
        );
    }
}
