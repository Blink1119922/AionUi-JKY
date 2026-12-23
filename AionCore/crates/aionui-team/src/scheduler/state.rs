use tracing::debug;

use super::{TeammateManager, is_settled};
use crate::error::TeamError;
use crate::types::{MailboxMessageType, TeammateRole, TeammateStatus, deputy_slot, report_target_slot_id};

impl super::AgentSlot {
    fn needs_role_prompt_for_anchor(&self, anchor: Option<&str>) -> bool {
        self.needs_role_prompt
            || self
                .role_prompt_anchor_sid
                .as_deref()
                .is_some_and(|previous| anchor != Some(previous))
    }
}

impl TeammateManager {
    pub(crate) async fn needs_role_prompt_for_anchor(&self, slot_id: &str, anchor: Option<&str>) -> bool {
        self.slots
            .lock()
            .await
            .get(slot_id)
            .is_some_and(|slot| slot.needs_role_prompt_for_anchor(anchor))
    }

    pub async fn set_status(&self, slot_id: &str, status: TeammateStatus) -> Result<(), TeamError> {
        {
            let mut slots = self.slots.lock().await;
            let slot = slots
                .get_mut(slot_id)
                .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
            slot.status = status;
            slot.agent.status = Some(status);
        }
        self.events.broadcast_agent_status(slot_id, status);
        debug!(team_id = %self.team_id, slot_id, %status, "agent status changed");
        Ok(())
    }

    pub async fn get_status(&self, slot_id: &str) -> Result<TeammateStatus, TeamError> {
        let slots = self.slots.lock().await;
        let slot = slots
            .get(slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        Ok(slot.status)
    }

    pub async fn try_wake(&self, slot_id: &str) -> Result<Option<super::WakePayload>, TeamError> {
        let current = self.get_status(slot_id).await?;
        if current != TeammateStatus::Idle {
            debug!(
                team_id = %self.team_id,
                slot_id,
                current_status = %current,
                "skip wake: agent not idle"
            );
            return Ok(None);
        }
        self.set_status(slot_id, TeammateStatus::Working).await?;
        let payload = self.build_wake_payload(slot_id).await?;
        Ok(Some(payload))
    }

    pub async fn mark_idle(&self, slot_id: &str, summary: Option<&str>) -> Result<Option<String>, TeamError> {
        self.record_idle(slot_id, summary).await?;
        Ok(self
            .with_settled_report_target(slot_id, |target, _| target.slot_id.clone())
            .await)
    }

    pub(crate) async fn record_idle(&self, slot_id: &str, summary: Option<&str>) -> Result<(), TeamError> {
        self.set_status(slot_id, TeammateStatus::Idle).await?;
        let agents = self.list_agents().await;
        if let Some(report_target) = report_target_slot_id(&agents, slot_id) {
            self.mailbox
                .write(
                    &self.team_id,
                    report_target,
                    slot_id,
                    MailboxMessageType::IdleNotification,
                    summary.unwrap_or("idle"),
                    summary,
                )
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn apply_deputy_assignment(
        &self,
        deputy_slot_id: Option<&str>,
        mut on_duty_change: impl FnMut(&str),
    ) {
        let mut slots = self.slots.lock().await;
        for slot in slots.values_mut() {
            let deputy = deputy_slot_id == Some(slot.agent.slot_id.as_str());
            if slot.agent.deputy != deputy {
                slot.agent.deputy = deputy;
                on_duty_change(&slot.agent.slot_id);
            }
            slot.needs_role_prompt = true;
            slot.role_prompt_anchor_sid = None;
        }
    }

    pub async fn take_needs_role_prompt(&self, slot_id: &str) -> bool {
        let mut slots = self.slots.lock().await;
        if let Some(slot) = slots.get_mut(slot_id) {
            let needed = slot.needs_role_prompt;
            slot.needs_role_prompt = false;
            needed
        } else {
            false
        }
    }

    pub(crate) async fn take_needs_role_prompt_for_anchor(&self, slot_id: &str, anchor: Option<&str>) -> bool {
        let mut slots = self.slots.lock().await;
        let Some(slot) = slots.get_mut(slot_id) else {
            return false;
        };
        let needed = slot.needs_role_prompt_for_anchor(anchor);
        if needed {
            slot.needs_role_prompt = false;
            slot.role_prompt_anchor_sid = None;
        }
        needed
    }

    pub(crate) async fn set_handoff_role_prompt_anchor(
        &self,
        slot_id: &str,
        anchor: Option<String>,
        expected_deputy: Option<&str>,
    ) {
        let mut slots = self.slots.lock().await;
        let current_deputy = slots
            .values()
            .find(|slot| slot.agent.deputy)
            .map(|slot| slot.agent.slot_id.as_str());
        if current_deputy == expected_deputy
            && let Some(slot) = slots.get_mut(slot_id)
        {
            slot.needs_role_prompt = false;
            slot.role_prompt_anchor_sid = anchor;
        }
    }

    /// Ensure the next real wake re-injects Team Governance and the member's
    /// role prompt after its backend context was reset to a Fresh session.
    pub async fn require_role_prompt(&self, slot_id: &str) -> Result<(), TeamError> {
        let mut slots = self.slots.lock().await;
        let slot = slots
            .get_mut(slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        slot.needs_role_prompt = true;
        slot.role_prompt_anchor_sid = None;
        Ok(())
    }

    pub(crate) async fn with_settled_report_target<T>(
        &self,
        source_slot_id: &str,
        settle: impl FnOnce(&crate::types::TeamAgent, &[&str]) -> T,
    ) -> Option<T> {
        let slots = self.slots.lock().await;
        let agents: Vec<_> = slots.values().map(|slot| slot.agent.clone()).collect();
        let target_id = report_target_slot_id(&agents, source_slot_id)?;
        let target = slots.get(target_id)?;
        if target.status != TeammateStatus::Idle {
            return None;
        }
        let mut participants = vec![target_id];
        for slot in slots.values() {
            if slot.agent.role == TeammateRole::Lead || slot.agent.slot_id == target_id {
                continue;
            }
            if !is_settled(slot.status) {
                return None;
            }
            participants.push(&slot.agent.slot_id);
        }
        Some(settle(&target.agent, &participants))
    }

    pub(crate) async fn has_deputy(&self) -> bool {
        self.slots.lock().await.values().any(|slot| slot.agent.deputy)
    }

    pub(crate) async fn record_role_prompt_delivery(&self, slot_id: &str, anchor: Option<String>) {
        if let Some(slot) = self.slots.lock().await.get_mut(slot_id)
            && !slot.needs_role_prompt
        {
            slot.role_prompt_anchor_sid = anchor;
        }
    }

    pub(crate) async fn governance_target(&self, affected_slot: &str) -> Option<String> {
        let agents = self.list_agents().await;
        Self::governance_target_in_roster(&agents, affected_slot).map(str::to_owned)
    }

    pub(crate) fn governance_target_in_roster<'a>(
        agents: &'a [crate::types::TeamAgent],
        affected_slot: &str,
    ) -> Option<&'a str> {
        deputy_slot(agents)
            .filter(|deputy| deputy.slot_id != affected_slot)
            .or_else(|| agents.iter().find(|agent| agent.role == TeammateRole::Lead))
            .map(|agent| agent.slot_id.as_str())
    }
}
