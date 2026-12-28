use std::sync::{Arc, OnceLock};

use crate::turn_supervisor::{SendFailure, TurnSupervisor};
use aionui_ai_agent::types::{BuildTaskOptions, SendMessageData};
use aionui_ai_agent::{
    AgentError, AgentInstance, AgentSendError, AgentSessionKind, IWorkerTaskManager, RequiredFullAutoApplication,
};
use aionui_common::TurnEndCause;
use aionui_common::{
    AgentType, ConversationStatus, DeliveryAttemptBudget, DeliveryAttemptOutcome, ErrorChain, MAX_DELIVERY_ATTEMPTS,
    now_ms,
};
use aionui_db::models::ConversationRow;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::acp_error_recovery::AcpDisownStage;
use crate::agent_health_policy::{AgentHealthAction, AgentHealthPolicy};
use crate::antigravity_retry::{Retry503Policy, RetryWait, consumed_attempts, known_clean_503};
use crate::runtime_state::RuntimeLifecycleState;
use crate::runtime_state::TurnClaim;
use crate::service::{
    ConversationService, MAX_SYSTEM_RESPONSE_CONTINUATIONS_PER_TURN, agent_error_top_level_code, persist_session_key,
};
use crate::stream_relay::{
    FinalArticleRef, RelayOutcome, RelayTerminal, StreamRelay, SupersedingTipTotals, TurnAttemptSummary,
};
use crate::turn_continuation_policy::{ContinuationDecision, TurnContinuationPolicy};
use crate::turn_recovery_policy::{TurnRecoveryDecision, TurnRecoveryPolicy};
use aionui_api_types::AgentErrorCode;

fn acp_backend_from_build_options(options: &BuildTaskOptions) -> Option<&str> {
    match &options.context.kind {
        AgentSessionKind::Acp(ctx) => ctx.config.backend.as_deref(),
        AgentSessionKind::Antigravity(ctx) => ctx.config.backend.as_deref(),
        AgentSessionKind::Aionrs(_) => None,
    }
}

fn expected_resume_session_id_from_build_options(options: &BuildTaskOptions) -> Option<String> {
    match &options.context.kind {
        AgentSessionKind::Acp(ctx) => ctx.session_id.clone().filter(|sid| !sid.is_empty()),
        AgentSessionKind::Antigravity(ctx) => ctx.session_id.clone().filter(|sid| !sid.is_empty()),
        AgentSessionKind::Aionrs(_) => None,
    }
}

pub(crate) struct TurnStartInput {
    pub hints: Option<crate::TurnHints>,
    pub user_id: String,
    pub conversation: ConversationRow,
    /// User message content, already resolved to the inlined `[[AION_FILES]]`
    /// form (HTTP path resolves `ChatFileRef`s; internal agent turns pass a
    /// pre-formed string).
    pub content: String,
    /// Attachment absolute paths, already resolved.
    pub files: Vec<String>,
    pub inject_skills: Vec<String>,
    pub required_runtime_mode: Option<String>,
    pub required_runtime_model: Option<String>,
    pub required_runtime_thought_level: Option<String>,
    pub build_options: BuildTaskOptions,
    pub stored_workspace: String,
    pub turn_id: String,
    pub turn_claim: TurnClaim,
    pub delivery_budget: DeliveryAttemptBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConversationTurnStatus {
    Completed,
    Failed,
}

pub(crate) struct ConversationTurnResult {
    pub end_cause: TurnEndCause,
    pub final_article_ref: Option<FinalArticleRef>,
    pub status: ConversationTurnStatus,
    pub error_message: Option<String>,
    pub delivery_attempts: DeliveryAttemptOutcome,
    pub compaction_delta: u64,
}

pub(crate) struct ConversationTurnOrchestrator {
    service: ConversationService,
    task_manager: Arc<dyn IWorkerTaskManager>,
    retry_503: Retry503Policy,
}

struct TurnAttemptInput {
    hints: Option<crate::TurnHints>,
    conv_id: String,
    turn_id: String,
    user_id: String,
    build_options: BuildTaskOptions,
    stored_workspace: String,
    send: SendMessageData,
    msg_id: String,
    allowed_skill_names: Vec<String>,
    required_runtime_mode: Option<String>,
    required_runtime_model: Option<String>,
    required_runtime_thought_level: Option<String>,
    continuation_count: usize,
    defer_clean_terminal_errors: bool,
    turn_model: Option<Arc<OnceLock<Option<String>>>>,
    /// Shared by every attempt of this turn — see the field's use in run_attempt.
    superseding_tips: SupersedingTipTotals,
}

struct TurnAttemptResult {
    outcome: RelayOutcome,
    summary: TurnAttemptSummary,
    agent_type: AgentType,
    backend: Option<String>,
    failed_resume_anchor: Option<String>,
    anchor_ticket: Option<aionui_db::AcpAnchorTicket>,
    task: Option<AgentInstance>,
}

impl ConversationTurnOrchestrator {
    pub fn new(service: ConversationService, task_manager: Arc<dyn IWorkerTaskManager>) -> Self {
        Self {
            service,
            task_manager,
            retry_503: Retry503Policy::from_env(),
        }
    }

    pub fn spawn_user_turn(self, input: TurnStartInput) {
        let service = self.service.clone();
        let user_id = input.user_id.clone();
        let conv_id = input.conversation.id.clone();
        tokio::spawn(async move {
            let result = self.run_user_turn(input).await;
            service
                .notify_compaction_observed(&user_id, &conv_id, result.compaction_delta)
                .await;
        });
    }

