use super::*;
use crate::mailbox::{DEPUTY_ASSIGNMENT_SENDER, Mailbox};
use crate::types::{MailboxMessageType, deputy_slot};

impl TeamSessionService {
    pub async fn set_deputy(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: Option<&str>,
    ) -> Result<TeamResponse, TeamError> {
        let lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;
        let mut team = self.load_owned_team(user_id, team_id).await?;

        if let Some(slot_id) = slot_id {
            let agent = team
                .agents
                .iter()
                .find(|agent| agent.slot_id == slot_id && agent.role == TeammateRole::Teammate)
                .ok_or(TeamError::DeputyTargetInvalid)?;
            if self
                .pending_member_removals
                .contains_key(&(team_id.to_owned(), slot_id.to_owned()))
                || self.sessions.get(team_id).is_some_and(|entry| {
                    matches!(
                        entry.session.member_runtimes().snapshot(slot_id),
                        MemberRuntimeSnapshot::Removing { .. }
                    )
                })
            {
                return Err(TeamError::DeputyTargetInvalid);
            }
            if agent.context_governance.awaiting_context_reset {
                return Err(TeamError::DeputyTargetAwaitingReset);
            }
        }

        let previous_slot_id = deputy_slot(&team.agents).map(|agent| agent.slot_id.clone());
        let mut changed = false;
        for agent in &mut team.agents {
            let deputy = Some(agent.slot_id.as_str()) == slot_id;
            changed |= agent.deputy != deputy;
            agent.deputy = deputy;
        }
        let mut response = self.build_team_response(user_id, &team).await?;
        if !changed {
            return Ok(response);
        }

        self.repo
            .update_team(
                user_id,
                team_id,
                &UpdateTeamParams {
                    agents: Some(serde_json::to_string(&team.agents)?),
                    ..Default::default()
                },
            )
            .await?;

        if let Some(session) = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session)) {
            session
                .scheduler()
                .apply_deputy_assignment(slot_id, |changed_slot| {
                    session.require_team_tools_refresh(changed_slot);
                })
                .await;
        }

        let emitter = Arc::new(TeamEventEmitter::new(
            team_id.to_owned(),
            user_id.to_owned(),
            self.broadcaster.clone(),
        ));
        let mailbox = Mailbox::new_for_user(self.repo.clone(), user_id.to_owned()).with_events(emitter.clone());
        let notice = match deputy_slot(&team.agents) {
            Some(deputy) => format!(
                "{} (slot_id: {}) is now the Deputy Leader.",
                deputy.name, deputy.slot_id
            ),
            None => "The Deputy Leader assignment has been cleared.".to_owned(),
        };
        let recipients = team.agents.iter().filter(|agent| {
            agent.role == TeammateRole::Lead
                || agent.deputy
                || previous_slot_id.as_deref() == Some(agent.slot_id.as_str())
        });
        for agent in recipients {
            if let Err(error) = mailbox
                .write(
                    team_id,
                    &agent.slot_id,
                    DEPUTY_ASSIGNMENT_SENDER,
                    MailboxMessageType::Message,
                    &notice,
                    None,
                )
                .await
            {
                warn!(team_id, slot_id = %agent.slot_id, error = %error, "could not record deputy assignment in mailbox");
            }
        }
        emitter.broadcast_deputy_changed(slot_id, previous_slot_id.as_deref());

        response.updated_at = self.load_owned_team_row(user_id, team_id).await?.updated_at;
        Ok(response)
    }
}
