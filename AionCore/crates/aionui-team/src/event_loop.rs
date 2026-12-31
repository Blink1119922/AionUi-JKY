use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use aionui_ai_agent::AgentStreamEvent;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use tokio::sync::{Notify, broadcast, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use aionui_api_types::{AgentErrorCode, TeamChildTurnPayload, TeamRunStatus};
use aionui_common::now_ms;

use crate::events::{TEAM_CHILD_TURN_CANCELLED_EVENT, TEAM_CHILD_TURN_COMPLETED_EVENT, TEAM_CHILD_TURN_STARTED_EVENT};
use crate::mailbox::Mailbox;
use crate::ports::{
    AgentTurnExecutionError, AgentTurnExecutionPort, AgentTurnRequest, AgentTurnSource, AgentTurnStarted,
    AgentTurnStartedCallback,
};
use crate::scheduler::TeammateManager;
use crate::session::{PrepareBatchResult, SettleSignal, TeamSession, WakeInput};
use crate::team_run::target_role_for;
use crate::types::{TeammateRole, TeammateStatus};
use crate::work_coordinator::{BatchFailureResult, StartCommitResult, WorkBatch};

pub struct EventLoopRegistry {
    notifiers: DashMap<String, Arc<Notify>>,
    handles: DashMap<String, JoinHandle<()>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    lifecycle: Mutex<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLoopRegistrationError {
    Duplicate,
    Stopped,
}

impl Default for EventLoopRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLoopRegistry {
    pub fn new() -> Self {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        Self {
            notifiers: DashMap::new(),
            handles: DashMap::new(),
            shutdown_tx,
            shutdown_rx,
            lifecycle: Mutex::new(false),
        }
    }

    pub fn has(&self, slot_id: &str) -> bool {
        self.notifiers.contains_key(slot_id)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.notifiers.len()
    }

    #[cfg(test)]
    pub(crate) fn register_notification_probe(&self, slot_id: &str) -> Arc<Notify> {
        let notify = Arc::new(Notify::new());
        assert!(self.notifiers.insert(slot_id.to_owned(), notify.clone()).is_none());
        notify
    }

    pub fn notify(&self, slot_id: &str) {
        if let Some(notify) = self.notifiers.get(slot_id) {
            notify.notify_one();
        }
    }

    pub fn spawn(&self, slot_id: &str, ctx: AgentLoopContext) -> Result<(), EventLoopRegistrationError> {
        let stopped = self.lock_lifecycle();
        if *stopped {
            return Err(EventLoopRegistrationError::Stopped);
        }
        let notify = Arc::new(Notify::new());
        match self.notifiers.entry(slot_id.to_owned()) {
            Entry::Occupied(_) => {
                debug!(
                    team_id = %ctx.team_id,
                    slot_id,
                    "agent event loop registration ignored because slot is already registered"
                );
                return Err(EventLoopRegistrationError::Duplicate);
            }
            Entry::Vacant(entry) => {
                entry.insert(notify.clone());
            }
        }
        let handle = tokio::spawn(run_event_loop(notify, self.shutdown_rx.clone(), ctx));
        self.handles.insert(slot_id.to_owned(), handle);
        Ok(())
    }

    pub fn remove(&self, slot_id: &str) {
        let _lifecycle = self.lock_lifecycle();
        self.notifiers.remove(slot_id);
        if let Some((_, handle)) = self.handles.remove(slot_id) {
            handle.abort();
        }
    }

    pub fn shutdown(&self) {
        let mut stopped = self.lock_lifecycle();
        if *stopped {
            return;
        }
        *stopped = true;
        let _ = self.shutdown_tx.send(true);
        for entry in self.handles.iter() {
            entry.value().abort();
        }
        self.handles.clear();
        self.notifiers.clear();
    }

    fn lock_lifecycle(&self) -> MutexGuard<'_, bool> {
        self.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct AgentLoopContext {
    pub team_id: String,
    pub slot_id: String,
    pub user_id: String,
    pub session: Arc<TeamSession>,
    pub scheduler: Arc<TeammateManager>,
    pub mailbox: Arc<Mailbox>,
    pub turn_port: Arc<dyn AgentTurnExecutionPort>,
    pub registry: Arc<EventLoopRegistry>,
}

fn is_retryable_start_skip(error: &AgentTurnExecutionError) -> bool {
    matches!(error, AgentTurnExecutionError::Skipped { reason } if reason.contains("already running"))
}

async fn run_event_loop(
    notify: Arc<Notify>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ctx: AgentLoopContext,
) {
    info!(
        team_id = %ctx.team_id,
        slot_id = %ctx.slot_id,
        "agent event loop started"
    );
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.wait_for(|stopped| *stopped) => return,
            _ = notify.notified() => {}
        }

        loop {
            if *shutdown_rx.borrow() {
                return;
            }
            match ctx.session.prepare_next_batch(&ctx.slot_id).await {
                Ok(PrepareBatchResult::Execute { batch, input }) => {
                    if execute_and_finalize(&ctx, *batch, input).await == ExecuteResult::WaitForSignal {
                        break;
                    }
                }
                Ok(PrepareBatchResult::SettleSignals { intent_ids }) => {
                    ctx.session.handle_signal_intents(&ctx.slot_id, &intent_ids).await;
                }
                Ok(
                    PrepareBatchResult::WaitingForCompletion
                    | PrepareBatchResult::Blocked
                    | PrepareBatchResult::Quiescent,
                ) => break,
                Err(error) => {
                    warn!(
                        team_id = %ctx.team_id,
                        slot_id = %ctx.slot_id,
                        error = %error,
                        "event loop reconcile failed"
                    );
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecuteResult {
    ContinueDraining,
    WaitForSignal,
}

#[derive(Default)]
struct TurnObservation {
    saw_session_not_found: bool,
    last_assistant_text: Option<String>,
}

#[derive(Default)]
struct TurnStream {
    observation: TurnObservation,
    current_text: String,
    lagged: bool,
}

impl TurnStream {
    fn close_text_segment(&mut self) {
        let segment = std::mem::take(&mut self.current_text);
        if !segment.trim().is_empty() {
            self.observation.last_assistant_text = Some(segment);
        }
    }

    fn observe(&mut self, event: AgentStreamEvent) -> bool {
        match event {
            AgentStreamEvent::Text(data) => self.current_text.push_str(&data.content),
            AgentStreamEvent::SegmentBreak
            | AgentStreamEvent::ToolCall(_)
            | AgentStreamEvent::AcpToolCall(_)
            | AgentStreamEvent::ToolGroup(_) => self.close_text_segment(),
            AgentStreamEvent::Error(error) => {
                self.observation.saw_session_not_found |= error.code == Some(AgentErrorCode::UserAgentSessionNotFound);
            }
            AgentStreamEvent::Finish(_) => return true,
            _ => {}
        }
        false
    }

    fn finish(mut self) -> TurnObservation {
        self.close_text_segment();
        if self.lagged {
            self.observation.last_assistant_text = None;
        }
        self.observation
    }
}

struct SessionNotFoundWatch {
    stop: oneshot::Sender<()>,
    task: JoinHandle<TurnObservation>,
}

impl SessionNotFoundWatch {
    fn spawn(mut events: broadcast::Receiver<AgentStreamEvent>) -> Self {
        let (stop, mut stopped) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut stream = TurnStream::default();
            loop {
                let event = tokio::select! {
                    _ = &mut stopped => {
                        // Drain events already sent by this turn without waiting
                        // on a task that may stay alive for future turns.
                        for _ in 0..events.len() {
                            match events.try_recv() {
                                Ok(event) => {
                                    if stream.observe(event) {
                                        break;
                                    }
                                }
                                Err(broadcast::error::TryRecvError::Lagged(_)) => stream.lagged = true,
                                Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => break,
                            }
                        }
                        break;
                    }
                    event = events.recv() => event,
                };
                match event {
                    Ok(event) => {
                        if stream.observe(event) {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => stream.lagged = true,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            stream.finish()
        });
        Self { stop, task }
    }

    async fn finish(self) -> TurnObservation {
        let _ = self.stop.send(());
        self.task.await.unwrap_or_default()
    }
}

fn is_session_not_found_failure(error: &AgentTurnExecutionError) -> bool {
    let AgentTurnExecutionError::Failed { reason } = error else {
        return false;
    };
    let reason = reason.to_ascii_lowercase();
    [
        "useragentsessionnotfound",
        "user_agent_session_not_found",
        "session not found",
        "thread not found",
        "no rollout found",
    ]
    .iter()
    .any(|needle| reason.contains(*needle))
}

async fn settle_role_prompt(
    ctx: &AgentLoopContext,
    input: &WakeInput,
    started: bool,
    succeeded: bool,
    saw_session_not_found: bool,
) {
    let post_turn_anchor = ctx.session.current_backend_session_anchor(&input.conversation_id).await;
    let anchor_changed = input
        .pre_turn_anchor_sid
        .as_deref()
        .is_some_and(|previous| post_turn_anchor.as_deref() != Some(previous));
    if saw_session_not_found
        || (!succeeded && (started || input.consumed_role_prompt))
        || (!input.consumed_role_prompt && anchor_changed)
    {
        let _ = ctx.scheduler.require_role_prompt(&ctx.slot_id).await;
    } else if succeeded && input.consumed_role_prompt {
        ctx.scheduler
            .record_role_prompt_delivery(&ctx.slot_id, post_turn_anchor)
            .await;
    }
}

async fn continue_after_turn_settlement(
    ctx: &AgentLoopContext,
    recorded_idle: bool,
    signal: Option<SettleSignal<'_>>,
    hold_lock: bool,
) -> ExecuteResult {
    if recorded_idle {
        if let Some(service) = ctx.session.upgrade_service()
            && let Err(error) = service.notify_deputy_yellow_at_idle(&ctx.session, &ctx.slot_id).await
        {
            warn!(team_id = %ctx.team_id, slot_id = %ctx.slot_id, error_kind = ?std::mem::discriminant(&error),
                  "could not notify lead about deputy compaction");
        }
        if let Some(signal) = signal
            && let Err(error) = ctx.session.enqueue_leader_settle_signal(&ctx.slot_id, signal).await
        {
            warn!(team_id = %ctx.team_id, slot_id = %ctx.slot_id, error = %error, "team settlement signal enqueue failed");
        }
    }
    if !hold_lock && ctx.session.maybe_spawn_auto_context_reset(&ctx.slot_id).await {
        ExecuteResult::WaitForSignal
    } else {
        ExecuteResult::ContinueDraining
    }
}

fn unlock_source<'a>(
    sources: &[crate::work_source::WorkSource],
    messages: impl Iterator<Item = (&'a str, &'a str)>,
) -> bool {
    use crate::work_source::WorkSource::*;
    let business = |(from, text): (&str, &str)| from == "user" && !text.trim_start().starts_with('/');
    let mut rows = messages.peekable();
    if sources.is_empty() || rows.peek().is_none() {
        return false;
    }
    if sources.iter().all(|s| *s == RecoveryDrain) {
        return rows.all(business);
    }
    sources
        .iter()
        .zip(rows)
        .any(|(s, row)| matches!(s, UserMessage | UserIntervention) && business(row))
}

#[test]
fn cross_team_only_lead_user_business_unlocks() {
    use crate::work_source::WorkSource::*;
    let check = |source, text: &str| unlock_source(&[source], [("user", text)].into_iter());
    for source in [UserMessage, UserIntervention, RecoveryDrain] {
        assert!(check(source, "continue"));
        assert!(!check(source, " /compact"));
    }
    for source in [LeadIntervention, UserCommand, CrossTeam, McpSendMessage] {
        assert!(!check(source, "continue"))
    }
    assert!(!unlock_source(
        &[RecoveryDrain, RecoveryDrain],
        [("user", "ok"), ("agent", "no")].into_iter()
    ));
}

async fn restore_rules(ctx: &AgentLoopContext, input: &mut WakeInput) {
    if let Some((epoch, marker)) = input.rules_delivery.take()
        && let Some(service) = ctx.session.upgrade_service()
        && let Err(error) = service
            .mutate_agent_context_governance(&ctx.user_id, &ctx.team_id, &ctx.slot_id, false, |_, _deputy, gov| {
                if gov.context_reset_epoch == epoch && gov.pending_rules_delivery.is_none() {
                    gov.pending_rules_delivery = Some(marker);
                }
            })
            .await
    {
        warn!(slot_id=%ctx.slot_id, %error, "failed to restore undelivered assistant rules");
    }
}

pub(crate) async fn await_lead_turn<T>(
    turn: impl Future<Output = T>,
    work: &crate::work_coordinator::SlotWorkCoordinator,
    batch: &WorkBatch,
) -> T {
    use tokio::time::{Duration, Instant, MissedTickBehavior, interval_at};

    const PERIOD: Duration = Duration::from_secs(30);
    let mut ticks = interval_at(Instant::now() + PERIOD, PERIOD);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
    tokio::pin!(turn);
    loop {
        tokio::select! {
            biased;
            result = &mut turn => return result,
            _ = ticks.tick() => work.poll_backlog(batch, now_ms()),
        }
    }
}

async fn execute_and_finalize(ctx: &AgentLoopContext, batch: WorkBatch, mut input: WakeInput) -> ExecuteResult {
    let turn_started_at_ms = now_ms();
    ctx.session.mirror_unread_to_conversation(&input).await;
    let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Working).await;
    if let Err(error) = ctx.session.record_batch_write_vendor(&ctx.slot_id).await {
        warn!(slot_id = %ctx.slot_id, error = %error, "failed to record task writer vendor");
    }

    let files = input
        .unread
        .iter()
        .filter_map(|message| message.files.as_ref())
        .flatten()
        .cloned()
        .collect();
    let unread_message_ids = input
        .unread
        .iter()
        .map(|message| message.id.clone())
        .collect::<Vec<_>>();
    let started_seen = Arc::new(AtomicBool::new(false));
    let coordinator = ctx.session.work_coordinator().clone();
    let cancellation_port = ctx.session.cancellation_port().clone();
    let user_id = ctx.user_id.clone();
    let conversation_id = input.conversation_id.clone();
    let callback_batch = batch.clone();
    let callback_started = started_seen.clone();
    let callback_emitter = ctx.session.team_event_emitter();
    let watch = Arc::new(Mutex::new(None::<SessionNotFoundWatch>));
    let callback_watch = Arc::clone(&watch);
    let task_manager = Arc::clone(ctx.session.task_manager());
    let service = ctx.session.upgrade_service();
    let unlock = input.agent_role == TeammateRole::Lead
        && unlock_source(
            &batch.sources,
            input
                .unread
                .iter()
                .map(|m| (m.from_agent_id.as_str(), m.content.as_str())),
        );
    let callback_team = ctx.team_id.clone();
    let on_started: AgentTurnStartedCallback = Arc::new(move |started: AgentTurnStarted| {
        let service = service.clone();
        let team = callback_team.clone();
        let coordinator = coordinator.clone();
        let cancellation_port = cancellation_port.clone();
        let user_id = user_id.clone();
        let conversation_id = conversation_id.clone();
        let batch = callback_batch.clone();
        let callback_started = callback_started.clone();
        let emitter = callback_emitter.clone();
        let watch = Arc::clone(&callback_watch);
        let task_manager = Arc::clone(&task_manager);
        Box::pin(async move {
            callback_started.store(true, Ordering::SeqCst);
            match coordinator.mark_started(&batch, &started.turn_id) {
                StartCommitResult::Accepted => {
                    if (unlock || batch.cross_team_notice_id.is_some())
                        && let Some(service) = service
                        && let Err(error) = service
                            .notice_started(&user_id, team, batch.batch_id.clone(), started.turn_id.clone(), unlock)
                            .await
                    {
                        warn!(?error, "cross-team start persistence failed");
                    }
                    if let Some(task) = task_manager.get_task(&started.conversation_id) {
                        let mut watch = watch.lock().unwrap_or_else(|error| error.into_inner());
                        if watch.is_none() {
                            *watch = Some(SessionNotFoundWatch::spawn(task.subscribe()));
                        }
                    }
                    if let Some(team_run_id) = started.team_run_id {
                        emitter.broadcast_child_turn(
                            TEAM_CHILD_TURN_STARTED_EVENT,
                            TeamChildTurnPayload {
                                team_id: emitter.team_id().to_owned(),
                                team_run_id,
                                slot_id: started.slot_id,
                                role: started.role,
                                conversation_id: started.conversation_id,
                                turn_id: started.turn_id,
                                status: TeamRunStatus::Running,
                                reason: None,
                                replacement_message_id: None,
                            },
                        );
                    }
                }
                StartCommitResult::CancelImmediately => {
                    if let Err(error) = cancellation_port
                        .cancel_agent_turn(&user_id, &conversation_id, &started.turn_id)
                        .await
                    {
                        warn!(
                            slot_id = %batch.slot_id,
                            batch_id = %batch.batch_id,
                            turn_id = %started.turn_id,
                            error = %error,
                            "late-start team batch cancellation failed"
                        );
                        coordinator.stop_failed(&batch);
                    }
                }
                StartCommitResult::StaleOwner => {}
            }
        })
    });
    let work = ctx.session.work_coordinator().clone();
    let deliverable_settled = work.deliverable_flag(&batch, turn_started_at_ms);
    let activity_batch = batch.clone();
    let request = AgentTurnRequest {
        deliverable_settled,
        on_activity: Arc::new(move |activity| work.update_activity(&activity_batch, activity)),
        team_run_id: batch.team_run_ids.first().cloned(),
        team_id: ctx.team_id.clone(),
        slot_id: ctx.slot_id.clone(),
        role: target_role_for(input.agent_role),
        conversation_id: input.conversation_id.clone(),
        user_id: ctx.user_id.clone(),
        content: std::mem::take(&mut input.first_message),
        files,
        source: AgentTurnSource::Mailbox {
            unread_count: unread_message_ids.len(),
            unread_message_ids,
        },
        on_started: Some(on_started),
        delivery_budget: aionui_common::DeliveryAttemptBudget {
            delivery_keys: batch.delivery_keys().to_vec(),
            prior_attempts: ctx.session.work_coordinator().prior_delivery_attempts(&batch),
        },
    };

    if let Some(id) = &batch.cross_team_notice_id {
        let accepted = if let Some(service) = ctx.session.upgrade_service() {
            service
                .begin_notice(
                    &ctx.session,
                    &ctx.slot_id,
                    id.clone(),
                    batch.batch_id.clone(),
                    &input.conversation_id,
                )
                .await
                .is_ok()
        } else {
            false
        };
        if !accepted {
            ctx.session
                .work_coordinator()
                .cancel_batch(&batch, "cross_team_not_dispatched");
            let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Idle).await;
            restore_rules(ctx, &mut input).await;
            settle_role_prompt(ctx, &input, false, false, false).await;
            return ExecuteResult::ContinueDraining;
        }
    }
    let lead = request.role == aionui_api_types::TeamRunTargetRole::Lead;
    let turn = ctx.turn_port.run_agent_turn(request);
    let result = if lead {
        await_lead_turn(turn, ctx.session.work_coordinator(), &batch).await
    } else {
        turn.await
    };
    if let Some(id) = &batch.cross_team_notice_id
        && let Some(service) = ctx.session.upgrade_service()
    {
        let retry = !started_seen.load(Ordering::SeqCst) && result.as_ref().is_err_and(is_retryable_start_skip);
        // Cancellation can return a completed status, and a stop can race a normal return.
        let work = ctx.session.work_coordinator();
        let failed = !result.as_ref().is_ok_and(|o| {
            o.status.is_success()
                && o.end_cause == aionui_common::TurnEndCause::Completed
                && work.is_active_batch(&batch, Some(&o.turn_id))
                && !work.stopping(&batch)
        });
        if let Err(error) = service
            .finish_notice(&ctx.user_id, id.clone(), batch.batch_id.clone(), retry, failed)
            .await
        {
            warn!(?error, "cross-team outcome persistence failed");
        }
    }
    if !result.as_ref().is_ok_and(|o| o.status.is_success()) {
        restore_rules(ctx, &mut input).await;
    }
    let watch = watch.lock().unwrap_or_else(|error| error.into_inner()).take();
    let observation = match watch {
        Some(watch) => watch.finish().await,
        None => TurnObservation::default(),
    };
    let started = started_seen.load(Ordering::SeqCst);
    settle_role_prompt(
        ctx,
        &input,
        started,
        result.as_ref().is_ok_and(|outcome| outcome.status.is_success()),
        observation.saw_session_not_found || result.as_ref().is_err_and(is_session_not_found_failure),
    )
    .await;

    // Persist the completed turn before releasing its coordinator ownership.
    // A queued fix can run before auto reset claims the slot.
    if started
        && input.agent_role == TeammateRole::Teammate
        && let Some(service) = ctx.session.upgrade_service()
        && let Err(error) = service
            .capture_auto_reset_turn(
                &ctx.session,
                &ctx.slot_id,
                turn_started_at_ms,
                observation.last_assistant_text.as_deref(),
            )
            .await
    {
        warn!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            error_kind = ?std::mem::discriminant(&error),
            "could not persist the team completion turn evidence"
        );
    }
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(_) if ctx.session.work_coordinator().stopping(&batch) => {
            let turn_id = ctx
                .session
                .work_coordinator()
                .slot_snapshot(&batch.slot_id)
                .and_then(|s| s.active_turn_id)
                .unwrap_or_default();
            crate::ports::AgentTurnOutcome {
                end_cause: aionui_common::TurnEndCause::UserCancelled,
                conversation_id: input.conversation_id.clone(),
                turn_id,
                status: crate::ports::AgentTurnStatus::Failed,
                runtime: None,
                delivery_attempts: Default::default(),
                compaction_delta: 0,
            }
        }
        Err(error) if !started_seen.load(Ordering::SeqCst) && is_retryable_start_skip(&error) => {
            if batch.cross_team_notice_id.is_some() {
                ctx.session.work_coordinator().cancel_batch(&batch, "cross_team_retry");
            } else {
                ctx.session.work_coordinator().retry_start(&batch, "already_running");
            }
            let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Idle).await;
            return ExecuteResult::WaitForSignal;
        }
        Err(error) => {
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                batch_id = %batch.batch_id,
                error = %error,
                "agent turn start failed"
            );
            let (failure, _settle_guard) = ctx.session.work_coordinator().fail_batch_for_settlement(
                &batch,
                "turn_start_failed",
                Default::default(),
            );
            finalize_failed_delivery(ctx, &input.conversation_id, &batch, &failure).await;
            let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Error).await;
            drop(_settle_guard);
            return continue_after_turn_settlement(ctx, false, None, false).await;
        }
    };

    ctx.session
        .record_turn_compaction(&ctx.slot_id, outcome.compaction_delta)
        .await;
    if started
        && outcome.status.is_success()
        && input.agent_role == TeammateRole::Teammate
        && let Some(service) = ctx.session.upgrade_service()
        && let Err(error) = service
            .capture_deputy_yellow_handoff(
                &ctx.session,
                &ctx.slot_id,
                turn_started_at_ms,
                observation.last_assistant_text.as_deref(),
            )
            .await
    {
        warn!(team_id = %ctx.team_id, slot_id = %ctx.slot_id, error_kind = ?std::mem::discriminant(&error),
              "could not capture deputy handoff candidate");
    }

    let signal = if input.agent_role == TeammateRole::Teammate {
        ctx.session.reserve_leader_settle_signal(&batch).await.unwrap_or_else(|error| {
            warn!(team_id = %ctx.team_id, slot_id = %ctx.slot_id, error = %error, "team settlement reservation failed");
            None
        })
    } else {
        None
    };
    let Some(settlement) = ctx.session.work_coordinator().settle_turn(
        &batch,
        &outcome.turn_id,
        outcome.end_cause,
        outcome.delivery_attempts,
    ) else {
        record_scheduler_idle(ctx).await;
        return ExecuteResult::ContinueDraining;
    };
    if settlement.hold_lock
        && let Some(service) = ctx.session.upgrade_service()
        && let Err(error) = service.hold_module_lock(&ctx.session, &ctx.slot_id).await
    {
        warn!(%error,"failed to persist manual context reset requirement");
    }
    let terminal_team_run_ids = if let Some(completion) = &settlement.completion {
        mark_message_ids_read(ctx, &input.conversation_id, &batch, &completion.ack_message_ids).await;
        &completion.team_run_ids
    } else {
        if let Some(failure) = &settlement.failure {
            finalize_failed_delivery(ctx, &input.conversation_id, &batch, failure).await;
            let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Error).await;
        }
        &batch.team_run_ids
    };
    if settlement.circuit_open
        && let Err(error) = ctx
            .session
            .notify_leader_child_interrupted(
                &ctx.slot_id,
                Some(format!(
                    "Agent {} paused after two consecutive stalled turns. Check delivery and reset context manually.",
                    ctx.slot_id
                )),
                "Repeated stalled turns",
            )
            .await
    {
        warn!(%error,"failed to notify leader about stalled turns");
    }
    let status = &settlement.status;
    let cancelled = *status == TeamRunStatus::Cancelled;
    if !outcome.turn_id.is_empty() {
        let emitter = ctx.session.team_event_emitter();
        for team_run_id in terminal_team_run_ids {
            emitter.broadcast_child_turn(
                if cancelled {
                    TEAM_CHILD_TURN_CANCELLED_EVENT
                } else {
                    TEAM_CHILD_TURN_COMPLETED_EVENT
                },
                TeamChildTurnPayload {
                    team_id: ctx.team_id.clone(),
                    team_run_id: team_run_id.clone(),
                    slot_id: ctx.slot_id.clone(),
                    role: target_role_for(input.agent_role),
                    conversation_id: outcome.conversation_id.clone(),
                    turn_id: outcome.turn_id.clone(),
                    status: status.clone(),
                    reason: settlement.interrupt.as_ref().and_then(|m| m.reason.clone()),
                    replacement_message_id: settlement.interrupt.as_ref().map(|m| m.replacement_message_id.clone()),
                },
            );
        }
    }

    record_scheduler_idle(ctx).await;
    let hold = settlement.hold_lock;
    drop(settlement);
    continue_after_turn_settlement(ctx, true, signal, hold).await
}

