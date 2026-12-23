use super::*;
use crate::review_guard::{is_review_task, verify_review_assignment};
use crate::session::attach_member_runtime_after_kill;
use crate::types::{TaskStatus, TeammateStatus};
use aionui_ai_agent::handoff_guard::{HandoffTurnResult, VerifiedHandoffFile};
use aionui_api_types::{SwitchTeamDriverRequest, SwitchTeamDriverResult, TeamDriverSelection};

fn selection(agent: &TeamAgent) -> TeamDriverSelection {
    TeamDriverSelection {
        backend: agent.backend.clone(),
        model: aionui_common::ModelSelectionKind::explicit(Some(&agent.model)).map(str::to_owned),
    }
}
impl TeamSessionService {
    pub async fn switch_driver(
        self: &Arc<Self>,
        user: &str,
        id: &str,
        slot: &str,
        req: SwitchTeamDriverRequest,
    ) -> Result<SwitchTeamDriverResult, TeamError> {
        let team = self.load_owned_team(user, id).await?;
        let agent = team
            .agents
            .iter()
            .find(|a| a.slot_id == slot)
            .ok_or_else(|| TeamError::AgentNotFound(slot.into()))?;
        let supported = |backend: &str| matches!(backend, "codex" | "antigravity" | "claude");
        if !supported(&agent.backend) || !supported(&req.backend) {
            return Err(TeamError::DriverUnsupported);
        }
        let file = match req.handoff_path.as_deref() {
            Some(path) => Some(
                self.verify_reset_handoff_path(
                    &context_reset::ResetTarget::for_member(user, &team, agent),
                    Path::new(path),
                )
                .await?,
            ),
            None => None,
        };
        if agent.backend == req.backend && req.model.as_ref().is_none_or(|m| m == &agent.model) {
            return Ok(SwitchTeamDriverResult {
                slot_id: slot.into(),
                outcome: "unchanged",
                from: selection(agent),
                to: selection(agent),
                context_reset_epoch: agent.context_governance.context_reset_epoch,
                handoff_state: None,
                review_conflicts: vec![],
            });
        }
        self.ensure_session_inner(id, Some(user)).await?;
        let session = self.published_session(id)?;
        let gate = session
            .work_coordinator()
            .begin_driver_switch(slot, req.interrupt_running)
            .map_err(|_| TeamError::DriverSwitchBusy)?;
        let result = async {
            if req.interrupt_running {
                self.interrupt_and_wait_for_driver_switch(user, &session, agent).await?;
            }
            let lock = self.add_agent_locks.entry(id.to_owned()).or_default().clone();
            let membership = lock.lock().await;
            let current = self
                .load_owned_team(user, id)
                .await?
                .agents
                .into_iter()
                .find(|a| a.slot_id == slot)
                .ok_or_else(|| TeamError::AgentNotFound(slot.into()))?;
            if current.backend != agent.backend
                || current.context_governance.context_reset_epoch != agent.context_governance.context_reset_epoch
            {
                return Err(TeamError::DriverSwitchBusy);
            }
            let model = self
                .resolve_slot_model(
                    user,
                    current.assistant_id.as_deref(),
                    Some(&req.backend),
                    req.model.as_deref().unwrap_or(""),
                )
                .await?
                .into_runtime_model();
            let cli = spawn_support::cli_backend_metadata(&self.agent_metadata_repo, user, &req.backend).await?;
            let ty = spawn_support::agent_type_for_backend(cli.as_ref(), &req.backend)?;
            let mode = spawn_support::session_mode_for_backend(&req.backend, ty, cli.as_ref());
            let previous = session.member_runtimes().snapshot(slot);
            let ReserveAttach::Start(lease) = session.member_runtimes().reserve_restart(slot) else {
                return Err(TeamError::DriverSwitchBusy);
            };
            drop(membership);
            if self
                .task_manager
                .kill_and_wait_checked(&current.conversation_id, Some(AgentKillReason::TeamContextReset))
                .await
                .is_err()
            {
                session.member_runtimes().restore_restart(&lease, previous);
                return Err(TeamError::DriverSwitchBusy);
            }
            // Admitted writes can need the membership lock to settle.
            session.seats().revoke_and_fence(slot).await;
            let request = generate_id();
            let membership = lock.lock().await;
            if !session.member_runtimes().owns_attach(&lease) {
                return Err(TeamError::ContextResetInterrupted);
            }
            let current = self
                .load_owned_team(user, id)
                .await?
                .agents
                .into_iter()
                .find(|a| a.slot_id == slot)
                .ok_or_else(|| TeamError::AgentNotFound(slot.into()))?;
            let mut next = current.clone();
            next.model = model;
            next.backend = req.backend.clone();
            next.cli_path = None;
            next.conversation_type = Some(
                if next.backend == "antigravity" {
                    "antigravity"
                } else {
                    "acp"
                }
                .into(),
            );
            next.driver_override = Some(next.backend.clone());
            next.context_governance.context_reset_epoch = next.context_governance.context_reset_epoch.saturating_add(1);
            next.context_governance.last_auto_idle_reset = None;
            next.context_governance.pending_rules_delivery = None;
            next.context_governance.compaction_count = 0;
            next.context_governance.agy_transcript_baseline_count = None;
            next.context_governance.yellow_reminded_epoch = None;
            let ticket = match self.conversation_port.rebind_driver(user, &request, &next, &mode).await {
                Ok(ticket) => ticket,
                Err(error) => {
                    drop(membership);
                    let _ = attach_member_runtime_after_kill(
                        self.clone(),
                        session.clone(),
                        user.into(),
                        current.clone(),
                        self.task_manager.clone(),
                        lease,
                        None,
                    )
                    .await;
                    return Err(error);
                }
            };
            drop(membership);
            let replacement = async {
                session.scheduler().replace_driver_binding(&next).await?;
                let outcome = attach_member_runtime_after_kill(
                    self.clone(),
                    session.clone(),
                    user.into(),
                    next.clone(),
                    self.task_manager.clone(),
                    lease,
                    None,
                )
                .await;
                if !matches!(outcome, AttachOutcome::Ready) {
                    return Err(TeamError::ContextResetInterrupted);
                }
                let handoff = self
                    .switch_handoff(user, &team, &next, &ticket, file.as_deref())
                    .await?;
                let tasks = session.scheduler().list_tasks().await?;
                let mut conflicts = Vec::new();
                for task in tasks.iter().filter(|t| {
                    t.owner.as_deref() == Some(slot)
                        && !matches!(t.status, TaskStatus::Deleted | TaskStatus::Completed)
                        && is_review_task(t)
                }) {
                    if verify_review_assignment(
                        session.scheduler(),
                        Some(self),
                        slot,
                        &task.id,
                        task.metadata.as_ref(),
                        &tasks,
                    )
                    .await
                    .is_err()
                    {
                        conflicts.push(task.id.clone());
                    }
                }
                self.conversation_port
                    .finish_driver_switch(user, &next.conversation_id, Some(&request), false)
                    .await?;
                Ok::<_, TeamError>((handoff, conflicts))
            }
            .await;
            let (handoff_state, review_conflicts) = match replacement {
                Ok(value) => value,
                Err(error) => {
                    warn!(team_id=id,slot_id=slot, %error, "rolling back failed team driver switch");
                    let teardown = self
                        .task_manager
                        .kill_and_wait_checked(&next.conversation_id, Some(AgentKillReason::TeamContextReset))
                        .await;
                    if let Err(error) = &teardown {
                        warn!(
                            team_id = id, slot_id = slot, %error,
                            "replacement runtime exit unconfirmed during driver rollback"
                        );
                    }
                    session.seats().revoke_and_fence(slot).await;
                    let membership = lock.lock().await;
                    self.conversation_port
                        .finish_driver_switch(user, &current.conversation_id, Some(&request), true)
                        .await?;
                    session.scheduler().replace_driver_binding(&current).await?;
                    drop(membership);
                    if let ReserveAttach::Start(lease) = session.member_runtimes().reserve_restart(slot) {
                        if teardown.is_err() {
                            // The database is restored. Keep the seat fenced until a checked retry.
                            let failure = MemberRuntimeFailure {
                                classification: "member_teardown_unconfirmed",
                                public_reason: "Could not confirm the replacement runtime stopped".into(),
                            };
                            if session.member_runtimes().commit_failed(&lease, failure.clone()) {
                                let _ = session.scheduler().set_status(slot, TeammateStatus::Error).await;
                                session.work_coordinator().set_runtime_constraint(
                                    slot,
                                    RuntimeConstraint::Failed {
                                        operation_id: lease.operation_id(),
                                        classification: failure.classification,
                                    },
                                );
                                self.broadcast_agent_runtime_status(
                                    user,
                                    id,
                                    &current,
                                    TeamAgentRuntimeStatus::Failed,
                                    Some(failure.public_reason),
                                );
                                self.refresh_member_runtime_status(&session).await;
                            }
                            return Err(TeamError::DriverSwitchRolledBack);
                        }
                        // Retain a failed/dormant slot if the old runtime is also unavailable.
                        let _ = attach_member_runtime_after_kill(
                            self.clone(),
                            session.clone(),
                            user.into(),
                            current.clone(),
                            self.task_manager.clone(),
                            lease,
                            None,
                        )
                        .await;
                    }
                    return Err(TeamError::DriverSwitchRolledBack);
                }
            };
            info!(team_id=id,slot_id=slot,backend=%next.backend,"team driver switched");
            Ok(SwitchTeamDriverResult {
                slot_id: slot.into(),
                outcome: "switched",
                from: selection(&current),
                to: selection(&next),
                context_reset_epoch: next.context_governance.context_reset_epoch,
                handoff_state,
                review_conflicts,
            })
        }
        .await;
        if result.is_ok() {
            session.work_coordinator().finish_runtime_restart(slot, &gate);
        } else {
            session.work_coordinator().abort_runtime_restart(slot, &gate);
        }
        session.event_loops().notify(slot);
        result
    }