    async fn run_attempt(&self, input: TurnAttemptInput) -> Result<TurnAttemptResult, ConversationTurnResult> {
        let build_started_at = now_ms();
        let availability_agent_id = availability_agent_id(&input.build_options);
        let backend = acp_backend_from_build_options(&input.build_options).map(str::to_owned);
        let expected_resume_sid = expected_resume_session_id_from_build_options(&input.build_options);
        let anchor_ticket = input.build_options.context.anchor_ticket().cloned();
        let resume_agent_type = match &input.build_options.context.kind {
            AgentSessionKind::Acp(_) => Some(AgentType::Acp),
            AgentSessionKind::Antigravity(_) => Some(AgentType::Antigravity),
            AgentSessionKind::Aionrs(_) => None,
        };
        info!(
            conversation_id = %input.conv_id,
            turn_id = %input.turn_id,
            "Agent task build started"
        );

        let agent = match self
            .task_manager
            .get_or_build_task(&input.conv_id, input.build_options)
            .await
        {
            Ok(agent) => agent,
            Err(err) => {
                let top_level_code = agent_error_top_level_code(&err);
                let send_error = AgentSendError::from_agent_error_ref_for_backend(&err, backend.as_deref());
                let top_level_code = if send_error.is_openclaw_gateway_unreachable() {
                    "USER_AGENT_OPENCLAW_GATEWAY_UNREACHABLE"
                } else {
                    top_level_code
                };
                if send_error.is_openclaw_gateway_unreachable() {
                    warn!(
                        conversation_id = %input.conv_id,
                        turn_id = %input.turn_id,
                        backend = "openclaw",
                        error_kind = "openclaw_gateway_unreachable",
                        port = 18789_u16,
                        phase = "turn_build",
                        "OpenClaw Gateway unreachable during ACP startup"
                    );
                }
                error!(
                    conversation_id = %input.conv_id,
                    turn_id = %input.turn_id,
                    error_code = ?send_error.code(),
                    error = %ErrorChain(&err),
                    "Agent task build failed"
                );
                let failure_message = send_error_display_message(&send_error);
                // A build that failed because the agent disowned our session id
                // must not leave that id behind: warmup replays it on every later
                // turn and fails the same way BEFORE the prompt is sent, so the
                // real cause is never reachable again. Verified live (conversation
                // 161c458a): the agent was killed after a first error, its
                // in-process session died with it, and the id then produced
                // `Session not found` on every turn until the row was cleared.
                //
                // This is the build path — the terminal-error eviction in
                // `evict_acp_task_after_terminal_error` never runs here, which is
                // why clearing there alone did not fix it.
                let build_disown_stage = match &err {
                    AgentError::Acp(aionui_ai_agent::AcpError::SessionNotFound { session_id })
                        if expected_resume_sid.as_ref() == Some(session_id) =>
                    {
                        Some(AcpDisownStage::BuildResumeHandshake)
                    }
                    _ => None,
                };
                if let (Some(agent_type), Some(stage)) = (resume_agent_type, build_disown_stage) {
                    self.service
                        .clear_persisted_acp_session_after_disown(
                            &input.user_id,
                            &input.conv_id,
                            send_error.code(),
                            expected_resume_sid.as_deref(),
                            Some(stage),
                            anchor_ticket.as_ref(),
                        )
                        .await;
                    // No prompt was admitted. Let the turn's replay policy use
                    // its existing one-attempt budget after refreshing the anchor.
                    let stream_error = send_error.into_stream_error();
                    let terminal = RelayTerminal::Error {
                        code: stream_error.code,
                        retryable: stream_error.retryable,
                    };
                    let summary = TurnAttemptSummary {
                        terminal_error: Some(stream_error),
                        terminal_error_deferred: true,
                        ..Default::default()
                    };
                    return Ok(TurnAttemptResult {
                        outcome: RelayOutcome {
                            terminal,
                            attempt: summary.clone(),
                            ..Default::default()
                        },
                        summary,
                        agent_type,
                        backend,
                        failed_resume_anchor: None,
                        anchor_ticket,
                        task: None,
                    });
                }
                if input.turn_model.is_some()
                    && send_error
                        .stream_error()
                        .antigravity_attempt
                        .is_some_and(|attempt| attempt.transient_503)
                {
                    let stream_error = send_error.into_stream_error();
                    let terminal = RelayTerminal::Error {
                        code: stream_error.code,
                        retryable: stream_error.retryable,
                    };
                    let summary = TurnAttemptSummary {
                        terminal_error: Some(stream_error),
                        terminal_error_deferred: true,
                        ..Default::default()
                    };
                    return Ok(TurnAttemptResult {
                        outcome: RelayOutcome {
                            terminal,
                            attempt: summary.clone(),
                            ..Default::default()
                        },
                        summary,
                        agent_type: AgentType::Antigravity,
                        backend,
                        failed_resume_anchor: None,
                        anchor_ticket,
                        task: None,
                    });
                }
                record_agent_session_failure(
                    &self.service,
                    &input.user_id,
                    availability_agent_id.as_deref(),
                    "session_build_failed",
                    &failure_message,
                )
                .await;
                self.service
                    .persist_and_broadcast_send_failure_tip(
                        &input.user_id,
                        &input.conv_id,
                        &input.turn_id,
                        &send_error,
                        Some(top_level_code),
                    )
                    .await;
                return Err(ConversationTurnResult {
                    end_cause: TurnEndCause::Failed,
                    status: ConversationTurnStatus::Failed,
                    error_message: Some(failure_message),
                    delivery_attempts: DeliveryAttemptOutcome::default(),
                    compaction_delta: 0,
                    final_article_ref: None,
                });
            }
        };

        if let Err(err) = self
            .service
            .maybe_persist_workspace(
                &input.user_id,
                &input.conv_id,
                &input.stored_workspace,
                agent.workspace(),
            )
            .await
        {
            let top_level_code = err.error_code();
            let failure_message = err.to_string();
            let send_error = AgentSendError::from_agent_error(err.to_agent_error());
            error!(
                conversation_id = %input.conv_id,
                turn_id = %input.turn_id,
                error_code = err.error_code(),
                error = %ErrorChain(&err),
                "Failed to persist resolved workspace"
            );
            self.service
                .persist_and_broadcast_send_failure_tip(
                    &input.user_id,
                    &input.conv_id,
                    &input.turn_id,
                    &send_error,
                    Some(top_level_code),
                )
                .await;
            return Err(ConversationTurnResult {
                end_cause: TurnEndCause::Failed,
                status: ConversationTurnStatus::Failed,
                error_message: Some(failure_message),
                delivery_attempts: DeliveryAttemptOutcome::default(),
                compaction_delta: 0,
                final_article_ref: None,
            });
        }

        info!(
            conversation_id = %input.conv_id,
            turn_id = %input.turn_id,
            agent_type = ?agent.agent_type(),
            elapsed_ms = now_ms().saturating_sub(build_started_at),
            "Agent task ready"
        );

        // The send path builds the agent HERE, not through the service's
        // ensure-runtime fn — without this the out-of-turn watcher only existed
        // for conversations opened via that other path (found live: a codex e2e
        // probe ran with no watcher at all, and its post-finish MessageDeltas
        // were dropped exactly like the pre-watcher days).
        self.service
            .ensure_background_watcher(&input.user_id, &input.conv_id, &agent);

        let persistence = self.service.runtime_persistence();
        let runtime_state = self.service.runtime_state();

        // A cancel may have arrived while the task was still being built, when
        // there was no agent to hand it to (see `ConversationService::cancel`).
        // Honour it here, BEFORE the prompt goes out: the user withdrew this
        // turn, so the cleanest outcome is that the CLI never runs at all.
        //
        // Ends as Completed, not Failed — a turn the user cancelled is not an
        // error, and reporting one would surface a red bubble for something
        // they asked for.
        if runtime_state.take_deferred_cancel(&input.conv_id, &input.turn_id)
            || (input.turn_model.is_some() && runtime_state.turn_retry_interrupted(&input.conv_id, &input.turn_id))
        {
            info!(
                conversation_id = %input.conv_id,
                turn_id = %input.turn_id,
                "Applying a cancel that arrived while the agent was still being built"
            );
            // Tell the UI the turn is over. Every OTHER terminal on this path is
            // emitted by the `StreamRelay`, which is built further down — so
            // returning here without a frame settles the turn on the server and
            // leaves the client's spinner running until the 15s watchdog.
            //
            // Live symptom (agy, 2026-08-12): the conversation produced NO
            // stream frames at all, not even `start`, and
            // `live_antigravity_cancel_settles_and_recovers` failed 4/4. agy is
            // where it shows up because its build is the slowest — probing
            // models, checking the CLI version, installing the permission hook
            // and writing the MCP config — so a cancel lands inside it rather
            // than after it. Nothing about the bug is agy-specific.
            self.service.broadcast_turn_settled_without_relay(
                &input.user_id,
                &input.conv_id,
                &input.turn_id,
                &input.msg_id,
            );
            return Err(ConversationTurnResult {
                end_cause: TurnEndCause::UserCancelled,
                status: ConversationTurnStatus::Completed,
                error_message: None,
                delivery_attempts: DeliveryAttemptOutcome::default(),
                compaction_delta: 0,
                final_article_ref: None,
            });
        }

        let mut pending_send = Some((input.send, input.msg_id));
        let mut continuation_count = input.continuation_count;
        let continuation_policy = TurnContinuationPolicy::new(MAX_SYSTEM_RESPONSE_CONTINUATIONS_PER_TURN);
        let mut last_outcome = None;
        let mut aggregate_summary = TurnAttemptSummary::default();

        while let Some((current_send, msg_id)) = pending_send.take() {
            let lifecycle = runtime_state.lifecycle_for(&input.conv_id);
            let defer_clean_terminal_errors = input.defer_clean_terminal_errors
                && matches!(agent.agent_type(), AgentType::Acp | AgentType::Antigravity)
                && lifecycle == RuntimeLifecycleState::Active
                && aggregate_summary.safe_to_auto_replay();
            let (rx, min_runtime_stream_gen, lag_probe) = agent.subscribe_for_turn_relay();
            let mut relay = StreamRelay::new(
                input.conv_id.clone(),
                msg_id,
                input.turn_id.clone(),
                input.user_id.clone(),
                self.service.conversation_repo().clone(),
                self.service.broadcaster().clone(),
            )
            .with_skill_resolver(self.service.skill_resolver())
            .with_skill_usage(
                self.service.skill_usage.clone(),
                backend.as_deref().unwrap_or("unknown"),
            )
            .with_allowed_skill_names(input.allowed_skill_names.clone())
            .with_runtime_state(Arc::clone(&runtime_state))
            .with_persistence(persistence.clone())
            .with_turn_completion(false)
            .with_defer_clean_terminal_errors(defer_clean_terminal_errors)
            .with_min_runtime_stream_gen(min_runtime_stream_gen)
            // A replay spawns a fresh CLI whose own retry counter starts at one,
            // but from the user's side it is still the same stalled prompt and
            // the same card counting up — so these totals span the attempts.
            .with_superseding_tip_totals(input.superseding_tips.clone());
            if let Some(probe) = lag_probe {
                relay = relay.with_lag_terminal_probe(probe);
            }
            if let Some(mode) = input
                .required_runtime_mode
                .as_deref()
                .map(str::trim)
                .filter(|mode| !mode.is_empty())
            {
                match apply_required_runtime_mode(&agent, backend.as_deref(), mode).await {
                    Ok(RequiredFullAutoApplication::Applied { effective }) => {
                        info!(
                            conversation_id = %input.conv_id,
                            turn_id = %input.turn_id,
                            mode,
                            "Confirmed required runtime mode before agent turn"
                        );
                        if effective != mode {
                            info!(
                                requested = %mode,
                                effective = %effective,
                                backend = ?backend,
                                conversation_id = %input.conv_id,
                                "cron required mode remapped to backend-native full-auto"
                            );
                        }
                    }
                    Ok(RequiredFullAutoApplication::Skipped { resolved }) => {
                        // look-before-leap: the resolved native YOLO is not
                        // selectable on this backend. The sunk method already
                        // logged a warn with backend/conversation_id/resolved;
                        // keep the session's already-resolved mode and continue
                        // this turn rather than failing the whole turn.
                        info!(
                            conversation_id = %input.conv_id,
                            turn_id = %input.turn_id,
                            mode,
                            resolved = %resolved,
                            "Skipped required runtime mode override — keeping session mode"
                        );
                    }
                    Err(err) => {
                        let top_level_code = agent_error_top_level_code(&err);
                        let failure_message = err.to_string();
                        let send_error = AgentSendError::from_agent_error(err);
                        error!(
                            conversation_id = %input.conv_id,
                            turn_id = %input.turn_id,
                            mode,
                            error = %failure_message,
                            "Failed to apply required runtime mode before agent turn"
                        );
                        self.service
                            .persist_and_broadcast_send_failure_tip(
                                &input.user_id,
                                &input.conv_id,
                                &input.turn_id,
                                &send_error,
                                Some(top_level_code),
                            )
                            .await;
                        return Err(ConversationTurnResult {
                            end_cause: TurnEndCause::Failed,
                            status: ConversationTurnStatus::Failed,
                            error_message: Some(failure_message),
                            delivery_attempts: DeliveryAttemptOutcome::default(),
                            compaction_delta: 0,
                            final_article_ref: None,
                        });
                    }
                }
            }
            if last_outcome.is_none()
                && (input.required_runtime_model.is_some() || input.required_runtime_thought_level.is_some())
                && let Err(err) = agent
                    .require_runtime_selection(
                        input.required_runtime_model.as_deref(),
                        input.required_runtime_thought_level.as_deref(),
                    )
                    .await
            {
                let failure_message = err.to_string();
                let code = agent_error_top_level_code(&err);
                let send_error = AgentSendError::from_agent_error(err);
                self.service
                    .persist_and_broadcast_send_failure_tip(
                        &input.user_id,
                        &input.conv_id,
                        &input.turn_id,
                        &send_error,
                        Some(code),
                    )
                    .await;
                return Err(ConversationTurnResult {
                    end_cause: TurnEndCause::Failed,
                    status: ConversationTurnStatus::Failed,
                    error_message: Some(failure_message),
                    delivery_attempts: DeliveryAttemptOutcome::default(),
                    compaction_delta: 0,
                    final_article_ref: None,
                });
            }
            let send_agent = agent.clone();
            let conv_id_send = input.conv_id.clone();
            let turn_id_for_send = input.turn_id.clone();
            let feedback_user_id = input.user_id.clone();
            let feedback_service = self.service.clone();
            let feedback_agent_id = availability_agent_id.clone();
            let turn_model = input.turn_model.clone();
            let (send_error_tx, send_error_rx) = SendFailure::channel();
            let fallback = send_error_tx.clone();

            tokio::spawn(async move {
                let result = if let Some(turn_model) = turn_model {
                    send_agent.send_with_stable_model(current_send, &turn_model).await
                } else {
                    send_agent.send_message(current_send).await
                };
                if let Err(e) = result {
                    let failure_message = send_error_display_message(&e);
                    record_agent_session_failure(
                        &feedback_service,
                        &feedback_user_id,
                        feedback_agent_id.as_deref(),
                        "session_send_failed",
                        &failure_message,
                    )
                    .await;
                    let task_status = send_agent.status();
                    let agent_type = send_agent.agent_type();
                    error!(
                        conversation_id = %conv_id_send,
                        turn_id = %turn_id_for_send,
                        ?agent_type,
                        ?task_status,
                        error = %ErrorChain(&e),
                        "Agent send_message failed"
                    );
                    if task_status == Some(ConversationStatus::Finished) {
                        debug!(
                            conversation_id = %conv_id_send,
                            turn_id = %turn_id_for_send,
                            ?agent_type,
                            "Agent send_message failed on finished task; relay will prefer any runtime terminal before fallback"
                        );
                    }
                    warn!(
                        conversation_id = %conv_id_send,
                        turn_id = %turn_id_for_send,
                        ?agent_type,
                        code = ?e.code(),
                        ownership = ?e.ownership(),
                        "Agent send_message returned error; offering fallback stream error to relay"
                    );
                    send_error_tx.send(e);
                }
            });

            let outcome = TurnSupervisor {
                hints: input.hints.as_ref(),
                runtime: &runtime_state,
                manager: self.task_manager.as_ref(),
                agent: &agent,
                conversation_id: &input.conv_id,
                turn_id: &input.turn_id,
            }
            .guard(relay.consume_with_send_error(rx, send_error_rx), fallback)
            .await;
            aggregate_summary.merge(&outcome.attempt);

            if let Some(session_key) = agent.get_session_key() {
                persist_session_key(
                    self.service.conversation_repo(),
                    &persistence,
                    &input.user_id,
                    &input.conv_id,
                    &session_key,
                )
                .await;
            }

            match continuation_policy.decide(&input.conv_id, continuation_count, &outcome, lifecycle) {
                ContinuationDecision::Continue { content, next_count } => {
                    continuation_count = next_count;
                    let next_turn_msg_id = ConversationService::mint_msg_id();
                    pending_send = Some((
                        SendMessageData {
                            content,
                            msg_id: next_turn_msg_id.clone(),
                            turn_id: Some(input.turn_id.clone()),
                            files: vec![],
                            inject_skills: vec![],
                        },
                        next_turn_msg_id,
                    ));
                }
                ContinuationDecision::Stop(_) => {
                    last_outcome = Some(outcome);
                    break;
                }
            }
        }

        let anchor_ticket = agent
            .as_task()
            .acp_anchor_ticket()
            .await
            .or(anchor_ticket)
            .map(|mut ticket| {
                if let Some(bound) = agent.bound_session_watch().borrow().as_ref()
                    && bound.persisted
                    && bound.matches_attempt(&ticket)
                {
                    ticket.expected_prev_session_id = Some(bound.backend_session_id.clone());
                }
                ticket
            });
        Ok(TurnAttemptResult {
            outcome: last_outcome.unwrap_or_default(),
            summary: aggregate_summary,
            agent_type: agent.agent_type(),
            backend,
            anchor_ticket,
            failed_resume_anchor: expected_resume_sid.filter(|sid| agent.has_positive_resume_failure_proof(sid)),
            task: Some(agent),
        })
    }

