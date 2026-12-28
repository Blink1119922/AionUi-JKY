use aionui_api_types::{
    AutoResetBlockReason, ContextHandoffState, ContextResetReceipt, ContextResetRequest, TeamResetDeferred,
};
use aionui_db::models::MailboxMessageRow;

use super::handoff_directive::{HandoffDecision, local_handoff_path, resolve_handoff};
use super::*;
use crate::context_governance::is_module_completion_lock_disabled;
use crate::mailbox::is_wakeable_message;
use crate::types::ContextGovernanceState;

const OUTBOUND_PAGE_SIZE: i64 = 200;
const RECOVERY_LOOKBACK_MS: i64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExpectedModuleLock {
    epoch: u64,
    locked_at_ms: Option<i64>,
    completed_module_task_id: Option<String>,
}

impl ExpectedModuleLock {
    fn for_agent(agent: &TeamAgent) -> Option<Self> {
        let gov = &agent.context_governance;
        Self::is_eligible(agent.role, agent.deputy, gov).then(|| Self {
            epoch: gov.context_reset_epoch,
            locked_at_ms: gov.locked_at_ms,
            completed_module_task_id: gov.completed_module_task_id.clone(),
        })
    }

    fn is_eligible(role: TeammateRole, deputy: bool, gov: &ContextGovernanceState) -> bool {
        role == TeammateRole::Teammate
            && !deputy
            && !is_module_completion_lock_disabled()
            && gov.awaiting_context_reset
            && gov.auto_reset_attempted_epoch != Some(gov.context_reset_epoch)
    }

    pub(super) fn is_current(&self, role: TeammateRole, deputy: bool, gov: &ContextGovernanceState) -> bool {
        Self::is_eligible(role, deputy, gov)
            && gov.context_reset_epoch == self.epoch
            && gov.locked_at_ms == self.locked_at_ms
            && gov.completed_module_task_id == self.completed_module_task_id
    }

    fn key(&self, team_id: &str, slot_id: &str) -> String {
        format!(
            "auto-gov:{team_id}:{slot_id}:e{}:t{}",
            self.epoch,
            self.locked_at_ms.unwrap_or(0)
        )
    }
}

impl TeamSession {
    pub(crate) async fn maybe_spawn_auto_context_reset(self: &Arc<Self>, slot_id: &str) -> bool {
        let Some(service) = self.upgrade_service() else {
            return false;
        };
        let Ok(agent) = self.scheduler().get_agent(slot_id).await else {
            return false;
        };
        let Some(expected) = ExpectedModuleLock::for_agent(&agent) else {
            return false;
        };
        let work = self.work_coordinator();
        // An existing gate can belong to a committed reset whose governance
        // update still needs recovery.
        if (work.context_reset_busy(slot_id) && work.context_reset_gate(slot_id).is_none())
            || service.capture_published_session(self).is_none()
        {
            work.defer_reset(slot_id, TeamResetDeferred::Queued);
            return false;
        }
        let Some(claim) = self.try_claim_auto_reset(slot_id) else {
            return false;
        };
        let session = Arc::clone(self);
        let slot_id = slot_id.to_owned();
        tokio::spawn(async move {
            let _claim = claim;
            if let Err(error) = service.run_automatic_context_reset(&session, &slot_id, expected).await {
                if matches!(
                    error,
                    TeamError::MemberBusy { .. }
                        | TeamError::ContextResetInFlight
                        | TeamError::ContextResetInterrupted
                        | TeamError::ContextResetUnavailable {
                            availability: TeamContextResetAvailability::Initializing,
                            ..
                        }
                ) {
                    debug!(team_id = session.team_id(), %slot_id, "automatic context reset deferred");
                } else {
                    warn!(
                        team_id = session.team_id(),
                        %slot_id,
                        error_kind = ?std::mem::discriminant(&error),
                        "automatic context reset did not finish"
                    );
                }
            }
        });
        true
    }
}

impl TeamSessionService {
    pub(super) async fn sweep_auto_context_resets(&self, session: &Arc<TeamSession>) {
        if is_module_completion_lock_disabled() {
            return;
        }
        for agent in session.scheduler().list_agents().await {
            if ExpectedModuleLock::for_agent(&agent).is_some() {
                session.maybe_spawn_auto_context_reset(&agent.slot_id).await;
            }
        }
    }

