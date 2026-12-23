use aionui_db::{AcpAnchorTicket, AcpAnchorWrite, lock_acp_session_anchor};
use std::sync::Arc;

use aionui_api_types::AgentErrorCode;
use aionui_common::{AgentKillReason, AgentType, ConversationSource, now_ms};
use aionui_db::{ConversationRowUpdate, SaveRuntimeStateParams};
use tracing::{debug, info, warn};

use crate::convert::string_to_enum;
use crate::service::ConversationService;
use crate::stream_relay::RelayOutcome;
use aionui_ai_agent::{AgentInstance, IWorkerTaskManager};

use crate::runtime_persistence::RuntimeWriteKind;

/// Provenance stage proving that an ACP / Antigravity `UserAgentSessionNotFound`
/// failure actually came from attempting to resume `expected_session_id` (`R11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcpDisownStage {
    /// `get_or_build_task` / `open_session` rejected `expected_session_id` before any turn ran.
    BuildResumeHandshake,
    /// Pre-output turn attempt rejected `expected_session_id` before any visible output/tool effects.
    PreOutputResumeTurn,
}

pub(crate) fn should_clear_persisted_model(error_code: Option<AgentErrorCode>) -> bool {
    matches!(
        error_code,
        Some(AgentErrorCode::UserLlmProviderModelNotFound | AgentErrorCode::UserLlmProviderUnsupportedModel)
    )
}

