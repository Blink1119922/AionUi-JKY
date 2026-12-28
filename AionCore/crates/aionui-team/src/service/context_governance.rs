use std::sync::atomic::{AtomicI64, Ordering};

use super::handoff_directive::{HandoffDecision, local_handoff_path, resolve_handoff};
use super::*;
use crate::context_governance::{
    YellowCompactionReminder, claim_yellow_reminder, deputy_yellow_level, format_deputy_yellow_alert,
    format_task_assignment_notice, is_task_eligible_for_deferred_wake,
};
use crate::review_guard::{
    is_review_task, missing_reviewer, rejected_review_update, rejection_notice,
    verify_slot_active_review_tasks_before_wake,
};
use crate::task_board::TaskBoard;
use crate::types::{ContextGovernanceState, MailboxMessageType, TeammateStatus};

impl TeamSessionService {
    /// Atomically mutates one member's `context_governance` state under the
    /// per-team `add_agent_locks` mutex:
    /// read latest DB team -> mutate target slot -> persist DB -> sync
    /// `TeammateManager.slots` -> optionally broadcast `team.agentGovernanceChanged`.
    pub(crate) async fn mutate_agent_context_governance<F, R>(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        emit_event: bool,
        mutate: F,
    ) -> Result<(TeamAgent, R), TeamError>
    where
        F: FnOnce(TeammateRole, bool, &mut ContextGovernanceState) -> R,
    {
        let lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;

        self.mutate_locked_governance(user_id, team_id, slot_id, emit_event, mutate)
            .await
    }

    pub(super) async fn mutate_locked_governance<F, R>(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        emit_event: bool,
        mutate: F,
    ) -> Result<(TeamAgent, R), TeamError>
    where
        F: FnOnce(TeammateRole, bool, &mut ContextGovernanceState) -> R,
    {
        let mut team = self.load_owned_team(user_id, team_id).await?;
        let agent = team
            .agents
            .iter_mut()
            .find(|candidate| candidate.slot_id == slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;

        let before = agent.context_governance.clone();
        let result = mutate(agent.role, agent.deputy, &mut agent.context_governance);
        let changed = agent.context_governance != before;
        let updated_agent = agent.clone();

        if changed {
            let agents_json = serde_json::to_string(&team.agents)?;
            self.repo
                .update_team(
                    user_id,
                    team_id,
                    &UpdateTeamParams {
                        agents: Some(agents_json),
                        ..Default::default()
                    },
                )
                .await?;

            self.publish_governance(user_id, team_id, &updated_agent, emit_event)
                .await;
        }

        Ok((updated_agent, result))
    }

    pub(super) async fn publish_governance(
        &self,
        user_id: &str,
        team_id: &str,
        updated_agent: &TeamAgent,
        emit_event: bool,
    ) {
        let slot_id = updated_agent.slot_id.as_str();
        if let Some(session) = self.sessions.get(team_id) {
            session
                .session
                .work_coordinator()
                .update_deliverable(slot_id, updated_agent.context_governance.locked_at_ms);
        }
        if let Some(session) = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session))
            && let Err(error) = session
                .scheduler()
                .update_agent_context_governance(slot_id, updated_agent.context_governance.clone())
                .await
        {
            warn!(
                team_id,
                slot_id,
                error = %error,
                "failed to sync updated context governance into live scheduler slot"
            );
        }