    // Suppress later recovery sweeps too. Manual reset and task reopen clear
    // the existing attempt marker together with the module lock.
    pub(crate) async fn hold_module_lock(&self, session: &TeamSession, slot_id: &str) -> Result<(), TeamError> {
        let agent = session.scheduler().get_agent(slot_id).await?;
        if let Some(expected) = ExpectedModuleLock::for_agent(&agent) {
            self.mutate_agent_context_governance(
                session.user_id(),
                session.team_id(),
                slot_id,
                false,
                |role, deputy, gov| {
                    if expected.is_current(role, deputy, gov) {
                        gov.auto_reset_attempted_epoch = Some(expected.epoch);
                    }
                },
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn capture_auto_reset_turn(
        &self,
        session: &TeamSession,
        slot_id: &str,
        started_at: i64,
        streamed_text: Option<&str>,
    ) -> Result<(), TeamError> {
        let agent = session.scheduler().get_agent(slot_id).await?;
        let Some(expected) = ExpectedModuleLock::for_agent(&agent) else {
            return Ok(());
        };
        let gov = &agent.context_governance;
        if gov.auto_reset_turn_started_at_ms.is_some()
            || expected.locked_at_ms.is_some_and(|locked_at| locked_at < started_at)
            || self.capture_published_session(session).is_none()
        {
            return Ok(());
        }

        let assistant = match streamed_text
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| gov.auto_reset_last_assistant_text.clone())
        {
            Some(text) => Some(text),
            None => {
                self.conversation_port
                    .latest_assistant_message_text(session.user_id(), &agent.conversation_id, Some(started_at))
                    .await?
            }
        };
        let outbound = self
            .latest_completion_outbound(session.team_id(), slot_id, started_at)
            .await?;
        self.mutate_agent_context_governance(
            session.user_id(),
            session.team_id(),
            slot_id,
            false,
            |role, deputy, gov| {
                if expected.is_current(role, deputy, gov) && gov.auto_reset_turn_started_at_ms.is_none() {
                    gov.auto_reset_turn_started_at_ms = Some(started_at);
                    gov.auto_reset_last_assistant_text = assistant;
                    gov.auto_reset_last_outbound_message_id = outbound.map(|row| row.id);
                }
            },
        )
        .await?;
        Ok(())
    }

    pub(super) async fn latest_completion_outbound(
        &self,
        team_id: &str,
        slot_id: &str,
        cutoff_ms: i64,
    ) -> Result<Option<MailboxMessageRow>, TeamError> {
        let mut cursor = None;
        loop {
            let rows = self
                .repo
                .list_messages_by_team_paged(team_id, cursor, PageDirection::Desc, OUTBOUND_PAGE_SIZE)
                .await?;
            if let Some(row) = rows
                .iter()
                .find(|row| row.created_at >= cutoff_ms && row.from_agent_id == slot_id && row.msg_type == "message")
            {
                return Ok(Some(row.clone()));
            }
            let Some(last) = rows.last() else {
                return Ok(None);
            };
            if last.created_at < cutoff_ms || rows.len() < OUTBOUND_PAGE_SIZE as usize {
                return Ok(None);
            }
            cursor = Some(ActivityCursor {
                created_at: last.created_at,
                id: last.id.clone(),
            });
        }
    }

    async fn automatic_handoff_decision(
        &self,
        session: &TeamSession,
        agent: &TeamAgent,
    ) -> Result<HandoffDecision, TeamError> {
        let gov = &agent.context_governance;
        let cutoff_ms = gov
            .auto_reset_turn_started_at_ms
            .or_else(|| {
                gov.locked_at_ms
                    .map(|timestamp| timestamp.saturating_sub(RECOVERY_LOOKBACK_MS))
            })
            .unwrap_or(0);
        let outbound = if let Some(id) = &gov.auto_reset_last_outbound_message_id {
            self.repo
                .list_messages_by_ids(std::slice::from_ref(id))
                .await?
                .into_iter()
                .find(|row| {
                    row.team_id == session.team_id() && row.from_agent_id == agent.slot_id && row.msg_type == "message"
                })
        } else if gov.auto_reset_turn_started_at_ms.is_some() {
            // A sealed turn with no outbound row must stay empty even if a
            // later fix has written a new report.
            None
        } else {
            self.latest_completion_outbound(session.team_id(), &agent.slot_id, cutoff_ms)
                .await?
        };
        let assistant = match gov.auto_reset_last_assistant_text.as_deref() {
            Some(text) => Some(text.to_owned()),
            None if gov.auto_reset_turn_started_at_ms.is_some() => None,
            None => {
                self.conversation_port
                    .latest_assistant_message_text(session.user_id(), &agent.conversation_id, Some(cutoff_ms))
                    .await?
            }
        };
        Ok(resolve_handoff(
            outbound.as_ref().map(|row| row.content.as_str()),
            assistant.as_deref(),
        ))
    }

    pub(super) async fn context_governance_slot_is_idle(
        &self,
        session: &TeamSession,
        slot_id: &str,
    ) -> Result<bool, TeamError> {
        let work = session.work_coordinator();
        if work.context_reset_busy(slot_id) {
            work.defer_reset(slot_id, TeamResetDeferred::Queued);
            return Ok(false);
        }
        let unread = session.mailbox().peek_unread(session.team_id(), slot_id).await?;
        let has_deputy = session.scheduler().has_deputy().await;
        if unread
            .iter()
            .any(|message| is_wakeable_message(message, slot_id, has_deputy))
        {
            work.defer_reset(slot_id, TeamResetDeferred::Unread);
            return Ok(false);
        }
        Ok(!work.context_reset_busy(slot_id) && self.capture_published_session(session).is_some())
    }

    async fn run_automatic_context_reset(
        &self,
        session: &TeamSession,
        slot_id: &str,
        expected: ExpectedModuleLock,
    ) -> Result<(), TeamError> {
        if self.capture_published_session(session).is_none() {
            return Ok(());
        }
        let target = self
            .reset_target(session.user_id(), session.team_id(), slot_id, None)
            .await?;
        if !expected.is_current(target.agent.role, target.agent.deputy, &target.agent.context_governance) {
            return Ok(());
        }
        let key = expected.key(session.team_id(), slot_id);
        if self
            .recover_committed_automatic_reset(&target, session, &expected, &key)
            .await?
        {
            if let Some(state) = self.automatic_handoff_receipt(session, slot_id, &key) {
                Self::notify_automatic_handoff_attention(session, slot_id, &state).await?;
            }
            return Ok(());
        }

        // Recovery settles an already committed clear even if unread work
        // exists. A fresh clear requires an idle slot and an empty inbox.
        if !self.context_governance_slot_is_idle(session, slot_id).await? {
            return Ok(());
        }
        let (handoff_path, handoff) = match self.automatic_handoff_decision(session, &target.agent).await? {
            HandoffDecision::NoHandoff => (None, None),
            HandoffDecision::Blocked(reason, paths) => {
                return self
                    .block_automatic_reset(session, slot_id, &expected, reason, paths)
                    .await;
            }
            HandoffDecision::UsePath(raw) => {
                if let Some(path) = local_handoff_path(&raw)
                    && let Ok(file) = self.verify_reset_handoff_path(&target, Path::new(&path)).await
                    && !file.content_utf8.trim().is_empty()
                {
                    (Some((raw, path)), Some(file))
                } else {
                    return self
                        .block_automatic_reset(
                            session,
                            slot_id,
                            &expected,
                            AutoResetBlockReason::UnreadableFile,
                            vec![raw],
                        )
                        .await;
                }
            }
        };
        if !self.context_governance_slot_is_idle(session, slot_id).await? {
            return Ok(());
        }
        let request = ContextResetRequest {
            handoff_path: handoff_path.as_ref().map(|(_, path)| path.clone()),
            idempotency_key: Some(key.clone()),
        };
        let result = self
            .reset_automatic_context(target, session, expected.clone(), request, handoff)
            .await;
        if let Some((raw, _)) = handoff_path {
            match &result {
                Ok(response) => Self::notify_automatic_handoff_attention(session, slot_id, &response.state).await?,
                Err(TeamError::ContextResetInterrupted) => {
                    if let Some(state) = self.automatic_handoff_receipt(session, slot_id, &key) {
                        Self::notify_automatic_handoff_attention(session, slot_id, &state).await?;
                    }
                }
                Err(TeamError::ContextResetRejected(diagnostic)) if is_handoff_file_diagnostic(*diagnostic) => {
                    return self
                        .block_automatic_reset(
                            session,
                            slot_id,
                            &expected,
                            AutoResetBlockReason::UnreadableFile,
                            vec![raw],
                        )
                        .await;
                }
                _ => {}
            }
        }
        result.map(|_| ())
    }

    async fn block_automatic_reset(
        &self,
        session: &TeamSession,
        slot_id: &str,
        expected: &ExpectedModuleLock,
        reason: AutoResetBlockReason,
        paths: Vec<String>,
    ) -> Result<(), TeamError> {
        if !self.context_governance_slot_is_idle(session, slot_id).await? {
            return Ok(());
        }
        let (agent, blocked) = self
            .mutate_agent_context_governance(
                session.user_id(),
                session.team_id(),
                slot_id,
                true,
                |role, deputy, gov| {
                    if !expected.is_current(role, deputy, gov)
                        || session.work_coordinator().context_reset_busy(slot_id)
                        || self.capture_published_session(session).is_none()
                    {
                        return false;
                    }
                    gov.auto_reset_attempted_epoch = Some(expected.epoch);
                    gov.auto_reset_blocked_reason = Some(reason);
                    gov.auto_reset_candidate_paths = paths;
                    true
                },
            )
            .await?;
        if blocked {
            info!(
                team_id = session.team_id(),
                slot_id,
                epoch = expected.epoch,
                ?reason,
                "automatic team context reset blocked before anchor clear"
            );
            let reason_code = match reason {
                AutoResetBlockReason::MissingPath => "missing_path",
                AutoResetBlockReason::AmbiguousPaths => "ambiguous_paths",
                AutoResetBlockReason::UnreadableFile => "unreadable_file",
            };
            let paths = if agent.context_governance.auto_reset_candidate_paths.is_empty() {
                "无".to_owned()
            } else {
                agent.context_governance.auto_reset_candidate_paths.join("、")
            };
            let notice = format!(
                "队员 {slot_id} 的自动换上下文已阻断，旧上下文仍保留。原因 {reason_code}，候选交接路径 {paths}。请核对并修复交接文件，再对该成员调用 team_clear_agent_context。"
            );
            session.notify_context_governance_notice(slot_id, &notice).await?;
        }
        Ok(())
    }

    pub(super) async fn unlock_committed_automatic_reset(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        expected: &ExpectedModuleLock,
    ) -> Result<Vec<String>, TeamError> {
        let (_, deferred) = self
            .mutate_agent_context_governance(user_id, team_id, slot_id, true, |role, _deputy, gov| {
                // A committed anchor must settle its lock even if the emergency
                // disable switch changed after the anchor transaction.
                if role != TeammateRole::Teammate
                    || !gov.awaiting_context_reset
                    || gov.context_reset_epoch != expected.epoch
                    || gov.locked_at_ms != expected.locked_at_ms
                    || gov.completed_module_task_id != expected.completed_module_task_id
                {
                    return Vec::new();
                }
                gov.unlock_after_context_reset(true)
            })
            .await?;
        Ok(deferred)
    }

    async fn notify_automatic_handoff_attention(
        session: &TeamSession,
        slot_id: &str,
        state: &ContextResetReceipt,
    ) -> Result<(), TeamError> {
        let status = match state.handoff_state {
            ContextHandoffState::FailedAwaitingRetry => "交接读取失败（failed_awaiting_retry）",
            ContextHandoffState::PendingProbeConfirmation => "交接读取待确认（pending_probe_confirmation）",
            _ => return Ok(()),
        };
        let path = state.handoff_path.as_deref().unwrap_or("未提供");
        let notice = format!(
            "队员 {slot_id} 已自动切换到新上下文，{status}，业务未读暂缓投递。交接路径 {path}。请核对文件后对该成员调用 team_retry_agent_handoff。"
        );
        session.notify_context_governance_notice(slot_id, &notice).await
    }
}

fn is_handoff_file_diagnostic(diagnostic: ContextResetDiagnostic) -> bool {
    matches!(
        diagnostic,
        ContextResetDiagnostic::HandoffPathOutsideAllowedRoots
            | ContextResetDiagnostic::HandoffPathReparsePoint
            | ContextResetDiagnostic::HandoffPathUnavailable
            | ContextResetDiagnostic::HandoffNotRegularFile
            | ContextResetDiagnostic::HandoffMultipleLinks
            | ContextResetDiagnostic::HandoffInvalidUtf8
            | ContextResetDiagnostic::HandoffSensitivePath
            | ContextResetDiagnostic::HandoffFileOwnedByAnotherConversation
            | ContextResetDiagnostic::HandoffTooLarge
    )
}

#[cfg(test)]
#[path = "auto_context_reset_tests.rs"]
mod tests;
