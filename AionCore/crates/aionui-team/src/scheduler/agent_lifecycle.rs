use tracing::debug;

use super::{AgentSlot, TeammateManager};
use crate::error::TeamError;
use crate::types::{ContextGovernanceState, MailboxMessageType, TeamAgent, TeammateRole, TeammateStatus};

impl TeammateManager {
    pub async fn add_agent(&self, agent: &TeamAgent) {
        let mut slots = self.slots.lock().await;
        slots.insert(
            agent.slot_id.clone(),
            AgentSlot {
                agent: agent.clone(),
                status: TeammateStatus::Idle,
                needs_role_prompt: true,
                role_prompt_anchor_sid: None,
            },
        );
        self.events.broadcast_agent_spawned(agent);
        debug!(
            team_id = %self.team_id,
            slot_id = %agent.slot_id,
            name = %agent.name,
            "agent added to scheduler"
        );
    }

    pub async fn remove_agent(&self, slot_id: &str) -> Result<Option<String>, TeamError> {
        let mut slots = self.slots.lock().await;
        let removed = slots
            .remove(slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        let conversation_id = removed.agent.conversation_id.clone();
        drop(slots);
        self.clear_agent_state(slot_id, &conversation_id);
        self.events.broadcast_agent_removed(slot_id);
        debug!(team_id = %self.team_id, slot_id, "agent removed from scheduler");
        Ok(Some(conversation_id))
    }

    pub fn notify_shutdown_acknowledged(&self, slot_id: &str) {
        debug!(team_id = %self.team_id, slot_id, "agent shutdown acknowledged");
    }

    pub fn clear_agent_state(&self, slot_id: &str, conversation_id: &str) {
        self.active_wakes.remove(slot_id);
        self.clear_wake_timeout(slot_id);
        self.finalized_turns.remove(conversation_id);
    }

    pub async fn rename_agent(&self, slot_id: &str, new_name: &str) -> Result<(), TeamError> {
        let normalized = super::normalize_name(new_name);
        if normalized.is_empty() {
            return Err(TeamError::InvalidRequest(
                "rename_agent.new_name is empty after normalization".into(),
            ));
        }

        let mut slots = self.slots.lock().await;
        let _target = slots
            .get(slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;

        // Check all other agents for name collision (exclude self).
        let conflict = slots
            .iter()
            .any(|(id, s)| id != slot_id && super::normalize_name(&s.agent.name) == normalized);
        if conflict {
            return Err(TeamError::DuplicateAgentName(new_name.to_owned()));
        }

        let slot = slots.get_mut(slot_id).unwrap();
        slot.agent.name = new_name.to_owned();
        drop(slots);
        self.events.broadcast_agent_renamed(slot_id, new_name);
        debug!(team_id = %self.team_id, slot_id, new_name, "agent renamed");
        Ok(())
    }

    pub(crate) async fn replace_driver_binding(&self, agent: &TeamAgent) -> Result<(), TeamError> {
        let mut slots = self.slots.lock().await;
        let slot = slots
            .get_mut(&agent.slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(agent.slot_id.clone()))?;
        slot.agent = agent.clone();
        Ok(())
    }

    pub async fn update_agent_model(&self, slot_id: &str, model: &str) -> Result<(), TeamError> {
        let mut slots = self.slots.lock().await;
        let slot = slots
            .get_mut(slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        slot.agent.model = model.to_owned();
        debug!(team_id = %self.team_id, slot_id, model, "agent model updated");
        Ok(())
    }

    pub async fn update_agent_context_governance(
        &self,
        slot_id: &str,
        governance: ContextGovernanceState,
    ) -> Result<TeamAgent, TeamError> {
        let mut slots = self.slots.lock().await;
        let slot = slots
            .get_mut(slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        slot.agent.context_governance = governance;
        Ok(slot.agent.clone())
    }

    /// In-memory governance mutation fallback used only when a standalone MCP
    /// server runs without a live `TeamSessionService`.
    pub(crate) async fn mutate_agent_context_governance_local<F, R>(
        &self,
        slot_id: &str,
        emit_event: bool,
        mutate: F,
    ) -> Result<(TeamAgent, R), TeamError>
    where
        F: FnOnce(TeammateRole, bool, &mut ContextGovernanceState) -> R,
    {
        let (updated_agent, changed, result) = {
            let mut slots = self.slots.lock().await;
            let slot = slots
                .get_mut(slot_id)
                .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
            let before = slot.agent.context_governance.clone();
            let result = mutate(slot.agent.role, slot.agent.deputy, &mut slot.agent.context_governance);
            let changed = slot.agent.context_governance != before;
            (slot.agent.clone(), changed, result)
        };
        if changed && emit_event {
            self.events.broadcast_agent_governance_changed(&updated_agent);
        }
        Ok((updated_agent, result))
    }

    /// Standalone fallback for writing a governance notice into the reporting member's
    /// mailbox when no live `TeamSessionService` is attached.
    pub(crate) async fn notify_governance_system_message_local(
        &self,
        affected_slot: &str,
        content: &str,
    ) -> Result<(), TeamError> {
        let Some(recipient) = self.governance_target(affected_slot).await else {
            return Ok(());
        };
        self.mailbox
            .write(
                &self.team_id,
                &recipient,
                "team_system",
                MailboxMessageType::Message,
                content,
                None,
            )
            .await?;
        Ok(())
    }
}
