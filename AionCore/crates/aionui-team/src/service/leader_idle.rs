use super::*;
use crate::mailbox::{Mailbox, is_wakeable_message};
use aionui_api_types::{
    LeaderAutoIdleResetReceipt, LeaderIdleResetGlobalPolicy as Global, LeaderIdleResetReason,
    TeamLeaderIdleResetPolicy as Policy,
};
use aionui_db::{IClientPreferenceRepository, LEADER_IDLE_PREFIX, SqliteLeaderIdleStore};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct IdleDecision {
    pub receipt: LeaderAutoIdleResetReceipt,
    pub require_no_active_tasks: bool,
}

fn policy_key(team: Option<&str>) -> String {
    match team {
        Some(id) => format!("{LEADER_IDLE_PREFIX}team.{id}"),
        None => format!("{LEADER_IDLE_PREFIX}global"),
    }
}

fn effective(global: Global, team: Policy) -> Result<Global, TeamError> {
    let policy = match team {
        Policy::Inherit {} => global,
        Policy::Disabled {} => Global::default(),
        Policy::Custom {
            idle_hours,
            require_no_active_tasks,
        } => Global {
            enabled: true,
            idle_hours,
            require_no_active_tasks,
        },
    };
    if !(1..=720).contains(&policy.idle_hours) {
        return Err(TeamError::InvalidRequest("idle_hours must be between 1 and 720".into()));
    }
    Ok(policy)
}

/// Hold the same exclusive slot gate as a restart, without restarting the
/// process. A direct Cron turn owns no mailbox batch. Releasing on Drop also
/// lets queued Team messages proceed after cancellation or failed dispatch.
pub struct LeaderCronTurn {
    session: Arc<TeamSession>,
    agent: TeamAgent,
    gate: crate::work_coordinator::RuntimeRestartGate,
    deputy: Option<String>,
    pub role_prompt: Option<String>,
}

impl Drop for LeaderCronTurn {
    fn drop(&mut self) {
        let slot = &self.agent.slot_id;
        self.session.work_coordinator().abort_runtime_restart(slot, &self.gate);
        self.session.event_loops().notify(slot);
    }
}

impl LeaderCronTurn {
    pub async fn delivered(self) {
        if self.role_prompt.is_none() {
            return;
        }
        let anchor = self
            .session
            .current_backend_session_anchor(&self.agent.conversation_id)
            .await;
        self.session
            .scheduler()
            .set_handoff_role_prompt_anchor(&self.agent.slot_id, anchor, self.deputy.as_deref())
            .await;
    }
}

