use super::*;
use aionui_db::{AcpAnchorTicket, TeamDriverRebind};
use serde_json::{Value, json};

pub enum TeamDriverRebindOutcome {
    Bound(AcpAnchorTicket),
    RolledBack,
}

impl ConversationService {
    /// Run before routing requests or attaching team runtimes after a process restart.
    pub async fn recover_interrupted_team_driver_switches(&self) -> Result<(), ConversationError> {
        for (user, id) in self.conversation_repo.interrupted_team_driver_switches().await? {
            let _anchor = aionui_db::lock_acp_session_anchor(&id).await;
            if let Err(error) = self
                .conversation_repo
                .finish_team_driver_switch(&user, &id, None, true)
                .await
            {
                tracing::warn!(conversation_id = %id, %error, "could not restore interrupted team driver switch");
            }
        }
        Ok(())
    }

    pub async fn rebind_team_driver(
        &self,
        user: &str,
        id: &str,
        request: &str,
        roster: Value,
        mode: &str,
    ) -> Result<TeamDriverRebindOutcome, ConversationError> {
        let _lock = aionui_db::lock_acp_session_anchor(id).await;
        let row = self.owned_reset_conversation(user, id).await?;
        let driver = roster["backend"]
            .as_str()
            .ok_or_else(|| ConversationError::bad_request("Missing team driver"))?;
        let binding = self
            .resolve_assistant_agent_binding(user, driver)
            .await?
            .ok_or_else(|| ConversationError::bad_request("Unknown team driver"))?;
        let old: Value =
            serde_json::from_str(&row.extra).map_err(|_| ConversationError::bad_request("Invalid team extra"))?;
        let mut extra = json!({});
        for key in [
            "workspace",
            "teamId",
            "role",
            "slot_id",
            "assistant_id",
            "preset_assistant_id",
            "skills",
            "disabled_builtin_skill_ids",
            "mcp_server_ids",
            "session_mcp_servers",
            "mcp_statuses",
            "assistant_mcp_fingerprint",
        ] {
            if let Some(v) = old.get(key) {
                extra[key] = v.clone();
            }
        }
        let model = aionui_common::ModelSelectionKind::explicit(roster["model"].as_str());
        extra["agent_id"] = json!(binding.agent_id);
        extra["agent_source"] = json!(binding.agent_source);
        extra["backend"] = json!(driver);
        extra["provider_id"] = json!(driver);
        extra["session_mode"] = json!(mode);
        extra["current_mode_id"] = json!(mode);
        if let Some(model) = model {
            extra["current_model_id"] = json!(model);
        }
        let mut rules = old["preset_context"].as_str().unwrap_or_default().to_owned();
        if let Some(snapshot) = self.conversation_repo.get_assistant_snapshot(user, id).await? {
            let dispatcher = self
                .assistant_dispatcher()
                .ok_or_else(|| ConversationError::internal("Assistant rule service unavailable"))?;
            match dispatcher
                .read_effective_rule(user, &snapshot.assistant_id, Some(driver), None)
                .await
            {
                Ok(live) => {
                    rules = live.content;
                    extra["assistant_rules_meta"] =
                        json!({"sha256":live.sha256,"source":live.source,"applied_at":now_ms()});
                }
                Err(aionui_extension::ExtensionError::NotFound(_)) => rules = snapshot.rules_content,
                Err(e) => {
                    return Err(ConversationError::internal(format!(
                        "Assistant rule lookup failed: {e}"
                    )));
                }
            }
        }
        extra["preset_context"] = json!(rules);
        let target = TeamDriverRebind {
            extra,
            agent_type: binding.agent_type,
            agent_id: binding.agent_id,
            agent_source: binding.agent_source,
            model: model.map(str::to_owned),
            rules,
            roster_slot: roster,
        };
        self.conversation_repo
            .prepare_team_driver_switch(user, id, request)
            .await?;
        match self
            .conversation_repo
            .rebind_team_driver(user, id, request, &target)
            .await
        {
            Ok(ticket) => Ok(TeamDriverRebindOutcome::Bound(ticket)),
            Err(error) => {
                self.conversation_repo
                    .finish_team_driver_switch(user, id, Some(request), true)
                    .await?;
                tracing::warn!(conversation_id = id, %error, "rolled back failed team driver database rebind");
                Ok(TeamDriverRebindOutcome::RolledBack)
            }
        }
    }
}
