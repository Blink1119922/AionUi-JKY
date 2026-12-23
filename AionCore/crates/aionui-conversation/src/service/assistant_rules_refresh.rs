use super::*;
use aionui_api_types::{ContextResetDiagnostic, RulesApplyOutcome, TeamRuleRead};
use aionui_extension::classifier::EffectiveRule;

impl ConversationService {
    /// The caller holds the anchor lock, including when preparing a guarded reset.
    pub(super) async fn team_rules_locked(
        &self,
        row: &ConversationRow,
        apply: bool,
        in_place: bool,
    ) -> Result<TeamRuleRead, ConversationError> {
        let extra: serde_json::Value = serde_json::from_str(&row.extra)
            .map_err(|_| ConversationError::bad_request("Invalid team conversation extra"))?;
        let mut state = TeamRuleRead {
            outcome: RulesApplyOutcome::SkippedNoAssistant,
            applied_sha256: None,
            live_sha256: None,
            source: None,
        };
        let Some(snapshot) = self
            .conversation_repo
            .get_assistant_snapshot(&row.user_id, &row.id)
            .await?
        else {
            return Ok(state);
        };
        let frozen = EffectiveRule::new(
            snapshot.rules_content,
            aionui_extension::classifier::EffectiveRuleSource::Default,
        );
        state.applied_sha256 = Some(frozen.sha256.clone());
        let Some(dispatcher) = self.assistant_dispatcher() else {
            return Err(if in_place {
                ConversationError::internal("Assistant rule service unavailable")
            } else {
                ContextResetDiagnostic::GuardFailedRulesUnavailable.into()
            });
        };
        let driver = extra["backend"].as_str().unwrap_or(&row.r#type);
        let live = match dispatcher
            .read_effective_rule(&row.user_id, &snapshot.assistant_id, Some(driver), None)
            .await
        {
            Ok(value) => value,
            Err(aionui_extension::ExtensionError::NotFound(_)) => {
                state.outcome = RulesApplyOutcome::SkippedAssistantDeleted;
                return Ok(state);
            }
            Err(_) if !in_place => return Err(ContextResetDiagnostic::GuardFailedRulesUnavailable.into()),
            Err(error) => {
                return Err(ConversationError::internal(format!(
                    "Assistant rule lookup failed: {error}"
                )));
            }
        };
        let source = match live.source {
            aionui_extension::classifier::EffectiveRuleSource::Default => "default",
            aionui_extension::classifier::EffectiveRuleSource::DriverSpecific => "driver_specific",
        };
        state.source = Some(source.into());
        state.live_sha256 = Some(live.sha256.clone());
        let key = if row.r#type == "aionrs" {
            "preset_rules"
        } else {
            "preset_context"
        };
        let changed = frozen.sha256 != live.sha256 || extra[key].as_str().unwrap_or_default() != live.content;
        state.outcome = if changed {
            RulesApplyOutcome::Applied
        } else {
            RulesApplyOutcome::Unchanged
        };
        if apply && (changed || extra["assistant_rules_meta"]["source"].as_str() != Some(source)) {
            let now = now_ms();
            let meta = serde_json::json!({"sha256": live.sha256, "source": source, "applied_at": now});
            let pending =
                (changed && in_place).then(|| serde_json::json!({"sha256": live.sha256, "requested_at_ms": now}));
            self.conversation_repo
                .update_team_assistant_rules(&row.user_id, &row.id, &live.content, &meta, pending.as_ref())
                .await?;
        }
        Ok(state)
    }

    pub async fn team_member_rules(
        &self,
        user_id: &str,
        id: &str,
        apply: bool,
    ) -> Result<TeamRuleRead, ConversationError> {
        let _lock = aionui_db::lock_acp_session_anchor(id).await;
        let row = self.owned_reset_conversation(user_id, id).await?;
        self.team_rules_locked(&row, apply, true).await
    }
}
