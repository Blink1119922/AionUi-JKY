use std::sync::Arc;

use aionui_ai_agent::{AgentInstance, IWorkerTaskManager};
use aionui_api_types::{
    AssistantConversationRequest, ContextResetDiagnostic, CreateConversationRequest, GetConfigOptionsResponse,
    McpRuntimeSnapshot, SetConfigOptionRequest, SetConfigOptionResponse, TeamMcpSelection,
};
use aionui_common::AgentType;
use aionui_conversation::{
    ConversationAgentTurnRequest, ConversationAgentTurnStarted, ConversationAgentTurnStatus, ConversationError,
    ConversationService,
};
use aionui_db::models::{AgentMetadataRow, MessageRow};
use aionui_db::{
    AcpAnchorTicket, IAgentMetadataRepository, IConversationRepository, MessagePageCursor, MessagePageDirection,
    MessagePageParams,
};
use aionui_team::{
    AgentTurnCancellationPort, AgentTurnExecutionError, AgentTurnExecutionPort, AgentTurnOutcome, AgentTurnRequest,
    AgentTurnStarted, AgentTurnStatus, NativeSlashCommandPort, SlashCatalogSource, SlashCommandRecognition,
    TeamConversationBindingLookup, TeamConversationCompactionFacts, TeamConversationCreateRequest,
    TeamConversationCreateResult, TeamConversationLookupPort, TeamConversationModelFacts,
    TeamConversationProvisioningPort, TeamError, TeamMcpSnapshotResolution, TeamProjectionMessageStore,
};
use async_trait::async_trait;
use tracing::{debug, info, warn};

/// Vendor label of the codex builtin backend (its `agent_metadata.backend`), used
/// to decide when the static codex command catalog is the right fallback source.
const CODEX_BACKEND: &str = "codex";

pub struct TeamConversationAdapters {
    conversation_service: ConversationService,
    conversation_repo: Arc<dyn IConversationRepository>,
    agent_metadata_repo: Arc<dyn IAgentMetadataRepository>,
    task_manager: Arc<dyn IWorkerTaskManager>,
}

impl TeamConversationAdapters {
    pub fn new(
        conversation_service: ConversationService,
        conversation_repo: Arc<dyn IConversationRepository>,
        agent_metadata_repo: Arc<dyn IAgentMetadataRepository>,
        task_manager: Arc<dyn IWorkerTaskManager>,
    ) -> Self {
        Self {
            conversation_service,
            conversation_repo,
            agent_metadata_repo,
            task_manager,
        }
    }

    async fn owner_user_id(&self, conversation_id: &str) -> Result<Option<String>, TeamError> {
        Ok(self.conversation_repo.owner_user_id(conversation_id).await?)
    }

    async fn require_owner_user_id(&self, conversation_id: &str) -> Result<String, TeamError> {
        self.owner_user_id(conversation_id)
            .await?
            .ok_or_else(|| TeamError::InvalidRequest(format!("conversation {conversation_id} not found")))
    }
}