async fn record_scheduler_idle(ctx: &AgentLoopContext) {
    if let Err(error) = ctx.scheduler.record_idle(&ctx.slot_id, None).await {
        warn!(team_id = %ctx.team_id, slot_id = %ctx.slot_id, error = %error, "scheduler turn finalization failed");
    }
}

pub(crate) async fn finalize_failed_delivery(
    ctx: &AgentLoopContext,
    conversation_id: &str,
    batch: &WorkBatch,
    failure: &BatchFailureResult,
) {
    if failure.exhausted_message_ids.is_empty() {
        if batch.mailbox_message_ids.is_empty() {
            ctx.turn_port
                .acknowledge_delivery(conversation_id, batch.delivery_keys());
        }
        return;
    }
    warn!(
        team_id = %ctx.team_id,
        slot_id = %ctx.slot_id,
        batch_id = %batch.batch_id,
        exhausted_message_count = failure.exhausted_message_ids.len(),
        "team batch delivery retry limit reached; messages abandoned and slot paused"
    );
    // `B12`: keep `settling_batch_id` populated across BOTH `mark_read_batch` AND
    // `notify_leader_delivery_exhausted` so team idle reaper cannot close the
    // generation before exhausted messages are marked read AND the leader notice is
    // persisted + enqueued!
    let marked_read = ctx
        .mailbox
        .mark_read_batch(&ctx.team_id, &failure.exhausted_message_ids)
        .await;
    if let Err(error) = &marked_read {
        warn!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            batch_id = %batch.batch_id,
            error = %error,
            "team exhausted batch mailbox mark-read failed"
        );
    }
    if marked_read.is_ok() {
        ctx.turn_port
            .acknowledge_delivery(conversation_id, &failure.exhausted_message_ids);
    }
    // The slot is now paused and only a user or lead intervention can resume it,
    // so the lead has to hear about it or it will wait on a teammate forever.
    let notified_leader = ctx
        .session
        .notify_leader_delivery_exhausted(&ctx.slot_id, failure.exhausted_message_ids.len())
        .await;
    if let Err(error) = &notified_leader {
        warn!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            batch_id = %batch.batch_id,
            error = %error,
            "team delivery exhaustion notice to lead failed"
        );
    }
    if marked_read.is_ok() && notified_leader.is_ok() {
        ctx.session
            .work_coordinator()
            .clear_settling_batch(&ctx.slot_id, &batch.batch_id);
    }
}