        if emit_event {
            TeamEventEmitter::new(team_id.to_owned(), user_id.to_owned(), self.broadcaster.clone())
                .broadcast_agent_governance_changed(updated_agent);
        }
    }

    pub(crate) async fn lock_agent_after_module_completion(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        task_id: &str,
        task_subject: &str,
    ) -> Result<TeamAgent, TeamError> {
        static LAST_MODULE_LOCK_MS: AtomicI64 = AtomicI64::new(0);
        let (agent, _) = self
            .mutate_agent_context_governance(user_id, team_id, slot_id, true, |role, deputy, gov| {
                // If the teammate is already locked (e.g., completing a `[fix]` patch task),
                // preserve the original completed module task ID, subject, and lock timestamp
                // so Lead can still reopen the original module task.
                if role != TeammateRole::Teammate || deputy || gov.awaiting_context_reset {
                    return;
                }
                // Reopening the same task does not advance the context epoch.
                // Give each new lock a distinct timestamp even within one clock tick.
                let now = now_ms();
                let previous = LAST_MODULE_LOCK_MS
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |previous| {
                        Some(now.max(previous.saturating_add(1)))
                    })
                    .expect("module lock timestamp update always returns a value");
                gov.awaiting_context_reset = true;
                gov.clear_auto_reset_attempt();
                gov.completed_module_task_id = Some(task_id.to_owned());
                gov.completed_module_subject = Some(task_subject.to_owned());
                gov.locked_at_ms = Some(now.max(previous.saturating_add(1)));
            })
            .await?;
        Ok(agent)
    }

    pub(crate) async fn unlock_agent_after_task_reopen(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
    ) -> Result<TeamAgent, TeamError> {
        // Keep `deferred_wake_task_ids` persisted until `dispatch_deferred_task_wakes`
        // confirms each task is either delivered or no longer eligible, so a transient
        // `list_tasks` or delivery failure never drops deferred wakes.
        let (agent, deferred) = self
            .mutate_agent_context_governance(user_id, team_id, slot_id, true, |_role, _deputy, gov| {
                let deferred = gov.deferred_wake_task_ids.clone();
                gov.awaiting_context_reset = false;
                gov.completed_module_task_id = None;
                gov.completed_module_subject = None;
                gov.locked_at_ms = None;
                gov.clear_auto_reset_attempt();
                deferred
            })
            .await?;
        if !deferred.is_empty() {
            let session = self.published_session(team_id).ok();
            self.dispatch_deferred_task_wakes(user_id, team_id, slot_id, session.as_deref(), &deferred)
                .await;
        }
        Ok(agent)
    }

    /// Clears the module-completion lock after a context reset commits.
    ///
    /// When `bump_epoch` is `true` (fresh reset, not an idempotent same-key
    /// attach retry), advances `context_reset_epoch` and resets compaction
    /// counters. Returns any deferred downstream task IDs to wake on the fresh
    /// context (kept persisted until settled by `dispatch_deferred_task_wakes`).
    pub(crate) async fn unlock_agent_after_context_reset(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        bump_epoch: bool,
    ) -> Vec<String> {
        match self
            .mutate_agent_context_governance(user_id, team_id, slot_id, true, |_role, _deputy, gov| {
                gov.unlock_after_context_reset(bump_epoch)
            })
            .await
        {
            Ok((_, deferred)) => deferred,
            Err(error) => {
                warn!(
                    team_id,
                    slot_id,
                    error = %error,
                    "failed to clear agent context governance lock after context reset commit"
                );
                Vec::new()
            }
        }
    }

    pub(crate) async fn record_deferred_wake_task(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        task_id: &str,
    ) -> Result<(), TeamError> {
        self.mutate_agent_context_governance(user_id, team_id, slot_id, false, |role, _deputy, gov| {
            if role != TeammateRole::Teammate {
                return;
            }
            if !gov.deferred_wake_task_ids.iter().any(|existing| existing == task_id) {
                gov.deferred_wake_task_ids.push(task_id.to_owned());
            }
        })
        .await?;
        Ok(())
    }

    pub(crate) async fn increment_fix_pass_count(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
    ) -> Result<(), TeamError> {
        self.mutate_agent_context_governance(user_id, team_id, slot_id, false, |role, _deputy, gov| {
            if role != TeammateRole::Teammate {
                return;
            }
            gov.fix_pass_count = gov.fix_pass_count.saturating_add(1);
        })
        .await?;
        Ok(())
    }

    /// Atomically increments a member's `compaction_count` by `delta` (used for
    /// event-driven backends such as Claude `compact_boundary` and Codex
    /// `contextCompaction`/`thread/compacted`) and broadcasts
    /// `team.agentGovernanceChanged`. Applies to both Lead and Teammates so the
    /// UI can show the gentle yellow dot on any member.
    pub async fn record_agent_compaction_delta(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        delta: u64,
    ) -> Result<TeamAgent, TeamError> {
        let (agent, _) = self
            .mutate_agent_context_governance(user_id, team_id, slot_id, true, |_role, _deputy, gov| {
                if delta > 0 {
                    gov.compaction_count = gov.compaction_count.saturating_add(delta);
                }
            })
            .await?;
        Ok(agent)
    }

    /// Atomically syncs an absolute compaction count observed from an external
    /// source (AionRS `compact_count` excluding `microcompact_count`, or AGY
    /// transcript `<COMPACTED_HISTORY>` block count) into `ContextGovernanceState`
    /// and broadcasts `team.agentGovernanceChanged` when the count advances.
    ///
    /// Monotonically non-decreasing within one `context_reset_epoch` (only
    /// `unlock_agent_after_context_reset` resets the counter to `0`), so a
    /// transiently missing or unreadable transcript never wipes recorded counts.
    pub async fn sync_agent_compaction_count(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        observed_count: u64,
    ) -> Result<TeamAgent, TeamError> {
        let (agent, _) = self
            .mutate_agent_context_governance(user_id, team_id, slot_id, true, |_role, _deputy, gov| {
                let effective = observed_count.saturating_sub(gov.agy_transcript_baseline_count.unwrap_or(0));
                if effective > gov.compaction_count {
                    gov.compaction_count = effective;
                }
            })
            .await?;
        Ok(agent)
    }

    /// Refreshes external absolute compaction counters for AionRS or Antigravity
    /// members (from `aionrs_context_usage._meta.compact_count` / live engine or
    /// AGY `transcript.jsonl`) and syncs any increase into governance state.
    pub(crate) async fn refresh_agent_external_compaction_count(
        &self,
        user_id: &str,
        team_id: &str,
        agent: &TeamAgent,
    ) -> Result<Option<TeamAgent>, TeamError> {
        let is_aionrs = agent.backend.eq_ignore_ascii_case("aionrs")
            || agent
                .conversation_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("aionrs"));
        let is_antigravity = agent.backend.eq_ignore_ascii_case("antigravity")
            || agent
                .conversation_type
                .as_deref()
                .is_some_and(|kind| kind.eq_ignore_ascii_case("antigravity"));
        if !is_aionrs && !is_antigravity {
            return Ok(None);
        }

        let facts = self
            .conversation_port
            .conversation_compaction_facts(user_id, &agent.conversation_id)
            .await?;

        if is_aionrs {
            if let Some(compact_count) = facts.aionrs_compact_count {
                return self
                    .sync_agent_compaction_count(user_id, team_id, &agent.slot_id, compact_count)
                    .await
                    .map(Some);
            }
            return Ok(None);
        }

        let Some(session_id) = facts.acp_session_id else {
            return Ok(None);
        };
        let cli_program = facts.antigravity_cli_program.or_else(|| {
            agent
                .cli_path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        });
        let observed = self
            .agy_compaction_scanner
            .count_for_session_async(session_id, cli_program)
            .await;
        if observed > 0 {
            return self
                .sync_agent_compaction_count(user_id, team_id, &agent.slot_id, observed)
                .await
                .map(Some);
        }
        Ok(None)
    }

    /// Atomically claims the reminder for the member's current compaction level.
    pub(crate) async fn claim_yellow_compaction_reminder(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
    ) -> Result<Option<YellowCompactionReminder>, TeamError> {
        let (_, claimed) = self
            .mutate_agent_context_governance(user_id, team_id, slot_id, true, claim_yellow_reminder)
            .await?;
        Ok(claimed)
    }

    pub(crate) async fn capture_deputy_yellow_handoff(
        &self,
        session: &TeamSession,
        slot_id: &str,
        started_at: i64,
        streamed_text: Option<&str>,
    ) -> Result<(), TeamError> {
        let agent = session.scheduler().get_agent(slot_id).await?;
        let gov = &agent.context_governance;
        if !agent.deputy || deputy_yellow_level(gov.compaction_count).is_none() {
            return Ok(());
        }
        let outbound = self
            .latest_completion_outbound(session.team_id(), slot_id, started_at)
            .await?;
        let stored_text = if streamed_text.is_none() {
            self.conversation_port
                .latest_assistant_message_text(session.user_id(), &agent.conversation_id, Some(started_at))
                .await?
        } else {
            None
        };
        let decision = resolve_handoff(
            outbound.as_ref().map(|row| row.content.as_str()),
            streamed_text.or(stored_text.as_deref()),
        );
        let path = match decision {
            HandoffDecision::NoHandoff => return Ok(()),
            HandoffDecision::Blocked(..) => None,
            HandoffDecision::UsePath(raw) => {
                let target = self
                    .reset_target(session.user_id(), session.team_id(), slot_id, None)
                    .await?;
                match local_handoff_path(&raw) {
                    Some(path)
                        if self
                            .verify_reset_handoff_path(&target, Path::new(&path))
                            .await
                            .is_ok_and(|file| !file.content_utf8.trim().is_empty()) =>
                    {
                        Some(path)
                    }
                    _ => None,
                }
            }
        };
        self.mutate_agent_context_governance(
            session.user_id(),
            session.team_id(),
            slot_id,
            false,
            |_, deputy, current| {
                if deputy
                    && current.context_reset_epoch == gov.context_reset_epoch
                    && self.capture_published_session(session).is_some()
                {
                    current.deputy_yellow_handoff_path = path;
                }
            },
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn notify_deputy_yellow_at_idle(
        &self,
        session: &TeamSession,
        slot_id: &str,
    ) -> Result<(), TeamError> {
        let agent = session.scheduler().get_agent(slot_id).await?;
        let gov = &agent.context_governance;
        if !agent.deputy
            || agent.status != Some(TeammateStatus::Idle)
            || deputy_yellow_level(gov.compaction_count).unwrap_or(0)
                <= gov.deputy_yellow_lead_notified_level.unwrap_or(0)
            || !self.context_governance_slot_is_idle(session, slot_id).await?
        {
            return Ok(());
        }
        let (deputy, claimed) = self
            .mutate_agent_context_governance(
                session.user_id(),
                session.team_id(),
                slot_id,
                false,
                |_, deputy, current| {
                    let level = deputy_yellow_level(current.compaction_count)?;
                    if !deputy
                        || current.context_reset_epoch != gov.context_reset_epoch
                        || current.deputy_yellow_lead_notified_level.unwrap_or(0) >= level
                        || session.work_coordinator().context_reset_busy(slot_id)
                        || self.capture_published_session(session).is_none()
                    {
                        return None;
                    }
                    let previous = current.deputy_yellow_lead_notified_level.replace(level);
                    Some((level, previous))
                },
            )
            .await?;
        let Some((level, previous)) = claimed else {
            return Ok(());
        };
        // Work may have arrived while the claim was being persisted. Release
        // the claim so the next settlement can notify at an actual idle point.
        let idle = self.context_governance_slot_is_idle(session, slot_id).await;
        if !matches!(idle, Ok(true)) {
            self.mutate_agent_context_governance(
                session.user_id(),
                session.team_id(),
                slot_id,
                false,
                |_, _, current| {
                    if current.context_reset_epoch == gov.context_reset_epoch
                        && current.deputy_yellow_lead_notified_level == Some(level)
                    {
                        current.deputy_yellow_lead_notified_level = previous;
                    }
                },
            )
            .await?;
            return idle.map(|_| ());
        }
        session
            .notify_context_governance_notice(slot_id, &format_deputy_yellow_alert(&deputy))
            .await
    }

    /// Handles compaction activity observed on a conversation outside the team
    /// event loop (for example, a manual `/compact` sent directly to a member's
    /// conversation or an out-of-turn compaction frame).
    pub async fn handle_external_conversation_compaction(
        &self,
        user_id: &str,
        conversation_id: &str,
        compaction_delta: u64,
    ) {
        let Some((team_id, agent)) = self.resolve_team_agent_for_conversation(user_id, conversation_id).await else {
            return;
        };

        if compaction_delta > 0
            && let Err(error) = self
                .record_agent_compaction_delta(user_id, &team_id, &agent.slot_id, compaction_delta)
                .await
        {
            warn!(
                team_id = %team_id,
                slot_id = %agent.slot_id,
                conversation_id,
                compaction_delta,
                error = %error,
                "failed to record external conversation compaction delta"
            );
        }

        if let Err(error) = self
            .refresh_agent_external_compaction_count(user_id, &team_id, &agent)
            .await
        {
            warn!(
                team_id = %team_id,
                slot_id = %agent.slot_id,
                conversation_id,
                error = %error,
                "failed to refresh external conversation compaction count"
            );
        }
    }

    async fn resolve_team_agent_for_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Option<(String, TeamAgent)> {
        let live_sessions = self
            .sessions
            .iter()
            .filter(|entry| entry.session.user_id() == user_id)
            .map(|entry| (entry.key().clone(), Arc::clone(&entry.session)))
            .collect::<Vec<_>>();
        for (team_id, session) in live_sessions {
            if let Some(agent) = session
                .scheduler()
                .list_agents()
                .await
                .into_iter()
                .find(|candidate| candidate.conversation_id == conversation_id)
            {
                return Some((team_id, agent));
            }
        }

        let binding = self
            .conversation_port
            .lookup_team_binding_by_conversation(conversation_id)
            .await
            .ok()
            .flatten()?;
        if binding.user_id != user_id {
            return None;
        }
        let team_id = binding.team_id?;
        let team = self.load_owned_team(user_id, &team_id).await.ok()?;
        let agent = team
            .agents
            .into_iter()
            .find(|candidate| candidate.conversation_id == conversation_id)?;
        Some((team_id, agent))
    }

    pub(crate) async fn notify_deferred_task_wake(
        &self,
        team_id: &str,
        source_slot_id: &str,
        content: &str,
    ) -> Result<(), TeamError> {
        self.published_session(team_id)?
            .notify_context_governance_notice(source_slot_id, content)
            .await
    }

    /// Re-emits task assignment notices for deferred downstream tasks that are
    /// still owned by `slot_id`, non-terminal, and unblocked after a context
    /// reset unlocks the teammate.
    pub(crate) fn dispatch_deferred_task_wakes<'a>(
        &'a self,
        user_id: &'a str,
        team_id: &'a str,
        slot_id: &'a str,
        session: Option<&'a TeamSession>,
        deferred_task_ids: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.dispatch_deferred_task_wakes_inner(user_id, team_id, slot_id, session, deferred_task_ids)
                .await;
        })
    }

    async fn dispatch_deferred_task_wakes_inner(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        session: Option<&TeamSession>,
        deferred_task_ids: &[String],
    ) {
        if deferred_task_ids.is_empty() {
            return;
        }
        let (board, mailbox, offline_team, lead_slot_id) = if let Some(session) = session {
            (
                Arc::clone(session.task_board()),
                Arc::clone(session.mailbox()),
                None,
                session.scheduler().find_lead_slot_id().await,
            )
        } else {
            let team = match self.load_owned_team(user_id, team_id).await {
                Ok(team) => team,
                Err(error) => {
                    warn!(team_id, slot_id, error = %error, "failed to load roster for offline deferred wake");
                    return;
                }
            };
            let lead = team.lead_agent_id.clone();
            let offline_board = Arc::new(
                TaskBoard::new_for_user(self.repo.clone(), user_id).with_events(Arc::new(TeamEventEmitter::new(
                    team_id.to_owned(),
                    user_id.to_owned(),
                    self.broadcaster.clone(),
                ))),
            );
            let offline_mailbox = Arc::new(crate::mailbox::Mailbox::new_for_user(
                self.repo.clone(),
                user_id.to_owned(),
            ));
            (offline_board, offline_mailbox, Some(team), lead)
        };
        let lead_slot_id = lead_slot_id.filter(|lead| lead != slot_id);
        let mut settled_task_ids = Vec::new();

        for task_id in deferred_task_ids {
            let tasks = match board.list_tasks(team_id).await {
                Ok(tasks) => tasks,
                Err(error) => {
                    warn!(team_id, slot_id, error = %error, "failed to load tasks for deferred post-reset wake");
                    break;
                }
            };
            let Some(task) = tasks
                .iter()
                .find(|task| task.id == *task_id && is_task_eligible_for_deferred_wake(task, slot_id))
            else {
                settled_task_ids.push(task_id.clone());
                continue;
            };
            let notice = format_task_assignment_notice(task);
            let result = async {
                if let (Some(session), Some(lead)) = (session, lead_slot_id.as_deref()) {
                    match session
                        .send_agent_message_from_agent(lead, slot_id, &notice, None, None)
                        .await
                    {
                        Ok(_) => return Ok(()),
                        Err(TeamError::MemberRuntimeFailed { .. }) => {}
                        Err(error) => return Err(error),
                    }
                }

                let agent = if let Some(session) = session {
                    session.scheduler().get_agent(slot_id).await?
                } else {
                    offline_team
                        .as_ref()
                        .and_then(|team| team.agents.iter().find(|agent| agent.slot_id == slot_id))
                        .cloned()
                        .ok_or_else(|| missing_reviewer(&task.id, slot_id))?
                };
                verify_slot_active_review_tasks_before_wake(Some(self), &agent, &tasks, &notice).await?;
                mailbox
                    .write(
                        team_id,
                        slot_id,
                        lead_slot_id.as_deref().unwrap_or("team_system"),
                        MailboxMessageType::Message,
                        &notice,
                        None,
                    )
                    .await?;
                Ok(())
            }
            .await;

            match result {
                Ok(()) => {
                    info!(team_id, slot_id, task_id, "deferred task wake delivered");
                    settled_task_ids.push(task_id.clone());
                }
                Err(TeamError::ReviewGuardRejected { message, .. }) if is_review_task(task) => {
                    let update = rejected_review_update(slot_id, &message);
                    match board.update_task_matching(team_id, task_id, &update, Some(task)).await {
                        Ok(Some(_)) => {
                            settled_task_ids.push(task_id.clone());
                            let notice = rejection_notice(task_id, slot_id, &message);
                            let notification = if let Some(session) = session {
                                session.notify_context_governance_notice(slot_id, &notice).await
                            } else if let Some(receiver) = offline_team.as_ref().and_then(|team| {
                                crate::scheduler::TeammateManager::governance_target_in_roster(&team.agents, slot_id)
                            }) {
                                mailbox
                                    .write(
                                        team_id,
                                        receiver,
                                        "team_system",
                                        MailboxMessageType::Message,
                                        &notice,
                                        None,
                                    )
                                    .await
                                    .map(|_| ())
                            } else {
                                Ok(())
                            };
                            if let Err(error) = notification {
                                warn!(team_id, slot_id, task_id, error = %error, "failed to notify lead of rejected deferred review");
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            warn!(team_id, slot_id, task_id, error = %error, "failed to persist rejected deferred review");
                        }
                    }
                }
                Err(TeamError::ReviewGuardRejected { code, .. }) => {
                    warn!(
                        team_id,
                        slot_id, task_id, code, "review guard blocked deferred task delivery"
                    );
                }
                Err(error) => {
                    warn!(team_id, slot_id, task_id, error = %error, "failed to dispatch deferred task wake");
                }
            }
        }

        if !settled_task_ids.is_empty() {
            let _ = self
                .mutate_agent_context_governance(user_id, team_id, slot_id, false, |_role, _deputy, gov| {
                    gov.deferred_wake_task_ids
                        .retain(|id| !settled_task_ids.iter().any(|settled| settled == id));
                })
                .await;
        }
    }
}