#[async_trait]
impl AgentTurnExecutionPort for TeamConversationAdapters {
    async fn run_agent_turn(&self, request: AgentTurnRequest) -> Result<AgentTurnOutcome, AgentTurnExecutionError> {
        let team_started = request.on_started.clone();
        let team_run_id = request.team_run_id.clone();
        let slot_id = request.slot_id.clone();
        let role = request.role.clone();
        let on_started = team_started.map(|callback| {
            Arc::new(move |started: ConversationAgentTurnStarted| {
                let callback = callback.clone();
                let team_run_id = team_run_id.clone();
                let slot_id = slot_id.clone();
                let role = role.clone();
                Box::pin(async move {
                    callback(AgentTurnStarted {
                        team_run_id,
                        slot_id,
                        role,
                        conversation_id: started.conversation_id,
                        turn_id: started.turn_id,
                    })
                    .await;
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
            })
                as Arc<
                    dyn Fn(
                            ConversationAgentTurnStarted,
                        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
                        + Send
                        + Sync,
                >
        });

        let conversation_id = request.conversation_id.clone();
        let outcome = loop {
            match self
                .conversation_service
                .run_team_agent_turn(
                    ConversationAgentTurnRequest {
                        user_id: request.user_id.clone(),
                        conversation_id: conversation_id.clone(),
                        content: request.content.clone(),
                        files: request.files.clone(),
                        inject_skills: Vec::new(),
                        required_runtime_mode: None,
                        required_runtime_model: None,
                        required_runtime_thought_level: None,
                        persist_user_message: false,
                        user_message_hidden: false,
                        on_started: on_started.clone(),
                        delivery_budget: request.delivery_budget.clone(),
                    },
                    aionui_conversation::TurnHints {
                        deliverable_settled: request.deliverable_settled.clone(),
                        on_activity: Some(request.on_activity.clone()),
                    },
                )
                .await
            {
                Ok(outcome) => break outcome,
                Err(error) if is_retryable_conversation_busy(&error) => {
                    info!(
                        conversation_id = %conversation_id,
                        team_run_id = ?request.team_run_id,
                        slot_id = %request.slot_id,
                        "team conversation turn waiting for active conversation turn to release"
                    );
                    self.conversation_service
                        .runtime_state()
                        .wait_until_unclaimed(&conversation_id)
                        .await;
                    info!(
                        conversation_id = %conversation_id,
                        team_run_id = ?request.team_run_id,
                        slot_id = %request.slot_id,
                        "team conversation turn retrying after active conversation turn released"
                    );
                }
                Err(error) => return Err(map_conversation_turn_error(error)),
            }
        };

        Ok(AgentTurnOutcome {
            end_cause: outcome.end_cause,
            conversation_id: outcome.conversation_id,
            turn_id: outcome.turn_id,
            status: match outcome.status {
                ConversationAgentTurnStatus::Completed => AgentTurnStatus::Completed,
                ConversationAgentTurnStatus::Failed => AgentTurnStatus::Failed,
            },
            runtime: Some(outcome.runtime),
            delivery_attempts: outcome.delivery_attempts,
            compaction_delta: outcome.compaction_delta,
        })
    }

    fn acknowledge_delivery(&self, conversation_id: &str, keys: &[String]) {
        self.conversation_service
            .acknowledge_agent_delivery(conversation_id, keys);
    }
}

#[async_trait]
impl AgentTurnCancellationPort for TeamConversationAdapters {
    async fn cancel_agent_turn(
        &self,
        user_id: &str,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<(), AgentTurnExecutionError> {
        self.conversation_service
            .cancel(user_id, conversation_id, turn_id, &self.task_manager)
            .await
            .map(|_| ())
            .map_err(map_conversation_turn_error)
    }
}

#[async_trait]
impl NativeSlashCommandPort for TeamConversationAdapters {
    /// ELECTRON-3RN recognition predicate. Splits the leading command name with
    /// the SHARED grammar owner (`aionui_session::slash_command_name`, same
    /// function codex's `route_slash_command` uses) then tests membership against
    /// the backend's self-advertised catalog via a live→cached→static degradation
    /// chain. Never asserts anything about an external CLI's behaviour; a name the
    /// backend does not advertise (or an unresolvable catalog) falls back to the
    /// ordinary wrapped wake (zero regression).
    async fn recognize(&self, conversation_id: &str, content: &str) -> SlashCommandRecognition {
        let Some(name) = aionui_session::slash_command_name(content) else {
            return SlashCommandRecognition::NotCommand;
        };
        let name = name.to_owned();
        match self.resolve_slash_catalog(conversation_id).await {
            // A resolved-but-EMPTY catalog is an anomaly (e.g. a live backend
            // returned no commands): it silently disables every team command, so
            // surface it distinctly from a populated catalog that merely lacks
            // this name (NotInCatalog). The team layer logs it at `warn`.
            Some((catalog, _)) if catalog.is_empty() => SlashCommandRecognition::CatalogEmpty { name },
            Some((catalog, source)) => {
                if catalog.iter().any(|command| command == &name) {
                    SlashCommandRecognition::Recognized { command: name, source }
                } else {
                    SlashCommandRecognition::NotInCatalog { name }
                }
            }
            None => SlashCommandRecognition::CatalogUnavailable { name },
        }
    }
}

impl TeamConversationAdapters {
    /// Resolve the native slash-command NAME catalog for a conversation via the
    /// degradation chain (spec §8-1): (a) live backend session capabilities,
    /// (b) the persisted `agent_metadata.available_commands` snapshot, (c) the
    /// static codex builtin catalog. Returns `None` when none resolve (chain (d)).
    async fn resolve_slash_catalog(&self, conversation_id: &str) -> Option<(Vec<String>, SlashCatalogSource)> {
        // (a) live: a running backend session's current capabilities are the
        // freshest, authoritative source (even if the list happens to be empty).
        if let Some(task) = self.task_manager.get_task(conversation_id) {
            match task.get_slash_commands().await {
                Ok(items) => {
                    let names = items.into_iter().map(|item| item.command).collect();
                    return Some((names, SlashCatalogSource::Live));
                }
                // A live fetch fault is caught only here (composition layer); the
                // raw error exists nowhere else, so log it at `warn` before
                // falling through to cached/static. Only `conversation_id` is
                // available at this seam (no team_id/slot_id).
                Err(error) => warn!(
                    conversation_id = %conversation_id,
                    %error,
                    reason = "live_catalog_fetch_failed",
                    "live slash-command catalog fetch failed; falling through to cached/static"
                ),
            }
        }

        // (b)/(c) require the conversation's agent_metadata row.
        let row = self.resolve_agent_metadata(conversation_id).await;

        // (b) cached: a persisted discovery snapshot.
        if let Some(row) = &row
            && let Some(raw) = row.available_commands.as_deref()
        {
            match parse_available_command_names(raw) {
                // Non-empty snapshot → use it.
                Some(names) if !names.is_empty() => return Some((names, SlashCatalogSource::Cached)),
                // Genuinely empty snapshot (`[]`) → fall through quietly; an empty
                // array is a legitimate "discovered, no commands" state, not a fault.
                Some(_) => {}
                // Malformed / unexpected-shape snapshot → safely handled bad data;
                // log at `warn` (§14) before falling through.
                None => warn!(
                    conversation_id = %conversation_id,
                    reason = "available_commands_malformed",
                    "persisted available_commands snapshot is malformed; falling through to static/none"
                ),
            }
        }

        // (c) static: codex has a builtin catalog even before any discovery.
        if let Some(row) = &row
            && row.backend.as_deref() == Some(CODEX_BACKEND)
        {
            let names = aionui_session::codex_capabilities()
                .slash_commands
                .into_iter()
                .map(|command| command.name)
                .collect();
            return Some((names, SlashCatalogSource::Static));
        }

        // (d) nothing resolvable → caller falls back to the wrapped wake.
        None
    }

    /// Best-effort resolution of a conversation's `agent_metadata` row, reusing
    /// the same identity sources the conversation layer uses: the persisted
    /// assistant snapshot's `agent_id`, then `extra.agent_id`, then the builtin
    /// row for `extra.backend`. Any failure yields `None` (→ catalog unavailable).
    async fn resolve_agent_metadata(&self, conversation_id: &str) -> Option<AgentMetadataRow> {
        // User-scoped repo reads need the conversation's owner; best-effort like
        // the rest of this path — an unresolvable owner yields `None`.
        let user_id = match self.owner_user_id(conversation_id).await {
            Ok(Some(user_id)) => user_id,
            Ok(None) => return None,
            Err(error) => {
                debug!(
                    conversation_id = %conversation_id, %error,
                    reason = "owner_lookup_failed",
                    "conversation owner lookup failed while resolving agent_metadata"
                );
                return None;
            }
        };
        // A genuine repo `Err` (not `Ok(None)` — "not found" is the normal case
        // for many conversations and must stay silent) is logged at `debug`: it is
        // a development-detail fault on a best-effort path, not a production signal.
        match self
            .conversation_repo
            .get_assistant_snapshot(&user_id, conversation_id)
            .await
        {
            Ok(Some(snapshot)) => {
                let agent_id = snapshot.agent_id.trim();
                if !agent_id.is_empty() {
                    match self.agent_metadata_repo.get(agent_id).await {
                        Ok(Some(row)) => return Some(row),
                        Ok(None) => {}
                        Err(error) => debug!(
                            conversation_id = %conversation_id, %error,
                            reason = "agent_metadata_lookup_failed",
                            "agent_metadata lookup by assistant agent_id failed"
                        ),
                    }
                }
            }
            Ok(None) => {}
            Err(error) => debug!(
                conversation_id = %conversation_id, %error,
                reason = "assistant_snapshot_lookup_failed",
                "assistant snapshot lookup failed while resolving agent_metadata"
            ),
        }

        let row = match self.conversation_repo.get(&user_id, conversation_id).await {
            Ok(Some(row)) => row,
            Ok(None) => return None,
            Err(error) => {
                debug!(
                    conversation_id = %conversation_id, %error,
                    reason = "conversation_lookup_failed",
                    "conversation lookup failed while resolving agent_metadata"
                );
                return None;
            }
        };
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);

        if let Some(agent_id) = extra
            .get("agent_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            match self.agent_metadata_repo.get(agent_id).await {
                Ok(Some(row)) => return Some(row),
                Ok(None) => {}
                Err(error) => debug!(
                    conversation_id = %conversation_id, %error,
                    reason = "agent_metadata_lookup_failed",
                    "agent_metadata lookup by extra.agent_id failed"
                ),
            }
        }

        if let Some(backend) = extra
            .get("backend")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            match self.agent_metadata_repo.find_builtin_by_backend(backend).await {
                Ok(Some(row)) => return Some(row),
                Ok(None) => {}
                Err(error) => debug!(
                    conversation_id = %conversation_id, %error,
                    reason = "agent_metadata_builtin_lookup_failed",
                    "builtin agent_metadata lookup by backend failed"
                ),
            }
        }

        None
    }
}

/// Extract the command NAMEs from a persisted `available_commands` snapshot
/// (a JSON array of `{ "name", "description" }` objects).
///
/// - `Some(names)` — the snapshot parsed as a JSON array (`names` may be empty
///   for `[]`, a legitimate "discovered, no commands" state).
/// - `None` — the snapshot is not valid JSON, or is valid JSON of an unexpected
///   shape (not an array). The caller treats this as malformed data, logs a
///   `warn`, and falls through to the next catalog source.
fn parse_available_command_names(raw: &str) -> Option<Vec<String>> {
    let value = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    let entries = value.as_array()?;
    Some(
        entries
            .iter()
            .filter_map(|entry| entry.get("name").and_then(serde_json::Value::as_str).map(str::to_owned))
            .collect(),
    )
}

/// Read back the MCP snapshot already persisted in a conversation's `extra`.
///
/// Used when no assistant binding can be resolved (the member carries no
/// assistant, or its assistant no longer exists). The fingerprint is `None`:
/// there is no assistant binding to compare against, so callers must not treat
/// the result as an up-to-date binding — only as "keep what is already there".
fn persisted_mcp_snapshot_resolution(extra: &serde_json::Value) -> TeamMcpSnapshotResolution {
    fn field<T: serde::de::DeserializeOwned + Default>(extra: &serde_json::Value, key: &str) -> T {
        extra
            .get(key)
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }
    TeamMcpSnapshotResolution {
        snapshot: McpRuntimeSnapshot {
            mcp_server_ids: field(extra, "mcp_server_ids"),
            session_mcp_servers: field(extra, "session_mcp_servers"),
            mcp_servers: field(extra, "mcp_servers"),
            mcp_statuses: field(extra, "mcp_statuses"),
        },
        fingerprint: None,
    }
}

#[async_trait]
impl TeamProjectionMessageStore for TeamConversationAdapters {
    fn mint_message_id(&self) -> String {
        ConversationService::mint_msg_id()
    }