async fn mark_message_ids_read(
    ctx: &AgentLoopContext,
    conversation_id: &str,
    batch: &WorkBatch,
    message_ids: &[String],
) {
    if message_ids.is_empty() {
        ctx.turn_port
            .acknowledge_delivery(conversation_id, batch.delivery_keys());
        ctx.session
            .work_coordinator()
            .clear_settling_batch(&ctx.slot_id, &batch.batch_id);
        return;
    }
    if let Err(error) = ctx.mailbox.mark_read_batch(&ctx.team_id, message_ids).await {
        warn!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            batch_id = %batch.batch_id,
            error = %error,
            "team batch mailbox mark-read failed; holding settlement until retry succeeds"
        );
        // The rows are already consumed. Retry the idempotent database write,
        // never the turn, and retain the settlement barrier until it succeeds.
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if ctx.mailbox.mark_read_batch(&ctx.team_id, message_ids).await.is_ok() {
                break;
            }
        }
    }
    ctx.turn_port.acknowledge_delivery(conversation_id, message_ids);
    ctx.session
        .work_coordinator()
        .clear_settling_batch(&ctx.slot_id, &batch.batch_id);
    debug!(
        team_id = %ctx.team_id,
        slot_id = %ctx.slot_id,
        batch_id = %batch.batch_id,
        ack_count = message_ids.len(),
        "team batch mailbox messages marked read"
    );
}