    pub(crate) async fn run_user_turn(self, mut input: TurnStartInput) -> ConversationTurnResult {
        let mut turn_claim = input.turn_claim;
        let conv_id = input.conversation.id.clone();
        let turn_id = input.turn_id.clone();
        let runtime_state = self.service.runtime_state();
        let allowed_skill_names = input.build_options.context.skills.clone();
        let first_turn_msg_id = ConversationService::mint_msg_id();
        let initial_send = SendMessageData {
            content: input.content,
            msg_id: first_turn_msg_id.clone(),
            turn_id: Some(turn_id.clone()),
            files: input.files,
            inject_skills: input.inject_skills,
        };
        let mut replayed = false;
        let superseding_tips = SupersedingTipTotals::default();
        let mut replay_started_at = None;
        let mut final_error_message;
        let mut auth_failure = false;
        let mut total_compaction_delta: u64 = 0;
        let mut final_article_ref = None;
        let antigravity = matches!(&input.build_options.context.kind, AgentSessionKind::Antigravity(_))
            || acp_backend_from_build_options(&input.build_options) == Some("antigravity");
        let turn_model = antigravity.then(|| {
            let model = OnceLock::new();
            if let Some(required) = &input.required_runtime_model {
                let _ = model.set(Some(required.clone()));
            }
            Arc::new(model)
        });
        let track_mailbox = !input.delivery_budget.delivery_keys.is_empty();
        let single_delivery = [turn_id.clone()];
        let keys = if track_mailbox {
            input.delivery_budget.delivery_keys.as_slice()
        } else {
            &single_delivery
        };
        let mut prior = input.delivery_budget.prior_attempts;
        let mut spent: u8 = 0;
        let mut retry_deadline = None;

        info!(conversation_id = %conv_id, turn_id = %turn_id, "conversation turn orchestrator started");

        let mut end_cause = TurnEndCause::Failed;
        let mut turn_task = None;
        let final_failed = loop {
            if antigravity && spent == 0 {
                let Some(reserved_prior) =
                    runtime_state.reserve_delivery_attempt(&conv_id, keys, prior, self.retry_503.limit)
                else {
                    let message = "Antigravity could not start this delivery because its retry budget is unavailable.";
                    let send_error = AgentSendError::from_agent_error(AgentError::bad_request(message));
                    self.service
                        .persist_and_broadcast_send_failure_tip(&input.user_id, &conv_id, &turn_id, &send_error, None)
                        .await;
                    final_error_message = Some(message.into());
                    break true;
                };
                prior = reserved_prior;
            } else if antigravity {
                runtime_state.record_delivery_attempts(&conv_id, keys, MAX_DELIVERY_ATTEMPTS);
            }
            let attempt_number = if antigravity {
                prior.saturating_add(spent).saturating_add(1)
            } else if replayed {
                2
            } else {
                1
            };
            let defer_clean_terminal_errors = if antigravity {
                attempt_number < self.retry_503.limit && retry_deadline.is_none_or(|deadline| Instant::now() < deadline)
            } else {
                !replayed
            };
            let attempt_result = match self
                .run_attempt(TurnAttemptInput {
                    hints: input.hints.clone(),
                    conv_id: conv_id.clone(),
                    turn_id: turn_id.clone(),
                    user_id: input.user_id.clone(),
                    build_options: input.build_options.clone(),
                    stored_workspace: input.stored_workspace.clone(),
                    send: initial_send.clone(),
                    msg_id: first_turn_msg_id.clone(),
                    allowed_skill_names: allowed_skill_names.clone(),
                    required_runtime_mode: input.required_runtime_mode.clone(),
                    required_runtime_model: input.required_runtime_model.clone(),
                    required_runtime_thought_level: input.required_runtime_thought_level.clone(),
                    continuation_count: 0,
                    defer_clean_terminal_errors,
                    turn_model: turn_model.clone(),
                    superseding_tips: superseding_tips.clone(),
                })
                .await
            {
                Ok(result) => result,
                Err(result) => {
                    spent = spent.saturating_add(1);
                    end_cause = result.end_cause;
                    final_error_message = result.error_message;
                    break result.status == ConversationTurnStatus::Failed;
                }
            };

            turn_task = attempt_result.task.clone();
            // Track the final attempt's auth signal so the post-loop availability
            // write-back can reflect "needs sign-in" (last iteration wins).
            auth_failure = terminal_is_auth_failure(&attempt_result.outcome);
            total_compaction_delta = total_compaction_delta.saturating_add(attempt_result.summary.compaction_count);

            let lifecycle = runtime_state.lifecycle_for(&conv_id);
            spent = spent.saturating_add(consumed_attempts(&attempt_result.summary));
            end_cause = match attempt_result.outcome.terminal {
                RelayTerminal::Error {
                    code: Some(AgentErrorCode::UserAgentTurnStalled),
                    ..
                } => {
                    final_error_message = turn_attempt_error_message(&attempt_result.summary);
                    end_cause = TurnEndCause::TurnStalled;
                    break true;
                }
                RelayTerminal::ChannelClosed
                | RelayTerminal::Error {
                    code: Some(AgentErrorCode::UserAgentDisconnected),
                    ..
                } => TurnEndCause::Disconnected,
                RelayTerminal::Finish => TurnEndCause::Completed,
                _ => TurnEndCause::Failed,
            };
            if antigravity && runtime_state.turn_retry_interrupted(&conv_id, &turn_id) {
                if attempt_result.outcome.attempt.terminal_error_deferred {
                    self.service.broadcast_turn_settled_without_relay(
                        &input.user_id,
                        &conv_id,
                        &turn_id,
                        &first_turn_msg_id,
                    );
                }
                final_error_message = None;
                break false;
            }
            if antigravity && attempt_result.outcome.terminal == RelayTerminal::ChannelClosed {
                let message = "Antigravity disconnected before returning a result.";
                let send_error = AgentSendError::from_agent_error(AgentError::bad_gateway(message));
                self.service
                    .persist_and_broadcast_send_failure_tip(&input.user_id, &conv_id, &turn_id, &send_error, None)
                    .await;
                final_error_message = Some(message.into());
                break true;
            }
            if !attempt_result.outcome.terminal.is_error() {
                final_article_ref = attempt_result.summary.final_article_ref;
                final_error_message = None;
                if replayed {
                    info!(
                        conversation_id = %conv_id,
                        turn_id = %turn_id,
                        attempt = attempt_number,
                        elapsed_ms = replay_started_at
                            .map(|started_at| now_ms().saturating_sub(started_at))
                            .unwrap_or_default(),
                        "conversation turn auto replay completed"
                    );
                }
                break false;
            }
            final_error_message = turn_attempt_error_message(&attempt_result.summary);
            if replayed {
                warn!(
                    conversation_id = %conv_id,
                    turn_id = %turn_id,
                    attempt = attempt_number,
                    error_code = ?attempt_result.outcome.terminal.code(),
                    retryable = ?attempt_result.outcome.terminal.retryable(),
                    "conversation turn auto replay failed"
                );
            }

            let mut recovery_outcome = attempt_result.outcome.clone();
            recovery_outcome.attempt = attempt_result.summary.clone();
            let total = prior.saturating_add(spent);
            if antigravity && total < self.retry_503.limit && known_clean_503(&attempt_result.summary) {
                let deadline = *retry_deadline.get_or_insert_with(|| Instant::now() + self.retry_503.window);
                runtime_state.record_delivery_attempts(&conv_id, keys, total);
                info!(conversation_id = %conv_id, turn_id = %turn_id, attempts_consumed = total,
                    delay_ms = self.retry_503.delay(total).as_millis() as u64,
                    "Antigravity 503: waiting to retry the same model");
                match self
                    .retry_503
                    .wait(deadline, total, &runtime_state, &conv_id, &turn_id)
                    .await
                {
                    RetryWait::Ready => {
                        replayed = true;
                        replay_started_at = Some(now_ms());
                        continue;
                    }
                    RetryWait::Interrupted => {
                        self.service.broadcast_turn_settled_without_relay(
                            &input.user_id,
                            &conv_id,
                            &turn_id,
                            &first_turn_msg_id,
                        );
                        final_error_message = None;
                        break false;
                    }
                    RetryWait::Expired => {
                        info!(conversation_id = %conv_id, turn_id = %turn_id, "Antigravity 503 retry window expired");
                    }
                }
            }
            let decision = if antigravity
                || (input.required_runtime_model.is_some()
                    && crate::acp_error_recovery::should_clear_persisted_model(recovery_outcome.terminal.code()))
            {
                TurnRecoveryDecision::None
            } else {
                TurnRecoveryPolicy::decide(
                    attempt_result.agent_type,
                    attempt_result.backend.as_deref(),
                    &recovery_outcome,
                    lifecycle,
                    replayed,
                )
            };

            match decision {
                TurnRecoveryDecision::AutoReplayOnce { reason, .. } => {
                    replay_started_at = Some(now_ms());
                    info!(
                        conversation_id = %conv_id,
                        turn_id = %turn_id,
                        attempt = attempt_number,
                        next_attempt = attempt_number + 1,
                        backend = attempt_result.backend.as_deref().unwrap_or("unknown"),
                        error_code = ?attempt_result.outcome.terminal.code(),
                        retryable = ?attempt_result.outcome.terminal.retryable(),
                        ?reason,
                        "conversation turn auto replay starting"
                    );
                    self.service
                        .evict_acp_task_after_terminal_error(
                            &input.user_id,
                            &conv_id,
                            attempt_result.agent_type,
                            &recovery_outcome,
                            &self.task_manager,
                            attempt_result.failed_resume_anchor.as_deref(),
                            attempt_result.anchor_ticket.as_ref(),
                            attempt_result.task.as_ref(),
                            input.required_runtime_model.as_deref(),
                        )
                        .await;
                    // ELECTRON-3Q0: attempt 1's dead-anchor self-heal cleared
                    // `acp_session.session_id` mid-turn (persist_side_effects runs
                    // BEFORE the terminal reaches this loop). The turn-start
                    // snapshot still holds the stale anchor — refresh ONLY the
                    // anchor fields so the rebuilt task opens Fresh instead of
                    // re-resuming the same dead session.
                    self.service
                        .refresh_resume_anchor_for_replay(&conv_id, &mut input.build_options)
                        .await;
                    replayed = true;
                    continue;
                }
                TurnRecoveryDecision::None => {
                    if attempt_result.outcome.attempt.terminal_error_deferred
                        && let Some(data) = attempt_result.outcome.attempt.terminal_error.clone()
                    {
                        let send_error = AgentSendError::from_stream_error_data(data);
                        self.service
                            .persist_and_broadcast_send_failure_tip(
                                &input.user_id,
                                &conv_id,
                                &turn_id,
                                &send_error,
                                None,
                            )
                            .await;
                    }

                    match AgentHealthPolicy::decide(attempt_result.agent_type, &attempt_result.outcome, lifecycle) {
                        AgentHealthAction::Keep => {}
                        AgentHealthAction::EvictAcpTask { .. } => {
                            self.service
                                .evict_acp_task_after_terminal_error(
                                    &input.user_id,
                                    &conv_id,
                                    attempt_result.agent_type,
                                    &recovery_outcome,
                                    &self.task_manager,
                                    attempt_result.failed_resume_anchor.as_deref(),
                                    attempt_result.anchor_ticket.as_ref(),
                                    attempt_result.task.as_ref(),
                                    input.required_runtime_model.as_deref(),
                                )
                                .await;
                        }
                    }
                    break true;
                }
            }
        };

        if antigravity {
            runtime_state.record_delivery_attempts(&conv_id, keys, MAX_DELIVERY_ATTEMPTS);
            if !track_mailbox {
                runtime_state.acknowledge_delivery(&conv_id, keys);
            }
        }

        if auth_failure {
            // The agent connected (detection saw it online) but a real turn hit
            // an explicit auth signal — write "needs sign-in" back to its
            // availability so the list stops showing it as plainly usable.
            record_agent_session_failure(
                &self.service,
                &input.user_id,
                availability_agent_id(&input.build_options).as_deref(),
                "auth_required",
                final_error_message
                    .as_deref()
                    .unwrap_or("Agent requires sign-in to run."),
            )
            .await;
        } else if !final_failed {
            record_agent_session_success(
                &self.service,
                &input.user_id,
                availability_agent_id(&input.build_options).as_deref(),
            )
            .await;
        }

        // Keep the claim until the original process tree drains. The cancel
        // deadline may already own teardown; in that case join the same wait.
        if let Some(task) = turn_task.as_ref()
            && matches!(task.agent_type(), AgentType::Acp | AgentType::Antigravity)
            && runtime_state.requires_cancel_teardown(&conv_id, &turn_id)
            && let Some(wait) = self.task_manager.kill_matching_task_and_wait(
                &conv_id,
                task,
                Some(aionui_common::AgentKillReason::UserCancelTimeout),
            )
            && !matches!(
                tokio::time::timeout(crate::service::ACP_CANCEL_DRAIN_TIMEOUT, wait).await,
                Ok(Ok(()))
            )
        {
            // The manager still gates new builds on the outstanding teardown.
            warn!(conversation_id=%conv_id,turn_id=%turn_id,"Cancelled tool tree teardown unconfirmed");
        }
        let release = turn_claim.finish_turn(&turn_id);
        if release.as_ref().is_some_and(|r| r.was_cancelled) {
            end_cause = TurnEndCause::UserCancelled;
        }
        let was_deleting = release.as_ref().is_some_and(|r| r.was_deleting);
        if release.is_none_or(|r| r.was_cancelled || r.was_deleting) {
            final_article_ref = None;
        }
        self.service
            .complete_released_turn(&input.user_id, &conv_id, &turn_id, was_deleting)
            .await;

        if final_failed && (input.required_runtime_model.is_some() || input.required_runtime_thought_level.is_some()) {
            let backend = acp_backend_from_build_options(&input.build_options).unwrap_or(&input.conversation.r#type);
            let model = input.required_runtime_model.as_deref().unwrap_or("default");
            let effort = input.required_runtime_thought_level.as_deref().unwrap_or("default");
            let cause = final_error_message
                .as_deref()
                .unwrap_or("driver returned no error details");
            final_error_message = Some(format!("{backend} (model={model}, effort={effort}): {cause}"));
        }
        ConversationTurnResult {
            end_cause,
            status: if final_failed {
                ConversationTurnStatus::Failed
            } else {
                ConversationTurnStatus::Completed
            },
            error_message: if final_failed { final_error_message } else { None },
            delivery_attempts: if antigravity
                || matches!(end_cause, TurnEndCause::UserCancelled | TurnEndCause::TurnStalled)
            {
                DeliveryAttemptOutcome {
                    attempts_consumed: spent.max(1),
                    stop_delivery_replay: true,
                }
            } else {
                DeliveryAttemptOutcome::default()
            },
            compaction_delta: total_compaction_delta,
            final_article_ref,
        }
    }
}

fn availability_agent_id(options: &BuildTaskOptions) -> Option<String> {
    match &options.context.kind {
        AgentSessionKind::Acp(context) => context
            .config
            .agent_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        AgentSessionKind::Antigravity(context) => context
            .config
            .agent_id
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        AgentSessionKind::Aionrs(_) => None,
    }
}

/// True when the turn's terminal is an explicit authentication signal: an
/// `ACP_EMPTY_TURN_NEEDS_AUTH` benign tip (the agent connected but isn't signed
/// in and returned an empty end_turn), or an Error terminal carrying an
/// auth/login error code. Used to reflect "needs sign-in" into the agent's
/// availability even when detection (initialize + session/new, no prompt)
/// showed it online. Non-auth outcomes — generic empty turns, billing,
/// rate-limit, context, network — are deliberately excluded so we don't flip an
/// agent to unavailable for transient or unrelated failures.
fn terminal_is_auth_failure(outcome: &RelayOutcome) -> bool {
    if outcome.attempt.needs_auth {
        return true;
    }
    matches!(
        outcome.terminal.code(),
        Some(
            AgentErrorCode::UserAgentAuthRequired
                | AgentErrorCode::UserLlmProviderAuthFailed
                | AgentErrorCode::UserLlmProviderAwsSsoExpired
        )
    )
}

/// codex's canonical full-access mode id (migration 021 / `full_auto_mode_id`,
/// `aionui_common::enums`). What cron's forced full-auto — and a resumed full-access
/// session — persist as `required_runtime_mode`.
const CODEX_CANONICAL_FULL_ACCESS_MODE: &str = "agent-full-access";
/// The LEGACY bare token codex's LIVE catalog actually advertises for the full-access
/// tier (`:danger-full-access`→`full-access`, codex_conn `fill_discovery` /
/// `profile_id_to_legacy_value`).
const CODEX_LEGACY_FULL_ACCESS_MODE: &str = "full-access";

/// ELECTRON-3Q0: align codex's persisted canonical full-access id to whatever the
/// LIVE catalog exposes, mirroring what AcpAgentManager reconcile already does via
/// `normalize_requested_mode_for_available_values`. codex persists the canonical
/// `agent-full-access` (cron forces it for scheduled tasks) but codex's live catalog
/// advertises the legacy bare token `full-access`, so the unnormalized apply hit
/// `set_config_option`'s REJECT ("mode 'agent-full-access' is not one of the available
/// modes") and failed every cron turn before the send.
///
/// Narrow by design (only the required-mode auto-apply path calls this): downgrade
/// ONLY the canonical full-access id, ONLY when the live catalog lacks it but does
/// carry the legacy token. Every other case returns the value unchanged — a live
/// catalog that carries the canonical id keeps it, and a catalog with NO full-access
/// tier at all leaves the value so `set_config_option` still REJECTs (never silently
/// pick a weaker mode). Non-codex backends and non-full-access modes pass straight
/// through. An empty catalog is left untouched too (set_config_option is permissive
/// on an empty/not-yet-discovered catalog).
fn normalize_required_mode_for_catalog(backend: Option<&str>, mode: &str, available_ids: &[String]) -> String {
    if backend != Some("codex") || mode != CODEX_CANONICAL_FULL_ACCESS_MODE {
        return mode.to_owned();
    }
    let has_canonical = available_ids.iter().any(|id| id == CODEX_CANONICAL_FULL_ACCESS_MODE);
    let has_legacy = available_ids.iter().any(|id| id == CODEX_LEGACY_FULL_ACCESS_MODE);
    if !has_canonical && has_legacy {
        return CODEX_LEGACY_FULL_ACCESS_MODE.to_owned();
    }
    mode.to_owned()
}

/// Read the live mode-catalog ids for normalization. Only consulted when a codex
/// canonical full-access id is being applied (see `resolve_required_runtime_mode`);
/// a catalog read failure returns None so the caller falls back to the requested mode
/// unnormalized (= pre-fix behavior).
async fn live_mode_catalog_ids(agent: &AgentInstance) -> Option<Vec<String>> {
    match agent.get_config_options().await {
        Ok(resp) => Some(
            resp.config_options
                .into_iter()
                .find(|opt| opt.id == "mode")
                .map(|opt| opt.options.into_iter().map(|o| o.value).collect())
                .unwrap_or_default(),
        ),
        Err(err) => {
            warn!(
                error = %err,
                "apply mode: live catalog read failed — applying the requested mode unnormalized"
            );
            None
        }
    }
}

/// Resolve the mode to actually apply. For codex's canonical full-access id, align it
/// to the live catalog (ELECTRON-3Q0); every other backend/mode is returned verbatim
/// without touching the catalog.
async fn resolve_required_runtime_mode(agent: &AgentInstance, backend: Option<&str>, mode: &str) -> String {
    if backend != Some("codex") || mode != CODEX_CANONICAL_FULL_ACCESS_MODE {
        return mode.to_owned();
    }
    let Some(available_ids) = live_mode_catalog_ids(agent).await else {
        return mode.to_owned();
    };
    let effective = normalize_required_mode_for_catalog(backend, mode, &available_ids);
    if effective != mode {
        info!(
            requested = mode,
            effective = %effective,
            "apply mode: aligned codex canonical full-access to the live catalog (ELECTRON-3Q0)"
        );
    }
    effective
}

async fn apply_required_runtime_mode(
    agent: &AgentInstance,
    backend: Option<&str>,
    mode: &str,
) -> Result<RequiredFullAutoApplication, AgentError> {
    // a-pure (ELECTRON-3RQ): for metadata-bearing ACP agents (Kimi et al.),
    // resolve cron's full-auto request to the backend-native YOLO id and apply
    // it look-before-leap. This logic is sunk into aionui-ai-agent because the
    // `yolo_id` it needs is only visible on the ACP manager's metadata.
    if let Some(app) = agent.apply_required_full_auto_mode().await? {
        return Ok(app);
    }
    // Retained legacy path for non-ACP variants (claude/codex Session, aionrs):
    // codex ELECTRON-3Q0 catalog alignment + native pass-through.
    let effective = resolve_required_runtime_mode(agent, backend, mode).await;
    agent.set_config_option("mode", &effective).await?;
    Ok(RequiredFullAutoApplication::Applied { effective })
}

fn send_error_display_message(error: &AgentSendError) -> String {
    error
        .stream_error()
        .detail
        .clone()
        .unwrap_or_else(|| error.stream_error().message.clone())
}

fn turn_attempt_error_message(summary: &TurnAttemptSummary) -> Option<String> {
    summary.terminal_error.as_ref().map(|error| {
        error
            .detail
            .as_deref()
            .filter(|detail| !detail.trim().is_empty())
            .unwrap_or(error.message.as_str())
            .to_owned()
    })
}

async fn record_agent_session_failure(
    service: &ConversationService,
    user_id: &str,
    agent_id: Option<&str>,
    code: &str,
    message: &str,
) {
    let Some(agent_id) = agent_id else {
        return;
    };
    let Some(feedback) = service.agent_availability_feedback() else {
        return;
    };
    if let Err(error) = feedback.record_session_failure(user_id, agent_id, code, message).await {
        warn!(
            user_id,
            agent_id,
            code,
            error = %ErrorChain(&error),
            "Failed to record agent availability session failure"
        );
    }
}

async fn record_agent_session_success(service: &ConversationService, user_id: &str, agent_id: Option<&str>) {
    let Some(agent_id) = agent_id else {
        return;
    };
    let Some(feedback) = service.agent_availability_feedback() else {
        return;
    };
    if let Err(error) = feedback.record_session_success(user_id, agent_id).await {
        warn!(
            user_id,
            agent_id,
            error = %ErrorChain(&error),
            "Failed to record agent availability session success"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_relay::RelayTerminal;

    fn finish_outcome(needs_auth: bool) -> RelayOutcome {
        RelayOutcome {
            system_responses: vec![],
            terminal: RelayTerminal::Finish,
            attempt: TurnAttemptSummary {
                needs_auth,
                ..Default::default()
            },
        }
    }

    fn error_outcome(code: AgentErrorCode) -> RelayOutcome {
        RelayOutcome {
            system_responses: vec![],
            terminal: RelayTerminal::Error {
                code: Some(code),
                retryable: None,
            },
            attempt: TurnAttemptSummary::default(),
        }
    }

    // ELECTRON-3Q0: cron forces codex's canonical full-access id (`agent-full-access`,
    // `full_auto_mode_id`) but codex's LIVE catalog advertises the legacy bare token
    // (`full-access`). The direct-CLI turn-time apply must align the two, mirroring
    // AcpAgentManager reconcile — otherwise `set_config_option` REJECTs
    // ("mode 'agent-full-access' is not one of the available modes") and every cron
    // turn fails before the send.
    #[test]
    fn codex_canonical_full_access_downgrades_to_legacy_when_catalog_lacks_canonical() {
        let ids = vec!["auto".to_string(), "full-access".to_string(), "read-only".to_string()];
        assert_eq!(
            normalize_required_mode_for_catalog(Some("codex"), "agent-full-access", &ids),
            "full-access",
            "canonical id absent but legacy present → downgrade so set_config_option accepts"
        );
    }

    #[test]
    fn codex_canonical_full_access_kept_when_catalog_has_it() {
        let ids = vec!["auto".to_string(), "agent-full-access".to_string()];
        assert_eq!(
            normalize_required_mode_for_catalog(Some("codex"), "agent-full-access", &ids),
            "agent-full-access",
            "a live catalog that carries the canonical id keeps it verbatim"
        );
    }

    #[test]
    fn codex_full_access_left_for_local_reject_when_no_full_access_tier() {
        // No full-access tier at all → leave the value so set_config_option still
        // REJECTs; never silently pick a weaker mode.
        let ids = vec!["auto".to_string(), "read-only".to_string()];
        assert_eq!(
            normalize_required_mode_for_catalog(Some("codex"), "agent-full-access", &ids),
            "agent-full-access"
        );
    }

    #[test]
    fn non_full_access_required_mode_passes_through() {
        let ids = vec!["auto".to_string(), "full-access".to_string()];
        assert_eq!(
            normalize_required_mode_for_catalog(Some("codex"), "auto", &ids),
            "auto",
            "only the canonical full-access id is normalized; other required modes pass through"
        );
    }

    #[test]
    fn non_codex_backend_never_normalized() {
        let ids = vec!["full-access".to_string()];
        assert_eq!(
            normalize_required_mode_for_catalog(Some("claude"), "agent-full-access", &ids),
            "agent-full-access",
            "the codex canonical/legacy mapping must not touch other backends"
        );
    }

    #[test]
    fn empty_catalog_leaves_mode_unchanged() {
        // An empty / not-yet-discovered catalog is permissive at set_config_option,
        // so leave the requested value untouched here.
        assert_eq!(
            normalize_required_mode_for_catalog(Some("codex"), "agent-full-access", &[]),
            "agent-full-access"
        );
    }

    #[test]
    fn needs_auth_empty_turn_is_auth_failure() {
        assert!(terminal_is_auth_failure(&finish_outcome(true)));
    }

    #[test]
    fn plain_finish_is_not_auth_failure() {
        // A generic empty turn (or any normal finish) must NOT flip availability.
        assert!(!terminal_is_auth_failure(&finish_outcome(false)));
    }

    #[test]
    fn explicit_auth_error_codes_are_auth_failure() {
        assert!(terminal_is_auth_failure(&error_outcome(
            AgentErrorCode::UserAgentAuthRequired
        )));
        assert!(terminal_is_auth_failure(&error_outcome(
            AgentErrorCode::UserLlmProviderAuthFailed
        )));
        assert!(terminal_is_auth_failure(&error_outcome(
            AgentErrorCode::UserLlmProviderAwsSsoExpired
        )));
    }

    #[test]
    fn non_auth_errors_are_not_auth_failure() {
        assert!(!terminal_is_auth_failure(&error_outcome(
            AgentErrorCode::UnknownUpstreamError
        )));
        assert!(!terminal_is_auth_failure(&error_outcome(
            AgentErrorCode::UserLlmProviderRateLimited
        )));
        assert!(!terminal_is_auth_failure(&error_outcome(
            AgentErrorCode::UserLlmProviderBillingRequired
        )));
    }
}