    async fn find_projected_message(
        &self,
        conversation_id: &str,
        msg_id: &str,
        msg_type: &str,
    ) -> Result<Option<MessageRow>, TeamError> {
        Ok(self
            .conversation_repo
            .get_message_by_msg_id(
                &self.require_owner_user_id(conversation_id).await?,
                conversation_id,
                msg_id,
                msg_type,
            )
            .await?)
    }

    async fn insert_projected_message(&self, row: &MessageRow) -> Result<(), TeamError> {
        self.conversation_service
            .insert_raw_message(&self.require_owner_user_id(&row.conversation_id).await?, row)
            .await
            .map_err(map_conversation_update_error)
    }
}

#[async_trait]
impl TeamConversationProvisioningPort for TeamConversationAdapters {
    async fn rebind_driver(
        &self,
        user: &str,
        request: &str,
        agent: &aionui_team::types::TeamAgent,
        mode: &str,
    ) -> Result<AcpAnchorTicket, TeamError> {
        use aionui_conversation::service::TeamDriverRebindOutcome;
        let outcome = self
            .conversation_service
            .rebind_team_driver(
                user,
                &agent.conversation_id,
                request,
                serde_json::to_value(agent)?,
                mode,
            )
            .await
            .map_err(map_conversation_update_error)?;
        match outcome {
            TeamDriverRebindOutcome::Bound(ticket) => Ok(ticket),
            TeamDriverRebindOutcome::RolledBack => Err(TeamError::DriverSwitchRolledBack),
        }
    }
    async fn finish_driver_switch(
        &self,
        user: &str,
        id: &str,
        request: Option<&str>,
        rollback: bool,
    ) -> Result<(), TeamError> {
        let _lock = aionui_db::lock_acp_session_anchor(id).await;
        self.conversation_repo
            .finish_team_driver_switch(user, id, request, rollback)
            .await?;
        Ok(())
    }
    async fn member_rules(
        &self,
        user_id: &str,
        id: &str,
        apply: bool,
    ) -> Result<aionui_api_types::TeamRuleRead, TeamError> {
        self.conversation_service
            .team_member_rules(user_id, id, apply)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn frozen_rules(&self, user_id: &str, id: &str) -> Result<Option<String>, TeamError> {
        Ok(self
            .conversation_repo
            .get_assistant_snapshot(user_id, id)
            .await?
            .map(|s| s.rules_content))
    }

    async fn create_team_conversation(
        &self,
        request: TeamConversationCreateRequest,
    ) -> Result<TeamConversationCreateResult, TeamError> {
        let response = self
            .conversation_service
            .create_team_conversation(
                &request.user_id,
                CreateConversationRequest {
                    r#type: request.agent_type,
                    name: Some(request.name),
                    model: request.top_level_model,
                    assistant: request.assistant_id.map(|assistant_id| AssistantConversationRequest {
                        id: assistant_id,
                        locale: None,
                        conversation_overrides: Some(aionui_api_types::AssistantConversationOverridesRequest {
                            backend_override: request.extra["backend"].as_str().map(str::to_owned),
                            ..Default::default()
                        }),
                    }),
                    source: None,
                    channel_chat_id: None,
                    extra: request.extra,
                },
            )
            .await
            .map_err(map_conversation_create_error)?;
        let workspace = response
            .extra
            .get("workspace")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| TeamError::InvalidRequest("created team conversation did not resolve a workspace".into()))?
            .to_owned();
        Ok(TeamConversationCreateResult {
            conversation_id: response.id,
            workspace,
        })
    }