#[cfg(test)]
mod registry_lifecycle_tests {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use super::{EventLoopRegistry, SessionNotFoundWatch, is_session_not_found_failure};
    use aionui_ai_agent::AgentStreamEvent;
    use aionui_ai_agent::protocol::events::{FinishEventData, TextEventData};

    #[tokio::test]
    async fn stream_watch_keeps_the_last_nonempty_segment_and_typed_error() {
        let (sender, receiver) = tokio::sync::broadcast::channel(16);
        let watch = SessionNotFoundWatch::spawn(receiver);
        for event in [
            AgentStreamEvent::Text(TextEventData {
                content: "[handoff] old.md".into(),
            }),
            AgentStreamEvent::SegmentBreak,
            AgentStreamEvent::Text(TextEventData {
                content: "[hand".into(),
            }),
            AgentStreamEvent::Text(TextEventData {
                content: "off] next.md".into(),
            }),
            AgentStreamEvent::SegmentBreak,
            AgentStreamEvent::Text(TextEventData { content: " ".into() }),
            AgentStreamEvent::Error(aionui_api_types::AgentStreamErrorData {
                code: Some(aionui_api_types::AgentErrorCode::UserAgentSessionNotFound),
                ..Default::default()
            }),
            AgentStreamEvent::Finish(FinishEventData::default()),
        ] {
            sender.send(event).unwrap();
        }
        let observation = watch.finish().await;
        assert!(observation.saw_session_not_found);
        assert_eq!(observation.last_assistant_text.as_deref(), Some("[handoff] next.md"));
    }

    #[test]
    fn session_not_found_failure_uses_known_reason_spellings() {
        use crate::ports::AgentTurnExecutionError;

        for reason in [
            "UserAgentSessionNotFound",
            "USER_AGENT_SESSION_NOT_FOUND",
            "Session Not Found",
            "Thread Not Found",
            "No Rollout Found",
        ] {
            assert!(is_session_not_found_failure(&AgentTurnExecutionError::Failed {
                reason: reason.into()
            }));
        }
        assert!(!is_session_not_found_failure(&AgentTurnExecutionError::Failed {
            reason: "permission denied".into(),
        }));
    }

    #[test]
    fn remove_waits_for_in_progress_registration_lifecycle() {
        let registry = Arc::new(EventLoopRegistry::new());
        let lifecycle = registry.lock_lifecycle();
        let (calling_tx, calling_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = Arc::clone(&registry);
        let thread = std::thread::spawn(move || {
            calling_tx.send(()).unwrap();
            worker.remove("worker-1");
            done_tx.send(()).unwrap();
        });
        calling_rx.recv().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(lifecycle);
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        thread.join().unwrap();
    }
}