impl TeamSessionService {
    pub fn start_leader_idle_sweeper(&self, store: SqliteLeaderIdleStore) {
        if self.leader_idle.set(store).is_err() {
            return;
        }
        let weak = self.self_ref.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                let Some(service) = weak.upgrade() else { break };
                if let Err(error) = service.sweep_idle_leaders(now_ms()).await {
                    warn!(%error, "leader idle sweep failed");
                }
            }
        });
    }

    fn idle_store(&self) -> Result<&SqliteLeaderIdleStore, TeamError> {
        self.leader_idle.get().ok_or(TeamError::ContextResetInterrupted)
    }

    async fn read_idle_policy<P: serde::de::DeserializeOwned>(
        &self,
        user: &str,
        team: Option<&str>,
        fallback: P,
    ) -> Result<P, TeamError> {
        let rows = self
            .idle_store()?
            .preferences
            .get_by_keys(user, &[&policy_key(team)])
            .await?;
        match rows.first() {
            Some(row) => Ok(serde_json::from_str(&row.value)?),
            None => Ok(fallback),
        }
    }

    pub(crate) async fn global_idle_policy(&self, user: &str) -> Result<Global, TeamError> {
        effective(
            self.read_idle_policy(user, None, Global::default()).await?,
            Policy::Inherit {},
        )
    }

    pub(crate) async fn set_global_idle_policy(&self, user: &str, policy: Global) -> Result<Global, TeamError> {
        effective(policy, Policy::Inherit {})?;
        self.idle_store()?
            .preferences
            .upsert_batch(user, &[(&policy_key(None), &serde_json::to_string(&policy)?)])
            .await?;
        Ok(policy)
    }

    pub(crate) async fn team_idle_policy(&self, user: &str, team: &str) -> Result<Policy, TeamError> {
        self.load_owned_team(user, team).await?;
        let policy = self.read_idle_policy(user, Some(team), Policy::Inherit {}).await?;
        effective(Global::default(), policy)?;
        Ok(policy)
    }

    pub(crate) async fn set_team_idle_policy(
        &self,
        user: &str,
        team: &str,
        policy: Policy,
    ) -> Result<Policy, TeamError> {
        self.load_owned_team(user, team).await?;
        effective(Global::default(), policy)?;
        let prefs = &self.idle_store()?.preferences;
        let key = policy_key(Some(team));
        if matches!(policy, Policy::Inherit {}) {
            prefs.delete_keys(user, &[&key]).await?;
        } else {
            prefs
                .upsert_batch(user, &[(&key, &serde_json::to_string(&policy)?)])
                .await?;
        }
        Ok(policy)
    }

    pub(super) async fn remove_idle_policy(&self, user: &str, team: &str) {
        if let Some(store) = self.leader_idle.get()
            && let Err(error) = store.preferences.delete_keys(user, &[&policy_key(Some(team))]).await
        {
            warn!(team, %error, "could not remove deleted team's idle policy");
        }
    }

    pub async fn sweep_idle_leaders(&self, now: i64) -> Result<(), TeamError> {
        for (user, team) in self.idle_store()?.active_teams().await? {
            self.check_idle_leader(&user, &team, None, now).await;
        }
        Ok(())
    }

    pub async fn before_existing_cron(
        &self,
        user: &str,
        conversation: &str,
        now: i64,
    ) -> Result<Option<LeaderCronTurn>, TeamError> {
        let Some((team_id, archived)) = self.idle_store()?.team_for_conversation(user, conversation).await? else {
            return Ok(None);
        };
        let team = self.load_owned_team(user, &team_id).await?;
        let Some(lead) = team
            .agents
            .iter()
            .find(|a| a.role == TeammateRole::Lead && a.conversation_id == conversation)
        else {
            return Ok(None);
        };
        if archived {
            return Err(TeamError::RuntimeNotReady {
                conversation_id: conversation.into(),
            });
        }
        self.check_idle_leader(user, &team_id, Some(conversation), now).await;
        // Reconcile even when the policy is disabled: a previous sweep or idle
        // collection may already have revoked the seat.
        self.ensure_session_inner(&team_id, Some(user)).await?;
        let session = self.published_session(&team_id)?;
        let slot = &lead.slot_id;
        let agent = session.scheduler().get_agent(slot).await?;
        let gate = session
            .work_coordinator()
            .begin_runtime_restart(slot)
            .map_err(|_| TeamError::MemberBusy {
                team_id: team_id.clone(),
                slot_id: slot.clone(),
                conversation_id: conversation.into(),
            })?;
        let mut turn = LeaderCronTurn {
            session,
            agent,
            gate,
            deputy: None,
            role_prompt: None,
        };
        let session = &turn.session;
        let Some(native) = session.seats().mcp_enabled(slot, conversation) else {
            return Err(TeamError::RuntimeNotReady {
                conversation_id: conversation.into(),
            });
        };
        if turn.agent.role != TeammateRole::Lead
            || turn.agent.conversation_id != conversation
            || !matches!(session.member_runtimes().snapshot(slot), MemberRuntimeSnapshot::Ready)
            || self.task_manager.get_task(conversation).is_none()
        {
            return Err(TeamError::RuntimeNotReady {
                conversation_id: conversation.into(),
            });
        }
        let anchor = session.current_backend_session_anchor(conversation).await;
        if session
            .scheduler()
            .needs_role_prompt_for_anchor(slot, anchor.as_deref())
            .await
        {
            let members = session.scheduler().list_agents().await;
            turn.deputy = crate::types::deputy_slot(&members).map(|a| a.slot_id.clone());
            let transport = if native {
                TeamToolTransport::Mcp
            } else {
                TeamToolTransport::CliAssumed
            };
            turn.role_prompt = Some(crate::prompts::build_lead_prompt_for_transport(
                &turn.agent,
                &team.name,
                &members,
                &[],
                transport,
            ));
        }
        Ok(Some(turn))
    }

    pub(super) async fn check_idle_leader(&self, user: &str, team: &str, conversation: Option<&str>, now: i64) {
        if self.leader_idle.get().is_none() {
            return;
        }
        if let Err(error) = self.maybe_auto_reset_idle_leader(user, team, conversation, now).await {
            warn!(team, %error, "skipped idle leader reset");
        }
    }

    async fn maybe_auto_reset_idle_leader(
        &self,
        user: &str,
        team_id: &str,
        conversation: Option<&str>,
        now: i64,
    ) -> Result<(), TeamError> {
        let team = self.load_owned_team(user, team_id).await?;
        let Some(agent) = team.agents.iter().find(|a| a.role == TeammateRole::Lead) else {
            return Ok(());
        };
        if conversation.is_some_and(|id| id != agent.conversation_id)
            || !context_reset::is_leader_context_reset_whitelisted_backend(agent)
        {
            return Ok(());
        }
        let _check = self.serialize_idle_check(team_id, &agent.slot_id).await;
        let session = self.published_session(team_id).ok();
        let Some(decision) = self
            .idle_eligibility(user, &team, session.as_deref(), now, None)
            .await?
        else {
            return Ok(());
        };
        if !self
            .conversation_port
            .supports_acp_context_reset(user, &agent.conversation_id)
            .await?
        {
            return Ok(());
        }
        self.reset_idle_leader(user, &team, agent, decision).await
    }

    // Called before reservation and again under membership + slot locks. Only
    // the gate installed by this exact reset is exempt from the busy check.
    pub(super) async fn idle_eligibility(
        &self,
        user: &str,
        team: &Team,
        session: Option<&TeamSession>,
        now: i64,
        own_gate: Option<&str>,
    ) -> Result<Option<IdleDecision>, TeamError> {
        let mode = self.read_idle_policy(user, Some(&team.id), Policy::Inherit {}).await?;
        let global = if matches!(mode, Policy::Inherit {}) {
            self.global_idle_policy(user).await?
        } else {
            Global::default()
        };
        let policy = effective(global, mode)?;
        if !policy.enabled {
            return Ok(None);
        }
        let Some(mut last) = self
            .idle_store()?
            .activity(user, &team.id, policy.require_no_active_tasks)
            .await?
        else {
            return Ok(None);
        };
        let mailbox = Mailbox::new_for_user(self.repo.clone(), user);
        let has_deputy = crate::types::deputy_slot(&team.agents).is_some();
        for agent in &team.agents {
            let slot = &agent.slot_id;
            if let Some(task) = self.task_manager.get_task(&agent.conversation_id) {
                let ts = task.last_activity_at();
                if ts <= 0 || !is_idle_collectable_team_member(&task, now, 0) {
                    return Ok(None);
                }
                last = last.max(ts);
            }
            if now.saturating_sub(last) < i64::from(policy.idle_hours) * 3_600_000 {
                return Ok(None);
            }
            if let Some(session) = session {
                if !crate::scheduler::is_settled(session.scheduler().get_status(slot).await?) {
                    return Ok(None);
                }
                if matches!(
                    session.member_runtimes().snapshot(slot),
                    MemberRuntimeSnapshot::Attaching { .. }
                        | MemberRuntimeSnapshot::Removing { .. }
                        | MemberRuntimeSnapshot::SessionStopped
                ) && !(agent.role == TeammateRole::Lead && own_gate.is_some())
                {
                    return Ok(None);
                }
            }
            if mailbox
                .peek_unread(&team.id, slot)
                .await?
                .iter()
                .any(|m| is_wakeable_message(m, slot, has_deputy))
            {
                return Ok(None);
            }
        }
        if let Some(session) = session {
            if self.capture_published_session(session).is_none()
                || session.team_run_manager().current_active_run_id().is_some()
                || session.work_coordinator().busy_for_idle_reset(&team.agents, own_gate)
            {
                return Ok(None);
            }
        } else if self.sessions.contains_key(&team.id) {
            return Ok(None);
        }
        Ok(Some(IdleDecision {
            require_no_active_tasks: policy.require_no_active_tasks,
            receipt: LeaderAutoIdleResetReceipt {
                reset_at_ms: now,
                idle_hours: policy.idle_hours,
                reason: LeaderIdleResetReason::IdleTimeout,
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn leader_idle_overrides_validate_and_legacy_agents_ignore_receipt() {
        let global = Global {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(effective(global, Policy::Inherit {}).unwrap(), global);
        assert!(!effective(global, Policy::Disabled {}).unwrap().enabled);
        for hours in [0, 1, 720, 721] {
            let result = effective(
                Global::default(),
                Policy::Custom {
                    idle_hours: hours,
                    require_no_active_tasks: false,
                },
            );
            assert_eq!(result.is_ok(), matches!(hours, 1 | 720));
            if let Ok(policy) = result {
                assert!(policy.enabled && !policy.require_no_active_tasks);
            }
        }
        #[derive(serde::Deserialize)]
        struct LegacyAgent {
            slot_id: String,
            role: TeammateRole,
        }
        for backend in ["aionrs", "codex", "Claude", "antigravity"] {
            let mut agent: TeamAgent = serde_json::from_value(
                json!({"slot_id":"lead","name":"Lead","role":"lead","conversation_id":"conv","backend":backend}),
            )
            .unwrap();
            assert_eq!(
                context_reset::is_leader_context_reset_whitelisted_backend(&agent),
                backend != "aionrs"
            );
            assert!(agent.context_governance.last_auto_idle_reset.is_none());
            agent.context_governance.last_auto_idle_reset = Some(LeaderAutoIdleResetReceipt {
                reset_at_ms: 17,
                idle_hours: 1,
                reason: LeaderIdleResetReason::IdleTimeout,
            });
            let old: LegacyAgent = serde_json::from_value(serde_json::to_value(agent).unwrap()).unwrap();
            assert_eq!(old.slot_id, "lead");
            assert_eq!(old.role, TeammateRole::Lead);
        }
    }
}