    async fn conversation_workspace(&self, conversation_id: &str) -> Result<Option<String>, TeamError> {
        let Some(user_id) = self.owner_user_id(conversation_id).await? else {
            return Ok(None);
        };
        let Some(row) = self.conversation_repo.get(&user_id, conversation_id).await? else {
            return Ok(None);
        };
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
        Ok(extra
            .get("workspace")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned))
    }

    async fn conversation_assistant_id(&self, conversation_id: &str) -> Result<Option<String>, TeamError> {
        let Some(user_id) = self.owner_user_id(conversation_id).await? else {
            return Ok(None);
        };
        if let Some(snapshot) = self
            .conversation_repo
            .get_assistant_snapshot(&user_id, conversation_id)
            .await?
        {
            let assistant_id = snapshot.assistant_id.trim();
            if !assistant_id.is_empty() {
                return Ok(Some(assistant_id.to_owned()));
            }
        }

        let Some(row) = self.conversation_repo.get(&user_id, conversation_id).await? else {
            return Ok(None);
        };

        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
        Ok(extra
            .get("assistant_id")
            .or_else(|| extra.get("preset_assistant_id"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned))
    }

    async fn create_team_temp_workspace(&self, user_id: &str, team_id: &str) -> Result<String, TeamError> {
        self.conversation_service
            .create_team_temp_workspace(user_id, team_id)
            .map_err(map_conversation_update_error)
    }

    async fn resolve_assistant_mcp_selection(
        &self,
        user_id: &str,
        assistant_id: &str,
    ) -> Result<Option<TeamMcpSelection>, TeamError> {
        self.conversation_service
            .resolve_assistant_mcp_selection(user_id, assistant_id)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn resolve_conversation_mcp_snapshot(
        &self,
        user_id: &str,
        conversation_id: &str,
        assistant_id: Option<&str>,
    ) -> Result<TeamMcpSnapshotResolution, TeamError> {
        let Some(row) = self.conversation_repo.get(user_id, conversation_id).await? else {
            return Err(TeamError::InvalidRequest(format!(
                "conversation {conversation_id} not found"
            )));
        };
        let agent_type: AgentType =
            serde_json::from_value(serde_json::Value::String(row.r#type.clone())).map_err(|e| {
                TeamError::InvalidRequest(format!(
                    "conversation {conversation_id} has unparseable type {}: {e}",
                    row.r#type
                ))
            })?;
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
        let Some(assistant_id) = assistant_id else {
            return Ok(persisted_mcp_snapshot_resolution(&extra));
        };
        // An assistant that no longer resolves (deleted, or soft-deleted while a
        // team still references it) must NOT fail the attach: the member would
        // become permanently unstartable. Fall back to the snapshot already
        // persisted on the conversation, exactly like the no-assistant path.
        let Some(resolved) = self
            .conversation_service
            .resolve_assistant_mcp_snapshot(user_id, assistant_id, &agent_type, &extra)
            .await
            .map_err(map_conversation_update_error)?
        else {
            warn!(
                user_id,
                conversation_id, assistant_id, "assistant MCP binding unavailable; reusing persisted MCP snapshot"
            );
            return Ok(persisted_mcp_snapshot_resolution(&extra));
        };
        Ok(TeamMcpSnapshotResolution {
            snapshot: resolved.0,
            fingerprint: Some(resolved.1),
        })
    }

    async fn patch_runtime_config(&self, conversation_id: &str, patch: serde_json::Value) -> Result<(), TeamError> {
        self.conversation_service
            .update_extra(
                &self.require_owner_user_id(conversation_id).await?,
                conversation_id,
                patch,
            )
            .await
            .map_err(map_conversation_update_error)
    }

    async fn reconcile_antigravity_model_seed(
        &self,
        conversation_id: &str,
        model: &str,
        seed_changed: bool,
    ) -> Result<bool, TeamError> {
        let user_id = self.require_owner_user_id(conversation_id).await?;
        self.conversation_service
            .reconcile_antigravity_model_seed(&user_id, conversation_id, model, seed_changed)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn persist_confirmed_model(
        &self,
        conversation_id: &str,
        model: &str,
        expected_ticket: Option<&AcpAnchorTicket>,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, TeamError> {
        let user_id = self.require_owner_user_id(conversation_id).await?;
        self.conversation_service
            .persist_confirmed_model(&user_id, conversation_id, model, expected_ticket)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn apply_attached_antigravity_model(&self, conversation_id: &str, model: &str) -> Result<bool, TeamError> {
        if !self
            .task_manager
            .get_task(conversation_id)
            .is_some_and(|task| task.agent_type() == aionui_common::AgentType::Antigravity)
        {
            return Ok(false);
        }
        let user_id = self.require_owner_user_id(conversation_id).await?;
        let response = self
            .conversation_service
            .set_config_option(
                &user_id,
                conversation_id,
                "model",
                SetConfigOptionRequest { value: model.into() },
            )
            .await
            .map_err(map_conversation_update_error)?;
        Ok(matches!(
            response.confirmation,
            aionui_api_types::ConfigOptionConfirmation::Observed
                | aionui_api_types::ConfigOptionConfirmation::PendingNextTurn
        ))
    }

    async fn conversation_model_facts(&self, conversation_id: &str) -> Result<TeamConversationModelFacts, TeamError> {
        let user_id = self.require_owner_user_id(conversation_id).await?;
        let row = self
            .conversation_repo
            .get(&user_id, conversation_id)
            .await?
            .ok_or_else(|| TeamError::AgentNotFound(conversation_id.to_owned()))?;
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
        let is_antigravity = row.r#type == aionui_common::AgentType::Antigravity.serde_name()
            || extra
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|backend| backend.eq_ignore_ascii_case("antigravity"));
        let raw_seed = extra.get("current_model_id").and_then(serde_json::Value::as_str);
        let runtime_seed_model_id = if is_antigravity {
            aionui_common::ModelSelectionKind::explicit(raw_seed).map(str::to_owned)
        } else {
            raw_seed.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
        };
        let confirmed_model_id = self
            .conversation_service
            .confirmed_model_id(&user_id, conversation_id)
            .await
            .map_err(map_conversation_update_error)?;
        Ok(TeamConversationModelFacts {
            confirmed_model_id,
            runtime_seed_model_id,
        })
    }

    async fn conversation_compaction_facts(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<TeamConversationCompactionFacts, TeamError> {
        let Some(row) = self.conversation_repo.get(user_id, conversation_id).await? else {
            return Ok(TeamConversationCompactionFacts::default());
        };
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);

        if row.r#type == AgentType::Aionrs.serde_name() {
            // Strictly read AionRS true full-compaction count (never microcompact_count,
            // and never create or query `acp_session` rows for AionRS).
            let live_count = self.task_manager.get_task(conversation_id).and_then(|task| match task {
                AgentInstance::Aionrs(mgr) => mgr.usage_snapshot().map(|snap| snap.compact_count),
                _ => None,
            });
            let persisted_count = extra
                .get("aionrs_context_usage")
                .and_then(|usage| usage.get("_meta"))
                .and_then(|meta| meta.get("compact_count"))
                .and_then(serde_json::Value::as_u64);
            return Ok(TeamConversationCompactionFacts {
                aionrs_compact_count: live_count.or(persisted_count),
                acp_session_id: None,
                antigravity_cli_program: None,
            });
        }

        let is_antigravity = row.r#type == AgentType::Antigravity.serde_name()
            || extra
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|backend| backend.eq_ignore_ascii_case("antigravity"));
        if !is_antigravity {
            return Ok(TeamConversationCompactionFacts::default());
        }

        let live_sid = self.task_manager.get_task(conversation_id).and_then(|task| {
            task.bound_session_watch()
                .borrow()
                .as_ref()
                .map(|bound| bound.backend_session_id.clone())
                .filter(|sid| !sid.trim().is_empty())
        });
        let persisted_sid = if live_sid.is_some() {
            None
        } else {
            self.conversation_service
                .acp_session_id(user_id, conversation_id)
                .await
                .map_err(map_conversation_update_error)?
        };

        let agent_id = self.resolve_agent_metadata(conversation_id).await.map(|meta| meta.id);
        let antigravity_cli_program = match self.agent_metadata_repo.list_all_for_user(user_id).await {
            Ok(rows) => aionui_ai_agent::resolve_antigravity_cli_program_from_rows(&rows, agent_id.as_deref()),
            Err(_) => None,
        };

        Ok(TeamConversationCompactionFacts {
            aionrs_compact_count: None,
            acp_session_id: live_sid.or(persisted_sid),
            antigravity_cli_program,
        })
    }

    async fn save_acp_runtime_mode(
        &self,
        conversation_id: &str,
        mode: &str,
        expected: Option<&AcpAnchorTicket>,
    ) -> Result<(), TeamError> {
        let user_id = self.require_owner_user_id(conversation_id).await?;
        self.conversation_service
            .persist_team_runtime_mode(&user_id, conversation_id, mode, expected)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn get_config_options(&self, conversation_id: &str) -> Result<GetConfigOptionsResponse, TeamError> {
        let user_id = self.require_owner_user_id(conversation_id).await?;
        self.conversation_service
            .get_config_options(&user_id, conversation_id)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn set_config_option(
        &self,
        conversation_id: &str,
        option_id: &str,
        request: SetConfigOptionRequest,
    ) -> Result<(SetConfigOptionResponse, Option<AcpAnchorTicket>), TeamError> {
        let user_id = self.require_owner_user_id(conversation_id).await?;
        self.conversation_service
            .set_config_option_with_anchor_ticket(&user_id, conversation_id, option_id, request)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn inspect_context_reset_support(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<ContextResetDiagnostic>, TeamError> {
        self.conversation_service
            .inspect_team_context_reset_support(user_id, conversation_id)
            .await
            .map(|support| support.diagnostic())
            .map_err(map_conversation_update_error)
    }

    async fn supports_acp_context_reset(&self, user_id: &str, conversation_id: &str) -> Result<bool, TeamError> {
        let Some(row) = self.conversation_repo.get(user_id, conversation_id).await? else {
            return Err(TeamError::AgentNotFound(conversation_id.to_owned()));
        };
        if row.r#type.eq_ignore_ascii_case("aionrs") {
            return Ok(false);
        }
        self.supports_context_reset(user_id, conversation_id).await
    }

    async fn latest_assistant_message_text(
        &self,
        user_id: &str,
        conversation_id: &str,
        since_ms: Option<i64>,
    ) -> Result<Option<String>, TeamError> {
        if self.conversation_repo.get(user_id, conversation_id).await?.is_none() {
            return Err(TeamError::AgentNotFound(conversation_id.to_owned()));
        }

        let mut params = MessagePageParams {
            limit: 64,
            direction: MessagePageDirection::InitialLatest,
        };
        loop {
            let page = self
                .conversation_repo
                .list_messages_page(user_id, conversation_id, &params)
                .await?;

            // The repository returns ascending pages. Match the live collector's
            // last nonblank text segment, including when tools split a turn.
            for row in page.items.iter().rev() {
                if since_ms.is_some_and(|since| row.created_at < since) {
                    return Ok(None);
                }
                if row.hidden || row.position.as_deref() != Some("left") || row.r#type != "text" {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&row.content)
                    && let Some(text) = value.get("content").and_then(serde_json::Value::as_str)
                    && !text.trim().is_empty()
                {
                    return Ok(Some(text.to_owned()));
                }
            }

            let Some(oldest) = page.items.first().filter(|_| page.has_more_before) else {
                return Ok(None);
            };
            params.direction = MessagePageDirection::Before {
                cursor: MessagePageCursor::from(oldest),
            };
        }
    }

    fn reserve_idle_conversation<'a>(
        &'a self,
        id: &'a str,
        request: &str,
    ) -> Result<Box<dyn Send + Sync + 'a>, TeamError> {
        self.conversation_service
            .reserve_idle_conversation(id, request)
            .map_err(map_conversation_update_error)
    }

    async fn context_reset_anchor(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<(aionui_db::AcpAnchorControl, Option<String>), TeamError> {
        match self
            .conversation_service
            .inspect_team_context_reset_support(user_id, conversation_id)
            .await
            .map_err(map_conversation_update_error)?
        {
            aionui_conversation::AcpContextResetSupport::Supported { session_id, control } => Ok((control, session_id)),
            rejected => Err(TeamError::ContextResetRejected(
                rejected.diagnostic().expect("rejected reset support"),
            )),
        }
    }

    async fn prepare_context_reset(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<aionui_team::provisioning::TeamResetPreparation, TeamError> {
        let (transport, rules_sha256, boot_generation) = self
            .conversation_service
            .prepare_team_context_reset(user_id, conversation_id)
            .await
            .map_err(map_conversation_update_error)?;
        Ok(aionui_team::provisioning::TeamResetPreparation {
            transport,
            rules_sha256,
            boot_generation,
        })
    }

    async fn commit_context_reset(
        &self,
        user_id: &str,
        conversation_id: &str,
        reset: aionui_team::provisioning::TeamResetAnchorRequest<'_>,
    ) -> Result<aionui_db::AcpAnchorTicket, TeamError> {
        self.conversation_service
            .commit_team_context_reset(
                user_id,
                conversation_id,
                aionui_conversation::AcpAnchorResetRequest {
                    request_id: reset.request_id,
                    scope: "team",
                    idempotency_key: reset.idempotency_key,
                    expected: reset.expected,
                },
                reset.preparation.transport,
                &reset.preparation.rules_sha256,
                reset.idle,
            )
            .await
            .map_err(map_conversation_update_error)
    }

    async fn verify_context_reset_rules(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected_rules: &str,
    ) -> Result<(), TeamError> {
        self.conversation_service
            .verify_team_context_reset_rules(user_id, conversation_id, expected_rules)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn revoke_context_reset_attempt(
        &self,
        user_id: &str,
        conversation_id: &str,
        ticket: &aionui_db::AcpAnchorTicket,
    ) -> Result<(), TeamError> {
        self.conversation_service
            .revoke_acp_anchor_attempt(user_id, conversation_id, ticket)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn warmup_context_reset(
        &self,
        user_id: &str,
        conversation_id: &str,
        task_manager: &Arc<dyn IWorkerTaskManager>,
        reset: aionui_team::provisioning::TeamResetWarmup<'_>,
    ) -> Result<(), TeamError> {
        self.conversation_service
            .warmup_team_context_reset(user_id, conversation_id, task_manager, reset.ticket, reset.rules_sha256)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn run_context_handoff(
        &self,
        user_id: &str,
        conversation_id: &str,
        ticket: &aionui_db::AcpAnchorTicket,
        file: &aionui_ai_agent::handoff_guard::VerifiedHandoffFile,
        role_prompt: &str,
    ) -> aionui_ai_agent::handoff_guard::HandoffTurnResult {
        self.conversation_service
            .run_team_context_handoff(user_id, conversation_id, ticket, file, role_prompt)
            .await
    }

    async fn warmup_agent_process(
        &self,
        user_id: &str,
        conversation_id: &str,
        task_manager: &Arc<dyn IWorkerTaskManager>,
    ) -> Result<(), TeamError> {
        self.conversation_service
            .warmup(user_id, conversation_id, task_manager)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn delete_team_conversation(&self, user_id: &str, conversation_id: &str) -> Result<(), TeamError> {
        self.conversation_service
            .delete(user_id, conversation_id)
            .await
            .map_err(map_conversation_update_error)
    }

    async fn team_tool_agent_id(&self, conversation_id: &str) -> Option<String> {
        self.resolve_agent_metadata(conversation_id).await.map(|row| row.id)
    }

    async fn lookup_team_binding_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TeamConversationBindingLookup>, TeamError> {
        let Some(user_id) = self.owner_user_id(conversation_id).await? else {
            return Ok(None);
        };
        let Some(row) = self.conversation_repo.get(&user_id, conversation_id).await? else {
            return Ok(None);
        };
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap_or(serde_json::Value::Null);
        Ok(Some(TeamConversationBindingLookup {
            conversation_id: row.id,
            user_id: row.user_id,
            team_id: extra
                .get("teamId")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            slot_id: extra
                .get("slot_id")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            role: extra
                .get("role")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        }))
    }
}

#[async_trait]
impl TeamConversationLookupPort for TeamConversationAdapters {
    async fn lookup_team_binding_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TeamConversationBindingLookup>, TeamError> {
        <Self as TeamConversationProvisioningPort>::lookup_team_binding_by_conversation(self, conversation_id).await
    }
}

fn is_retryable_conversation_busy(error: &ConversationError) -> bool {
    matches!(error, ConversationError::Busy { reason } if reason.contains("already running"))
}

fn map_conversation_create_error(error: ConversationError) -> TeamError {
    match error {
        ConversationError::WorkspacePathUnavailable { path } => TeamError::WorkspacePathUnavailable(path),
        ConversationError::WorkspacePathRuntimeUnavailable { path } => TeamError::WorkspacePathRuntimeUnavailable(path),
        other => TeamError::InvalidRequest(format!("failed to create conversation: {other}")),
    }
}

fn map_conversation_update_error(error: ConversationError) -> TeamError {
    match error {
        ConversationError::WorkspacePathUnavailable { path } => TeamError::WorkspacePathUnavailable(path),
        ConversationError::WorkspacePathRuntimeUnavailable { path } => TeamError::WorkspacePathRuntimeUnavailable(path),
        ConversationError::Forbidden { reason } => TeamError::Forbidden(reason),
        ConversationError::ModelNotFound { reason } => TeamError::ModelNotFound(reason),
        ConversationError::ActiveAgentNotFound { conversation_id } => TeamError::RuntimeNotReady { conversation_id },
        ConversationError::NotFound { id } => TeamError::InvalidRequest(format!("conversation not found: {id}")),
        ConversationError::NotFoundReason { reason } => TeamError::InvalidRequest(reason),
        ConversationError::ContextReset(code) => TeamError::ContextResetRejected(code),
        other => TeamError::InvalidRequest(other.to_string()),
    }
}

fn map_conversation_turn_error(error: ConversationError) -> AgentTurnExecutionError {
    match error {
        ConversationError::Busy { reason } => AgentTurnExecutionError::Skipped { reason },
        other => AgentTurnExecutionError::Failed {
            reason: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_conversation::skill_resolver::ExtensionSkillResolver;
    use aionui_db::models::ConversationRow;
    use aionui_db::{
        CreateAcpSessionParams, IAcpSessionRepository, SqliteAcpSessionRepository, SqliteAgentMetadataRepository,
        SqliteConversationRepository, SqliteSkillRepository, init_database_memory,
    };

    const OWNER: &str = "system_default_user";

    async fn sqlite_adapters(
        work_dir: &std::path::Path,
    ) -> (TeamConversationAdapters, Arc<SqliteAcpSessionRepository>) {
        let db = init_database_memory().await.unwrap();
        let pool = db.pool();
        let conversations = Arc::new(SqliteConversationRepository::new(pool.clone()).with_write_gate(db.write_gate()));
        let anchors = Arc::new(SqliteAcpSessionRepository::new(pool.clone()));
        let metadata = Arc::new(SqliteAgentMetadataRepository::new(pool.clone()));
        let skill_resolver = Arc::new(ExtensionSkillResolver::new(
            Arc::new(aionui_extension::resolve_skill_paths(work_dir, work_dir)),
            Arc::new(SqliteSkillRepository::new(pool.clone())),
        ));
        let manager = Arc::new(aionui_ai_agent::WorkerTaskManagerImpl::new(Arc::new(|_| {
            Box::pin(async { Err(aionui_ai_agent::AgentError::internal("unexpected runtime build")) })
        })));
        let service = ConversationService::new(
            work_dir.to_path_buf(),
            Arc::new(aionui_realtime::BroadcastEventBus::new(16)),
            skill_resolver,
            manager.clone(),
            conversations.clone(),
            metadata.clone(),
            anchors.clone(),
        );
        (
            TeamConversationAdapters::new(service, conversations, metadata, manager),
            anchors,
        )
    }

    async fn insert_conversation(repo: &dyn IConversationRepository, id: &str, kind: &str) {
        repo.create(&ConversationRow {
            id: id.into(),
            user_id: OWNER.into(),
            name: id.into(),
            r#type: kind.into(),
            extra: "{}".into(),
            model: None,
            status: Some("pending".into()),
            source: None,
            channel_chat_id: None,
            pinned: false,
            pinned_at: None,
            created_at: 1,
            updated_at: 1,
            project_id: None,
            folder_id: None,
            name_source: None,
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn latest_assistant_message_text_scans_past_tools_and_respects_owner_and_cutoff() {
        let work = tempfile::tempdir().unwrap();
        let (adapters, _) = sqlite_adapters(work.path()).await;
        let repo = adapters.conversation_repo.as_ref();
        let conversation_id = "completion";
        insert_conversation(repo, conversation_id, "acp").await;

        let mut rows = vec![
            ("older", 10, "left", "text", false, r#"{"content":"prior turn"}"#),
            (
                "text-b",
                20,
                "left",
                "text",
                false,
                r#"{"content":"[handoff] latest.md"}"#,
            ),
            ("text-a", 20, "left", "text", false, r#"{"content":"earlier segment"}"#),
            ("text-hidden", 20, "left", "text", true, r#"{"content":"superseded"}"#),
            ("text-empty", 21, "left", "text", false, r#"{"content":"  "}"#),
            ("text-malformed", 22, "left", "text", false, "not json"),
            ("tip", 23, "left", "tips", false, r#"{"content":"tip"}"#),
            ("user", 24, "right", "text", false, r#"{"content":"next prompt"}"#),
        ];
        let tool_ids: Vec<_> = (0..70).map(|index| format!("tool-{index:02}")).collect();
        rows.extend(
            tool_ids
                .iter()
                .map(|id| (id.as_str(), 25, "left", "acp_tool_call", false, r#"{"content":"tool"}"#)),
        );
        for (id, created_at, position, kind, hidden, content) in rows {
            repo.insert_message(
                OWNER,
                &MessageRow {
                    id: id.into(),
                    conversation_id: conversation_id.into(),
                    msg_id: Some(id.into()),
                    r#type: kind.into(),
                    content: content.into(),
                    position: Some(position.into()),
                    status: Some("finish".into()),
                    hidden,
                    created_at,
                    backend_turn_id: None,
                },
            )
            .await
            .unwrap();
        }

        for since in [None, Some(20)] {
            assert_eq!(
                adapters
                    .latest_assistant_message_text(OWNER, conversation_id, since)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("[handoff] latest.md")
            );
        }
        assert_eq!(
            adapters
                .latest_assistant_message_text(OWNER, conversation_id, Some(21))
                .await
                .unwrap(),
            None
        );
        for (user, id) in [(OWNER, "missing"), ("other-user", conversation_id)] {
            assert!(matches!(
                adapters.latest_assistant_message_text(user, id, None).await,
                Err(TeamError::AgentNotFound(missing)) if missing == id
            ));
        }
    }

    #[tokio::test]
    async fn supports_acp_context_reset_excludes_aionrs_and_delegates_acp_support() {
        let work = tempfile::tempdir().unwrap();
        let (adapters, anchors) = sqlite_adapters(work.path()).await;
        let repo = adapters.conversation_repo.as_ref();
        insert_conversation(repo, "aionrs", "aionrs").await;
        insert_conversation(repo, "acp", "acp").await;
        assert!(adapters.supports_context_reset(OWNER, "aionrs").await.unwrap());
        assert!(!adapters.supports_acp_context_reset(OWNER, "aionrs").await.unwrap());
        assert!(!adapters.supports_acp_context_reset(OWNER, "acp").await.unwrap());

        anchors
            .create(&CreateAcpSessionParams {
                user_id: OWNER,
                conversation_id: "acp",
                agent_source: "builtin",
                agent_id: "codex",
            })
            .await
            .unwrap();
        assert!(adapters.supports_acp_context_reset(OWNER, "acp").await.unwrap());
        assert!(matches!(
            adapters.supports_acp_context_reset("other-user", "acp").await,
            Err(TeamError::AgentNotFound(id)) if id == "acp"
        ));
    }

    #[test]
    fn parse_available_command_names_extracts_names() {
        // The persisted snapshot shape written by the registry:
        // a JSON array of `{ "name", "description" }` objects.
        let raw = r#"[{"name":"compact","description":"summarize"},{"name":"init","description":"agents.md"}]"#;
        assert_eq!(
            parse_available_command_names(raw),
            Some(vec!["compact".to_owned(), "init".to_owned()])
        );
        // Empty array → parsed, empty list (a legitimate "no commands" snapshot;
        // caller falls through QUIETLY, no warn).
        assert_eq!(parse_available_command_names("[]"), Some(Vec::<String>::new()));
        // Malformed JSON, or valid JSON of an unexpected (non-array) shape → `None`
        // (caller logs a `warn` and falls through to the next catalog source).
        assert_eq!(parse_available_command_names("not json"), None);
        assert_eq!(parse_available_command_names("{}"), None);
    }

    #[test]
    fn persisted_snapshot_fallback_preserves_every_stored_mcp_field() {
        // The fallback used when an assistant binding cannot be resolved: it must
        // hand back exactly what the conversation already carries, so a member
        // whose assistant was deleted keeps its working MCP set instead of being
        // downgraded to "no MCP".
        let extra = serde_json::json!({
            "mcp_server_ids": ["mcp-a", "mcp-b"],
            "session_mcp_servers": [{
                "id": "mcp-builtin",
                "name": "chrome-devtools",
                "transport": { "type": "stdio", "command": "node", "args": [], "env": {} }
            }],
            "mcp_servers": ["mcp-a", "chrome-devtools"],
            "mcp_statuses": [{ "id": "mcp-c", "name": "broken", "status": "failed", "reason": "boom" }],
        });

        let resolution = persisted_mcp_snapshot_resolution(&extra);

        assert_eq!(resolution.snapshot.mcp_server_ids, vec!["mcp-a", "mcp-b"]);
        assert_eq!(resolution.snapshot.session_mcp_servers.len(), 1);
        assert_eq!(resolution.snapshot.session_mcp_servers[0].name, "chrome-devtools");
        assert_eq!(resolution.snapshot.mcp_servers, vec!["mcp-a", "chrome-devtools"]);
        assert_eq!(resolution.snapshot.mcp_statuses.len(), 1);
        // No assistant binding was resolved, so there is no fingerprint to
        // compare against — callers must not record one.
        assert_eq!(resolution.fingerprint, None);
    }

    #[test]
    fn persisted_snapshot_fallback_tolerates_absent_and_malformed_fields() {
        let resolution = persisted_mcp_snapshot_resolution(&serde_json::json!({ "mcp_server_ids": "not-a-list" }));

        assert!(resolution.snapshot.mcp_server_ids.is_empty());
        assert!(resolution.snapshot.session_mcp_servers.is_empty());
        assert!(resolution.snapshot.mcp_servers.is_empty());
        assert!(resolution.snapshot.mcp_statuses.is_empty());
        assert_eq!(resolution.fingerprint, None);
    }

    #[test]
    fn active_agent_missing_maps_to_team_runtime_not_ready() {
        let err = map_conversation_update_error(ConversationError::ActiveAgentNotFound {
            conversation_id: "conv-1".into(),
        });

        assert!(matches!(
            err,
            TeamError::RuntimeNotReady {
                conversation_id: ref id
            } if id == "conv-1"
        ));
    }
}