    async fn interrupt_and_wait_for_driver_switch(
        &self,
        user: &str,
        session: &TeamSession,
        agent: &TeamAgent,
    ) -> Result<(), TeamError> {
        let slot = &agent.slot_id;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let mut cancelled = None;
            while !session.work_coordinator().driver_switch_settled(slot) {
                if let Some(turn) = session
                    .work_coordinator()
                    .slot_snapshot(slot)
                    .and_then(|s| s.active_turn_id)
                    && cancelled.as_ref() != Some(&turn)
                {
                    self.cancellation_port
                        .cancel_agent_turn(user, &agent.conversation_id, &turn)
                        .await
                        .map_err(|_| TeamError::DriverSwitchBusy)?;
                    cancelled = Some(turn);
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Ok(())
        })
        .await
        .map_err(|_| TeamError::DriverSwitchBusy)?
    }

    async fn switch_handoff(
        &self,
        user: &str,
        team: &Team,
        agent: &TeamAgent,
        ticket: &AcpAnchorTicket,
        file: Option<&VerifiedHandoffFile>,
    ) -> Result<Option<String>, TeamError> {
        let Some(file) = file else {
            return Ok(None);
        };
        let role = self.reset_role_prompt(team, agent, user).await?;
        match self
            .conversation_port
            .run_context_handoff(user, &agent.conversation_id, ticket, file, &role)
            .await
        {
            HandoffTurnResult::Read => Ok(Some("version_read".into())),
            HandoffTurnResult::Unconfirmed => Ok(Some("pending_probe_confirmation".into())),
            HandoffTurnResult::Failed(_) => Err(TeamError::ContextResetInterrupted),
        }
    }
}