impl ConversationService {
    async fn clear_conversation_model_seed_after_model_error(
        &self,
        user_id: &str,
        conversation_id: &str,
        error_code: Option<AgentErrorCode>,
    ) {
        if !should_clear_persisted_model(error_code) {
            return;
        }
        if !self
            .runtime_persistence()
            .allows(conversation_id, RuntimeWriteKind::AcpRecoveryCleanup)
        {
            return;
        }

        let row = match self.conversation_repo().get(user_id, conversation_id).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                warn!(
                    conversation_id,
                    error_code = ?error_code,
                    reason = ?AgentKillReason::AgentErrorRecovery,
                    "Conversation ACP model seed clear skipped because conversation row is missing"
                );
                return;
            }
            Err(err) => {
                warn!(
                    conversation_id,
                    error = %err,
                    error_code = ?error_code,
                    reason = ?AgentKillReason::AgentErrorRecovery,
                    "Failed to load conversation before clearing ACP model seed"
                );
                return;
            }
        };

        let mut extra: serde_json::Value = match serde_json::from_str(&row.extra) {
            Ok(extra) => extra,
            Err(err) => {
                warn!(
                    conversation_id,
                    error = %err,
                    error_code = ?error_code,
                    reason = ?AgentKillReason::AgentErrorRecovery,
                    "Conversation ACP model seed clear skipped because extra JSON is invalid"
                );
                return;
            }
        };

        let Some(extra_obj) = extra.as_object_mut() else {
            warn!(
                conversation_id,
                error_code = ?error_code,
                reason = ?AgentKillReason::AgentErrorRecovery,
                "Conversation ACP model seed clear skipped because extra is not an object"
            );
            return;
        };
        let Some(previous_model_value) = extra_obj.remove("current_model_id") else {
            return;
        };
        let previous_model_id = previous_model_value.as_str().map(ToOwned::to_owned);
        if previous_model_id.is_none() {
            warn!(
                conversation_id,
                error_code = ?error_code,
                reason = ?AgentKillReason::AgentErrorRecovery,
                "Conversation ACP model seed was malformed and will be cleared"
            );
        }

        let extra_json = match serde_json::to_string(&extra) {
            Ok(json) => json,
            Err(err) => {
                warn!(
                    conversation_id,
                    ?previous_model_id,
                    error = %err,
                    error_code = ?error_code,
                    reason = ?AgentKillReason::AgentErrorRecovery,
                    "Failed to serialize conversation extra after clearing ACP model seed"
                );
                return;
            }
        };
        let update = ConversationRowUpdate {
            extra: Some(extra_json),
            updated_at: Some(now_ms()),
            ..Default::default()
        };
        if let Err(err) = self.conversation_repo().update(user_id, conversation_id, &update).await {
            warn!(
                conversation_id,
                ?previous_model_id,
                error = %err,
                error_code = ?error_code,
                reason = ?AgentKillReason::AgentErrorRecovery,
                "Failed to clear conversation ACP model seed after provider model error"
            );
            return;
        }

        let source = row
            .source
            .as_deref()
            .and_then(|value| string_to_enum::<ConversationSource>(value).ok());
        self.broadcast_list_changed(user_id, conversation_id, "updated", source.as_ref());
        info!(
            conversation_id,
            ?previous_model_id,
            error_code = ?error_code,
            reason = ?AgentKillReason::AgentErrorRecovery,
            "Conversation ACP model seed cleared after provider model error"
        );
    }

    async fn clear_persisted_acp_model_after_model_error(
        &self,
        user_id: &str,
        conversation_id: &str,
        error_code: Option<AgentErrorCode>,
        captured_ticket: Option<&AcpAnchorTicket>,
    ) -> bool {
        if !should_clear_persisted_model(error_code) {
            return false;
        }
        if !self
            .runtime_persistence()
            .allows(conversation_id, RuntimeWriteKind::AcpRecoveryCleanup)
        {
            return false;
        }

        let params = SaveRuntimeStateParams {
            current_model_id: Some(None),
            ..Default::default()
        };
        let legacy_ticket = AcpAnchorTicket::default();
        let expected = captured_ticket.unwrap_or(&legacy_ticket);
        let Ok(current) = self
            .acp_anchor_write_ticket(user_id, conversation_id, Some(expected))
            .await
        else {
            return false;
        };
        let ticket = captured_ticket.unwrap_or(&current);
        match self
            .acp_session_repo()
            .compare_and_swap_anchor_for_user(user_id, conversation_id, ticket, AcpAnchorWrite::SaveRuntime(params))
            .await
        {
            Ok(true) => {
                info!(
                    user_id,
                    conversation_id,
                    error_code = ?error_code,
                    reason = ?AgentKillReason::AgentErrorRecovery,
                    "ACP persisted model cleared after provider model error"
                );
                true
            }
            Ok(false) => {
                warn!(
                    user_id,
                    conversation_id,
                    error_code = ?error_code,
                    reason = ?AgentKillReason::AgentErrorRecovery,
                    code = "anchor_cas_conflict",
                    "ACP persisted model clear rejected because the anchor moved"
                );
                false
            }
            Err(err) => {
                warn!(
                    user_id,
                    conversation_id,
                    error = %err,
                    error_code = ?error_code,
                    reason = ?AgentKillReason::AgentErrorRecovery,
                    "Failed to clear ACP persisted model after provider model error"
                );
                false
            }
        }
    }

    /// Drop the persisted ACP session id once the agent has disowned it.
    ///
    /// Called from BOTH failure paths: terminal-error eviction and agent task
    /// BUILD failure. The build path is the one that actually mattered for the
    /// reported loop — warmup fails there, so the eviction path never runs.
    ///
    /// The session lives INSIDE that process, so killing it destroys the session
    /// while the id stayed on disk. Every later turn then replayed the dead id at
    /// `session/new`-less warmup and the agent answered `Session not found`,
    /// which is not only wrong but PERMANENT: the real failure (live case: a
    /// missing `Z_AI_API_KEY`, reported once and then never again) became
    /// unreachable because warmup now failed before the prompt was ever sent.
    /// The user saw a retryable USER_AGENT_SESSION_NOT_FOUND that no amount of
    /// retrying could clear.
    ///
    /// Gated on `UserAgentSessionNotFound` — the one code where the agent itself
    /// has declared the id dead. It must NOT be cleared for every terminal error:
    /// a retryable failure triggers an auto-replay rebuild that deliberately
    /// carries the session id forward so the replay resumes the same session
    /// instead of losing the conversation's context (see
    /// `auto_replay_rebuild_keeps_existing_acp_session_id_in_build_options`).
    pub(crate) async fn clear_persisted_acp_session_after_disown(
        &self,
        user_id: &str,
        conversation_id: &str,
        error_code: Option<AgentErrorCode>,
        expected_session_id: Option<&str>,
        stage: Option<AcpDisownStage>,
        captured_ticket: Option<&AcpAnchorTicket>,
    ) {
        if error_code != Some(AgentErrorCode::UserAgentSessionNotFound) {
            return;
        }
        let (Some(expected_sid), Some(stage)) = (expected_session_id.filter(|sid| !sid.is_empty()), stage) else {
            debug!(
                conversation_id,
                ?expected_session_id,
                ?stage,
                "Skipping ACP session anchor clear because expected resume session id or resume stage proof is absent (R11)"
            );
            return;
        };
        if !self
            .runtime_persistence()
            .allows(conversation_id, RuntimeWriteKind::AcpRecoveryCleanup)
        {
            return;
        }

        let legacy_ticket = AcpAnchorTicket {
            expected_prev_session_id: Some(expected_sid.to_owned()),
            ..Default::default()
        };
        let ticket = captured_ticket.unwrap_or(&legacy_ticket);
        if ticket.expected_prev_session_id.as_deref() != Some(expected_sid) {
            return;
        }
        let _commit = lock_acp_session_anchor(conversation_id).await;
        match self
            .acp_session_repo()
            .compare_and_swap_anchor_for_user(user_id, conversation_id, ticket, AcpAnchorWrite::ClearDeadAnchor)
            .await
        {
            Ok(true) => info!(
                conversation_id,
                expected_session_id = expected_sid,
                ?stage,
                reason = ?AgentKillReason::AgentErrorRecovery,
                "Cleared disowned ACP session id via CAS after resume failure"
            ),
            Ok(false) => debug!(
                conversation_id,
                code = "anchor_cas_conflict",
                expected_session_id = expected_sid,
                ?stage,
                "Skipped ACP session id CAS clear because persisted anchor already changed or was cleared"
            ),
            Err(err) => warn!(
                user_id,
                conversation_id,
                expected_session_id = expected_sid,
                ?stage,
                error = %err,
                reason = ?AgentKillReason::AgentErrorRecovery,
                "Failed to conditionally clear persisted ACP session id after task eviction; \
                 the next turn may fail with Session not found"
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn evict_acp_task_after_terminal_error(
        &self,
        user_id: &str,
        conversation_id: &str,
        agent_type: AgentType,
        outcome: &RelayOutcome,
        task_manager: &Arc<dyn IWorkerTaskManager>,
        confirmed_failed_resume_sid: Option<&str>,
        captured_ticket: Option<&AcpAnchorTicket>,
        failed_task: Option<&AgentInstance>,
        required_runtime_model: Option<&str>,
    ) -> bool {
        if !matches!(agent_type, AgentType::Acp | AgentType::Antigravity) || !outcome.terminal.is_error() {
            return false;
        }
        let Some(failed_task) = failed_task else {
            return false;
        };
        let wait = {
            let _commit = lock_acp_session_anchor(conversation_id).await;
            if let Some(ticket) = captured_ticket {
                let displaced = match self.acp_session_repo().get_for_user(user_id, conversation_id).await {
                    Ok(Some(row)) => aionui_db::AcpAnchorControl::decode(&row.session_config)
                        .map(|control| !control.ticket(row.session_id).same_attempt(ticket))
                        .unwrap_or(true),
                    Ok(None) => true,
                    Err(_) => true,
                };
                if displaced {
                    debug!(
                        conversation_id,
                        "Skipping terminal recovery from a displaced ACP attempt"
                    );
                    return false;
                }
            }
            let Some(wait) = task_manager.kill_matching_task_and_wait(
                conversation_id,
                failed_task,
                Some(AgentKillReason::AgentErrorRecovery),
            ) else {
                return false;
            };
            wait
        };

        let started_at = now_ms();
        let error_code = outcome.terminal.code();
        let retryable = outcome.terminal.retryable();
        let disown_stage = confirmed_failed_resume_sid
            .filter(|sid| !sid.is_empty() && outcome.attempt.safe_to_auto_replay())
            .map(|_| AcpDisownStage::PreOutputResumeTurn);
        info!(
            conversation_id,
            ?agent_type,
            error_code = ?error_code,
            retryable = ?retryable,
            reason = ?AgentKillReason::AgentErrorRecovery,
            "ACP task marked unhealthy after terminal error; evicting task"
        );
        if let Err(error) = wait.await {
            warn!(conversation_id, %error, "ACP error recovery teardown unconfirmed");
            return false;
        }
        if let Some(stage) = disown_stage {
            self.clear_persisted_acp_session_after_disown(
                user_id,
                conversation_id,
                error_code,
                confirmed_failed_resume_sid,
                Some(stage),
                captured_ticket,
            )
            .await;
        }
        if required_runtime_model.is_none()
            && agent_type != AgentType::Antigravity
            && should_clear_persisted_model(error_code)
            && let Ok(Some(row)) = self.conversation_repo().get(user_id, conversation_id).await
            && crate::session_mentions::team_id_from_extra_str(&row.extra).is_none()
        {
            let _commit = lock_acp_session_anchor(conversation_id).await;
            if task_manager
                .get_task(conversation_id)
                .is_some_and(|current| !current.is_same_task(failed_task))
            {
                return false;
            }
            if self
                .clear_persisted_acp_model_after_model_error(user_id, conversation_id, error_code, captured_ticket)
                .await
            {
                self.clear_conversation_model_seed_after_model_error(user_id, conversation_id, error_code)
                    .await;
                if let Err(error) = self
                    .clear_runtime_assistant_snapshot_model(user_id, conversation_id)
                    .await
                {
                    warn!(conversation_id, %error, "Failed to clear assistant snapshot model after provider model error");
                }
            }
        }
        info!(
            conversation_id,
            ?agent_type,
            error_code = ?error_code,
            retryable = ?retryable,
            elapsed_ms = now_ms().saturating_sub(started_at),
            reason = ?AgentKillReason::AgentErrorRecovery,
            "ACP task eviction completed after terminal error"
        );
        true
    }
}
