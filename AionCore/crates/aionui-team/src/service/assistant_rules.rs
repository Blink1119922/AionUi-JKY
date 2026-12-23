use super::*;
use crate::types::PendingRulesDelivery;
use aionui_api_types::{
    ApplyRulesSlotResult, ApplyRulesSummary, ApplyTeamRulesRequest, ApplyTeamRulesResult, RulesApplyOutcome,
    TeamRulesStatus, TeamSlotRulesStatus,
};

impl TeamSessionService {
    pub async fn apply_slot_rules(
        &self,
        user_id: &str,
        team_id: &str,
        slot: &str,
    ) -> Result<ApplyRulesSlotResult, TeamError> {
        let lock = self.add_agent_locks.entry(team_id.to_owned()).or_default().clone();
        let _guard = lock.lock().await;
        let team = self.load_owned_team(user_id, team_id).await?;
        let agent = team
            .agents
            .iter()
            .find(|a| a.slot_id == slot)
            .ok_or_else(|| TeamError::AgentNotFound(slot.into()))?;
        let read = self
            .conversation_port
            .member_rules(user_id, &agent.conversation_id, true)
            .await?;
        let applied = read.outcome == RulesApplyOutcome::Applied;
        if applied && let Some(session) = self.sessions.get(team_id).map(|s| Arc::clone(&s.session)) {
            let team = self.load_owned_team(user_id, team_id).await?;
            if let Some(updated) = team.agents.into_iter().find(|a| a.slot_id == slot) {
                session
                    .scheduler()
                    .update_agent_context_governance(slot, updated.context_governance)
                    .await?;
            }
        }
        Ok(ApplyRulesSlotResult {
            slot_id: slot.into(),
            outcome: read.outcome,
            rules_sha256: read.live_sha256,
            previous_sha256: read.applied_sha256,
            source: read.source,
            delivery: if applied { "next_turn" } else { "none" },
        })
    }

    pub async fn apply_team_rules(
        &self,
        user_id: &str,
        team_id: &str,
        req: ApplyTeamRulesRequest,
    ) -> Result<ApplyTeamRulesResult, TeamError> {
        let team = self.load_owned_team(user_id, team_id).await?;
        let slots = req
            .slot_ids
            .unwrap_or_else(|| team.agents.iter().map(|a| a.slot_id.clone()).collect());
        for slot in &slots {
            if !team.agents.iter().any(|a| &a.slot_id == slot) {
                return Err(TeamError::AgentNotFound(slot.clone()));
            }
        }
        let mut summary = ApplyRulesSummary::default();
        let mut results = Vec::new();
        for slot in slots {
            let result = self.apply_slot_rules(user_id, team_id, &slot).await?;
            match result.outcome {
                RulesApplyOutcome::Applied => summary.applied += 1,
                RulesApplyOutcome::Unchanged => summary.unchanged += 1,
                _ => summary.skipped += 1,
            }
            results.push(result);
        }
        Ok(ApplyTeamRulesResult { results, summary })
    }

    pub async fn team_rules_status(&self, user_id: &str, team_id: &str) -> Result<TeamRulesStatus, TeamError> {
        let lock = self.add_agent_locks.entry(team_id.to_owned()).or_default().clone();
        let _guard = lock.lock().await;
        let team = self.load_owned_team(user_id, team_id).await?;
        let mut slots = Vec::new();
        for agent in team.agents {
            let read = self
                .conversation_port
                .member_rules(user_id, &agent.conversation_id, false)
                .await?;
            slots.push(TeamSlotRulesStatus {
                slot_id: agent.slot_id,
                assistant_id: agent.assistant_id,
                effective_driver: agent.backend,
                stale: read.outcome == RulesApplyOutcome::Applied,
                applied_sha256: read.applied_sha256,
                live_sha256: read.live_sha256,
                pending_delivery: agent.context_governance.pending_rules_delivery.is_some(),
                source: read.source,
            });
        }
        Ok(TeamRulesStatus { slots })
    }

    pub(crate) async fn claim_rules_delivery(
        &self,
        user_id: &str,
        team_id: &str,
        agent: &TeamAgent,
    ) -> Result<Option<(PendingRulesDelivery, String)>, TeamError> {
        let lock = self.add_agent_locks.entry(team_id.to_owned()).or_default().clone();
        let _membership = lock.lock().await;
        let current = self
            .published_session(team_id)?
            .scheduler()
            .get_agent(&agent.slot_id)
            .await?;
        let Some(marker) = current.context_governance.pending_rules_delivery.as_ref() else {
            return Ok(None);
        };
        let content = self
            .conversation_port
            .frozen_rules(user_id, &agent.conversation_id)
            .await?
            .ok_or_else(|| TeamError::InvalidRequest("Frozen team rules unavailable".into()))?;
        let (_, claimed) = self
            .mutate_locked_governance(user_id, team_id, &agent.slot_id, false, |_, _deputy, gov| {
                if gov.pending_rules_delivery.as_ref() == Some(marker) {
                    gov.pending_rules_delivery.take()
                } else {
                    None
                }
            })
            .await?;
        Ok(claimed.map(|m| (m, content)))
    }
}
