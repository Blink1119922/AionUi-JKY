//! Agent-session operations on ConversationService.
//!
//! These forward to the active AgentInstance (via `self.task(id)`) for
//! config-options/usage/slash-commands/side-question queries, plus workspace
//! browsing that needs the conversations.extra.workspace field.
//!
//! Kept in a separate file from service.rs to avoid pushing that file
//! over 2000 lines.

use std::collections::HashMap;
use std::path::Component;

use aionui_ai_agent::session_agent::dead_resume_anchor_cleared_tip;
use aionui_ai_agent::{AcpError, AgentError, AgentInstance};
use aionui_api_types::{
    ConfigOptionConfirmation, ContextResetDiagnostic, GetConfigOptionsResponse, SetConfigOptionRequest,
    SetConfigOptionResponse, SideQuestionRequest, SideQuestionResponse, SlashCommandItem, WorkspaceBrowseQuery,
    WorkspaceEntry,
};
use aionui_common::{AgentKillReason, AgentType, ErrorChain, ModelSelectionKind};
use aionui_db::{
    AcpAnchorControl, AcpAnchorTicket, AcpAnchorWrite, PersistedSessionState, SaveRuntimeStateParams,
    lock_acp_session_anchor,
};
use tracing::warn;

use crate::ConversationError;
use crate::runtime_persistence::RuntimeWriteKind;
use crate::service::{AssistantRuntimePreferenceUpdate, ConversationService};

const MAX_DIR_DEPTH: usize = 10;

async fn agent_has_proven_dead_resume_anchor(agent: &AgentInstance, pre_ticket: Option<&AcpAnchorTicket>) -> bool {
    match agent {
        AgentInstance::Session(task) => task.has_unrecovered_resume_failure_proof().await,
        _ => pre_ticket
            .and_then(|ticket| ticket.expected_prev_session_id.as_deref())
            .is_some_and(|sid| agent.as_task().has_positive_resume_failure_proof(sid)),
    }
}

pub(crate) fn is_antigravity_conversation_row(row: &aionui_db::models::ConversationRow) -> bool {
    if row.r#type == AgentType::Antigravity.serde_name() {
        return true;
    }
    serde_json::from_str::<serde_json::Value>(&row.extra)
        .ok()
        .and_then(|extra| {
            extra
                .get("backend")
                .and_then(serde_json::Value::as_str)
                .map(|backend| backend.eq_ignore_ascii_case("antigravity"))
        })
        .unwrap_or(false)
}

pub(crate) fn normalize_conversation_model(model: Option<&str>, is_antigravity: bool) -> Option<&str> {
    if is_antigravity {
        ModelSelectionKind::explicit(model)
    } else {
        model.map(str::trim).filter(|value| !value.is_empty())
    }
}

fn runtime_model_selection(state: &PersistedSessionState, is_antigravity: bool) -> Option<String> {
    let raw = state.config_selections_json.as_deref()?;
    let selections: HashMap<String, String> = serde_json::from_str(raw).ok()?;
    normalize_conversation_model(selections.get("model").map(String::as_str), is_antigravity).map(str::to_owned)
}

impl ConversationService {
    // ── Config Options ──────────────────────────────────────────────

    pub async fn get_config_options(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<GetConfigOptionsResponse, ConversationError> {
        self.ensure_owned_conversation(user_id, conversation_id).await?;
        let runtime = self.runtime_state();
        let _config = runtime.begin_config_update(conversation_id)?;
        if self.runtime_state().is_restarting(conversation_id) {
            return Err(ConversationError::RuntimeRestarting {
                conversation_id: conversation_id.to_owned(),
            });
        }
        self.task(conversation_id)?
            .get_config_options()
            .await
            .map_err(ConversationError::from)
    }

    /// Read the persisted choice, never a picker default or assistant-wide preference.
    pub async fn confirmed_thought_level(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<String>, ConversationError> {
        let Some(raw) = self
            .acp_session_repo()
            .load_runtime_state_for_user(user_id, conversation_id)
            .await?
            .and_then(|state| state.config_selections_json)
        else {
            return Ok(None);
        };
        let Ok(options) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(None);
        };
        if let Some(level) = aionui_common::thought_level::extract_thought_level_from_config_options(&options) {
            return Ok(Some(level));
        }
        // ACP agents may advertise a private option id with the standard category.
        if let Some(agent) = self.task_manager().get_task(conversation_id)
            && let Ok(catalog) = agent.get_config_options().await
            && let Some(option) = catalog
                .config_options
                .iter()
                .find(|option| option.category.as_deref() == Some("thought_level"))
        {
            return Ok(options
                .get(&option.id)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned));
        }
        Ok(None)
    }

    /// Return the last model explicitly selected through the config write path
    /// (falling back to `conversation_assistant_snapshots.resolved_model_id` ONLY
    /// for standalone non-team conversations upgraded from pre-`config_selections`
    /// releases, while keeping team member slots strictly immune).
    pub async fn confirmed_model_id(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<String>, ConversationError> {
        let row = self
            .conversation_repo()
            .get(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load conversation: {e}")))?
            .ok_or_else(|| ConversationError::NotFound {
                id: conversation_id.to_owned(),
            })?;
        let is_antigravity = is_antigravity_conversation_row(&row);
        let runtime_state = self
            .acp_session_repo()
            .load_runtime_state_for_user(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load runtime model state: {e}")))?;
        let config_selection = runtime_state
            .as_ref()
            .and_then(|state| runtime_model_selection(state, is_antigravity));
        if config_selection.is_some() || crate::session_mentions::team_id_from_extra_str(&row.extra).is_some() {
            return Ok(config_selection);
        }
        let snapshot = self
            .conversation_repo()
            .get_assistant_snapshot(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load assistant model snapshot: {e}")))?;
        Ok(snapshot.and_then(|s| {
            normalize_conversation_model(s.resolved_model_id.as_deref(), is_antigravity).map(str::to_owned)
        }))
    }

    /// Repair a roster-derived configuration seed while preserving the resume
    /// anchor and any model selected through the runtime config endpoint.
    pub async fn reconcile_antigravity_model_seed(
        &self,
        user_id: &str,
        conversation_id: &str,
        model: &str,
        seed_changed: bool,
    ) -> Result<bool, ConversationError> {
        let _commit = lock_acp_session_anchor(conversation_id).await;
        let row = self.acp_session_repo().get_for_user(user_id, conversation_id).await?;
        let state = row
            .as_ref()
            .map(|row| PersistedSessionState::decode(&row.session_config))
            .transpose()?;
        if state
            .as_ref()
            .is_some_and(|state| runtime_model_selection(state, true).is_some())
        {
            return Ok(false);
        }
        let recorded_model = state.as_ref().and_then(|state| state.current_model_id.as_deref());
        if !seed_changed && recorded_model.is_none_or(|recorded| recorded == model) {
            return Ok(false);
        }

        let runtime = self.runtime_state();
        let _config = runtime.begin_config_update(conversation_id)?;
        self.persist_runtime_assistant_snapshot(
            user_id,
            conversation_id,
            AssistantRuntimePreferenceUpdate {
                model: Some(model),
                permission: None,
                thought_level: None,
            },
        )
        .await?;
        if seed_changed {
            self.update_extra_locked(
                user_id,
                conversation_id,
                serde_json::json!({ "current_model_id": model }),
            )
            .await?;
        }
        if let Some(row) = row
            && recorded_model != Some(model)
        {
            let ticket = AcpAnchorControl::decode(&row.session_config)?.ticket(row.session_id);
            let update = AcpAnchorWrite::SaveRuntime(SaveRuntimeStateParams {
                current_model_id: Some(Some(model)),
                ..Default::default()
            });
            if !self
                .acp_session_repo()
                .compare_and_swap_anchor_for_user(user_id, conversation_id, &ticket, update)
                .await?
            {
                return Err(ContextResetDiagnostic::AnchorCasConflict.into());
            }
        }
        Ok(true)
    }

    /// Persist an already-observed model selection into every conversation
    /// source used when a Team member runtime is rebuilt.
    pub async fn persist_confirmed_model(
        &self,
        user_id: &str,
        conversation_id: &str,
        model: &str,
        expected_ticket: Option<&AcpAnchorTicket>,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, ConversationError> {
        let row = self
            .conversation_repo()
            .get(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load conversation: {e}")))?
            .ok_or_else(|| ConversationError::NotFound {
                id: conversation_id.to_owned(),
            })?;
        let is_antigravity = is_antigravity_conversation_row(&row);
        let Some(model) = normalize_conversation_model(Some(model), is_antigravity) else {
            return Err(ConversationError::BadRequest {
                reason: "model must not be empty".into(),
            });
        };
        let commit = lock_acp_session_anchor(conversation_id).await;
        let live_ticket = match (expected_ticket, self.task_manager().get_task(conversation_id)) {
            (None, Some(agent)) => agent.configuration_anchor_ticket().await?,
            _ => None,
        };
        self.save_acp_runtime_choice(
            user_id,
            conversation_id,
            "model",
            model,
            expected_ticket.or(live_ticket.as_ref()),
        )
        .await?;
        self.update_extra_locked(
            user_id,
            conversation_id,
            serde_json::json!({ "current_model_id": model }),
        )
        .await?;

        self.persist_runtime_assistant_snapshot(
            user_id,
            conversation_id,
            AssistantRuntimePreferenceUpdate {
                model: Some(model),
                permission: None,
                thought_level: None,
            },
        )
        .await?;
        Ok(commit)
    }

    pub async fn set_config_option(
        &self,
        user_id: &str,
        conversation_id: &str,
        option_id: &str,
        req: SetConfigOptionRequest,
    ) -> Result<SetConfigOptionResponse, ConversationError> {
        self.set_config_option_with_anchor_ticket(user_id, conversation_id, option_id, req)
            .await
            .map(|(response, _)| response)
    }

    pub async fn set_config_option_with_anchor_ticket(
        &self,
        user_id: &str,
        conversation_id: &str,
        option_id: &str,
        req: SetConfigOptionRequest,
    ) -> Result<(SetConfigOptionResponse, Option<AcpAnchorTicket>), ConversationError> {
        if option_id.trim().is_empty() {
            return Err(ConversationError::BadRequest {
                reason: "option_id must not be empty".into(),
            });
        }
        if req.value.trim().is_empty() {
            return Err(ConversationError::BadRequest {
                reason: "value must not be empty".into(),
            });
        }
        self.ensure_owned_conversation(user_id, conversation_id).await?;
        let runtime = self.runtime_state();
        let _config = runtime.begin_config_update(conversation_id)?;
        if self.runtime_state().is_restarting(conversation_id) {
            return Err(ConversationError::RuntimeRestarting {
                conversation_id: conversation_id.to_owned(),
            });
        }
        let agent = self.task(conversation_id)?;
        let pre_ticket = agent.configuration_anchor_ticket().await?;
        let can_rebuild = matches!(
            option_id,
            "model" | "mode" | "effort" | "reasoning_effort" | "thought_level"
        );
        let update = if can_rebuild && agent_has_proven_dead_resume_anchor(&agent, pre_ticket.as_ref()).await {
            None
        } else {
            Some(agent.set_config_option(option_id, &req.value).await)
        };
        let (agent, pre_ticket, response) = match update {
            Some(Ok(response)) => (agent, pre_ticket, response),
            Some(Err(err))
                if !(can_rebuild
                    && (!matches!(&agent, AgentInstance::Session(_)) || matches!(&err, AgentError::NotFound(_)))
                    && agent_has_proven_dead_resume_anchor(&agent, pre_ticket.as_ref()).await) =>
            {
                if matches!(&err, AgentError::Acp(AcpError::NotConnected)) {
                    warn!(
                        conversation_id,
                        option_id,
                        reason = ?AgentKillReason::AgentErrorRecovery,
                        error = %ErrorChain(&err),
                        "ACP config option failed because protocol is disconnected; evicting task"
                    );
                    if let Some(wait) = self.task_manager().kill_matching_task_and_wait(
                        conversation_id,
                        &agent,
                        Some(AgentKillReason::AgentErrorRecovery),
                    ) {
                        let _ = wait.await;
                    }
                }
                return Err(ConversationError::from(err));
            }
            _ => {
                self.rebuild_after_config_resume_failure(
                    user_id,
                    conversation_id,
                    &agent,
                    pre_ticket.as_ref(),
                    option_id,
                    &req.value,
                )
                .await?
            }
        };

        let _commit = lock_acp_session_anchor(conversation_id).await;
        let expected_ticket = match pre_ticket {
            None => None,
            Some(pre) => {
                let confirmed = agent
                    .configuration_anchor_ticket()
                    .await?
                    .ok_or(ContextResetDiagnostic::AnchorCasConflict)?;
                if !pre.same_attempt(&confirmed)
                    || (pre.expected_prev_session_id.is_some()
                        && pre.expected_prev_session_id != confirmed.expected_prev_session_id)
                {
                    return Err(ContextResetDiagnostic::AnchorCasConflict.into());
                }
                self.acp_anchor_write_ticket(user_id, conversation_id, Some(&confirmed))
                    .await?;
                if !self
                    .task_manager()
                    .get_task(conversation_id)
                    .is_some_and(|current| current.is_same_task(&agent))
                {
                    return Err(ContextResetDiagnostic::AnchorCasConflict.into());
                }
                Some(confirmed)
            }
        };

        // Mirror runtime model/mode/thought-level switches into the persisted assistant
        // snapshot + preference so the next conversation seeded from this
        // assistant in `auto` mode reflects the latest pick.
        //
        // `PendingNextTurn` counts: it means the agent WILL apply the value from the next
        // turn, so it is the user's settled choice, merely not in force yet. codex reports
        // every mode switch that way (its schema documents `permissions` as "for
        // subsequent turns"), so excluding it would strip preference memory from every
        // codex conversation. `CommandAck` still does NOT count — it means nothing could
        // be established either way. Persistence failures are logged but do not roll back
        // the user-facing config switch.
        if matches!(
            response.confirmation,
            ConfigOptionConfirmation::Observed | ConfigOptionConfirmation::PendingNextTurn
        ) {
            let category = response
                .config_options
                .as_ref()
                .and_then(|options| options.iter().find(|option| option.id == option_id))
                .and_then(|option| option.category.as_deref())
                .unwrap_or(option_id);
            let normalized_model = (category == "model" && agent.agent_type() == AgentType::Antigravity)
                .then(|| ModelSelectionKind::explicit(Some(req.value.as_str())))
                .flatten();
            let updates = match category {
                "model" => Some(AssistantRuntimePreferenceUpdate {
                    model: Some(normalized_model.unwrap_or(req.value.as_str())),
                    permission: None,
                    thought_level: None,
                }),
                "mode" => Some(AssistantRuntimePreferenceUpdate {
                    model: None,
                    permission: Some(req.value.as_str()),
                    thought_level: None,
                }),
                key if aionui_common::thought_level::is_thought_level_config_key(key) => {
                    Some(AssistantRuntimePreferenceUpdate {
                        model: None,
                        permission: None,
                        thought_level: Some(req.value.as_str()),
                    })
                }
                _ => None,
            };
            if let Some(updates) = updates {
                if category == "model" && agent.agent_type() == AgentType::Antigravity {
                    drop(_commit);
                    drop(
                        self.persist_confirmed_model(user_id, conversation_id, &req.value, expected_ticket.as_ref())
                            .await?,
                    );
                } else if let Err(err) = self
                    .persist_runtime_assistant_snapshot(user_id, conversation_id, updates)
                    .await
                {
                    warn!(
                        conversation_id,
                        option_id,
                        error = %ErrorChain(&err),
                        "Failed to persist runtime assistant snapshot after set_config_option",
                    );
                }
                if let Err(err) = self
                    .persist_runtime_assistant_preferences(user_id, conversation_id, updates)
                    .await
                {
                    warn!(
                        conversation_id,
                        option_id,
                        error = %ErrorChain(&err),
                        "Failed to persist runtime assistant preferences after set_config_option",
                    );
                }
            }
        }

        Ok((response, expected_ticket))
    }

    async fn rebuild_after_config_resume_failure(
        &self,
        user_id: &str,
        conversation_id: &str,
        agent: &AgentInstance,
        pre_ticket: Option<&AcpAnchorTicket>,
        option_id: &str,
        value: &str,
    ) -> Result<(AgentInstance, Option<AcpAnchorTicket>, SetConfigOptionResponse), ConversationError> {
        let persisted_value = if option_id == "model" && agent.agent_type() == AgentType::Antigravity {
            ModelSelectionKind::explicit(Some(value))
                .ok_or_else(|| ConversationError::bad_request("Select a concrete Antigravity model"))?
        } else {
            value
        };
        let expected = pre_ticket
            .filter(|ticket| ticket.expected_prev_session_id.is_some())
            .ok_or(ContextResetDiagnostic::AnchorCasConflict)?;
        let persistence = self.runtime_persistence();
        if self.runtime_state().active_turn_id_for(conversation_id).is_some()
            || !persistence.allows(conversation_id, RuntimeWriteKind::AcpRecoveryCleanup)
        {
            return Err(ConversationError::ConversationBusy {
                conversation_id: conversation_id.to_owned(),
                reason: "The conversation is processing a turn or closing".into(),
            });
        }

        let cleared = match agent {
            AgentInstance::Session(task) => task.clear_dead_resume_anchor_if_proven().await?,
            _ => {
                let _commit = lock_acp_session_anchor(conversation_id).await;
                self.acp_session_repo()
                    .compare_and_swap_anchor_for_user(
                        user_id,
                        conversation_id,
                        expected,
                        AcpAnchorWrite::ClearDeadAnchor,
                    )
                    .await?
            }
        };
        if !cleared {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }

        if self.runtime_state().active_turn_id_for(conversation_id).is_none()
            && persistence.allows(conversation_id, RuntimeWriteKind::TerminalFinalize)
        {
            let tip = dead_resume_anchor_cleared_tip();
            let row = aionui_db::models::MessageRow {
                id: Self::mint_msg_id(),
                conversation_id: conversation_id.to_owned(),
                msg_id: None,
                r#type: "tips".into(),
                content: serde_json::json!({
                    "content": tip.content,
                    "type": tip.tip_type,
                    "code": tip.code,
                    "params": tip.params,
                    "supersedes_key": tip.supersedes_key,
                })
                .to_string(),
                position: Some("left".into()),
                status: Some("finish".into()),
                hidden: false,
                created_at: aionui_common::now_ms(),
                backend_turn_id: None,
            };
            if let Err(err) = self.insert_raw_message(user_id, &row).await {
                warn!(conversation_id, error = %ErrorChain(&err), "Failed to persist cleared resume anchor tip");
            }
        }

        let cleared_ticket = AcpAnchorTicket {
            anchor_epoch: expected.anchor_epoch,
            ..Default::default()
        };
        let wait = {
            let _commit = lock_acp_session_anchor(conversation_id).await;
            self.acp_anchor_write_ticket(user_id, conversation_id, Some(&cleared_ticket))
                .await?;
            self.task_manager()
                .kill_matching_task_and_wait(conversation_id, agent, Some(AgentKillReason::AgentErrorRecovery))
                .ok_or(ContextResetDiagnostic::AnchorCasConflict)?
        };
        wait.await?;

        let persisted_key = if matches!(option_id, "effort" | "reasoning_effort" | "thought_level") {
            "effort"
        } else {
            option_id
        };
        {
            let _commit = lock_acp_session_anchor(conversation_id).await;
            self.save_acp_runtime_choice(
                user_id,
                conversation_id,
                persisted_key,
                persisted_value,
                Some(&cleared_ticket),
            )
            .await?;
        }

        self.warmup(user_id, conversation_id, self.task_manager()).await?;
        let fresh_agent = self.task(conversation_id)?;
        let fresh_ticket = fresh_agent.configuration_anchor_ticket().await?;
        let response = fresh_agent.set_config_option(option_id, value).await?;
        Ok((fresh_agent, fresh_ticket, response))
    }

    // ── Usage / Slash commands ──────────────────────────────────────

    pub async fn get_usage(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<serde_json::Value>, ConversationError> {
        let conversation = self
            .conversation_repo()
            .get(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load conversation: {e}")))?
            .ok_or_else(|| ConversationError::NotFound {
                id: conversation_id.to_owned(),
            })?;
        // A reaped task must NOT mean "no usage". The indicator's whole point is
        // to survive switching away and back: ACP/direct-CLI sessions read from
        // `acp_session.session_config.runtime.context_usage`, while AionRS reads
        // from `conversations.extra.aionrs_context_usage` (never touching `acp_session`).
        let is_aionrs = conversation.r#type == aionui_common::AgentType::Aionrs.serde_name();
        if let Ok(task) = self.task(conversation_id) {
            let live = task.get_usage().await.map_err(ConversationError::from)?;
            if live.is_some() || !is_aionrs {
                return Ok(live);
            }
        }
        if is_aionrs {
            return Ok(serde_json::from_str::<serde_json::Value>(&conversation.extra)
                .ok()
                .and_then(|v| v.get("aionrs_context_usage").cloned())
                .filter(|v| v.is_object()));
        }
        let state = self
            .acp_session_repo()
            .load_runtime_state_for_user(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load usage state: {e}")))?;
        Ok(state
            .and_then(|s| s.context_usage_json)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok()))
    }

    pub async fn get_slash_commands(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Vec<SlashCommandItem>, ConversationError> {
        self.ensure_owned_conversation(user_id, conversation_id).await?;
        self.task(conversation_id)?
            .get_slash_commands()
            .await
            .map_err(ConversationError::from)
    }

    // ── Side question ───────────────────────────────────────────────

    pub async fn handle_side_question(
        &self,
        user_id: &str,
        conversation_id: &str,
        req: SideQuestionRequest,
    ) -> Result<SideQuestionResponse, ConversationError> {
        self.ensure_owned_conversation(user_id, conversation_id).await?;
        // `AgentInstance::handle_side_question` already validates that the
        // question is non-empty; no need to duplicate the check here.
        self.task(conversation_id)?
            .handle_side_question(req)
            .await
            .map_err(ConversationError::from)
    }

    async fn ensure_owned_conversation(&self, user_id: &str, conversation_id: &str) -> Result<(), ConversationError> {
        let exists = self
            .conversation_repo()
            .get(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load conversation: {e}")))?
            .is_some();
        if exists {
            Ok(())
        } else {
            Err(ConversationError::NotFound {
                id: conversation_id.to_owned(),
            })
        }
    }

    // ── Workspace browsing ──────────────────────────────────────────

    /// Enumerate entries under `query.path` inside the conversation's
    /// workspace root. Enforces workspace isolation (no traversal outside
    /// the root, with an allowance for symlinked sub-directories) and a
    /// depth cap of [`MAX_DIR_DEPTH`].
    pub async fn browse_workspace(
        &self,
        user_id: &str,
        conversation_id: &str,
        query: WorkspaceBrowseQuery,
    ) -> Result<Vec<WorkspaceEntry>, ConversationError> {
        if query.path.trim().is_empty() {
            return Err(ConversationError::BadRequest {
                reason: "path must not be empty".into(),
            });
        }

        let row = self
            .conversation_repo()
            .get(user_id, conversation_id)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to load conversation: {e}")))?
            .ok_or_else(|| ConversationError::NotFound {
                id: conversation_id.to_owned(),
            })?;

        let extra: serde_json::Value = serde_json::from_str(&row.extra)
            .map_err(|e| ConversationError::internal(format!("Invalid extra JSON: {e}")))?;
        let workspace = extra
            .get("workspace")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if workspace.is_empty() {
            return Err(ConversationError::BadRequest {
                reason: "Conversation has no workspace assigned".into(),
            });
        }

        let relative_path = query.path.trim_start_matches('/');
        let relative_path_obj = std::path::Path::new(relative_path);
        if relative_path_obj
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(ConversationError::BadRequest {
                reason: "Path traversal outside workspace is not allowed".into(),
            });
        }

        // Resolve the browsed path relative to the workspace root
        let base = std::path::Path::new(&workspace);
        let browse_path = if relative_path.is_empty() {
            base.to_path_buf()
        } else {
            base.join(relative_path_obj)
        };

        // Security: reject direct traversal outside the workspace root, but allow
        // symlinked directories mounted inside the workspace (e.g. native skill
        // dirs that point at the builtin skills corpus under data-dir).
        let canonical_base = base
            .canonicalize()
            .map_err(|e| ConversationError::internal(format!("Failed to resolve workspace path: {e}")))?;
        let canonical_browse = browse_path
            .canonicalize()
            .map_err(|_| ConversationError::not_found_reason("Directory not found"))?;
        if !browse_path.starts_with(base) && !canonical_browse.starts_with(&canonical_base) {
            return Err(ConversationError::BadRequest {
                reason: "Path traversal outside workspace is not allowed".into(),
            });
        }

        // Check depth limit
        let depth = relative_path_obj.components().count();
        if depth > MAX_DIR_DEPTH {
            return Err(ConversationError::BadRequest {
                reason: format!("Directory depth exceeds maximum of {MAX_DIR_DEPTH}"),
            });
        }

        let mut entries = Vec::new();
        let mut dir_reader = tokio::fs::read_dir(&canonical_browse)
            .await
            .map_err(|e| ConversationError::internal(format!("Failed to read directory: {e}")))?;

        while let Ok(Some(entry)) = dir_reader.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();

            // Apply search filter if provided
            if let Some(ref search) = query.search
                && !search.is_empty()
                && !name.to_lowercase().contains(&search.to_lowercase())
            {
                continue;
            }

            let entry_path = entry.path();
            let metadata = tokio::fs::metadata(&entry_path)
                .await
                .map_err(|e| ConversationError::internal(format!("Failed to read entry metadata: {e}")))?;

            let entry_type = if metadata.is_dir() { "directory" } else { "file" };

            entries.push(WorkspaceEntry {
                name,
                entry_type: entry_type.into(),
            });
        }

        // Sort: directories first, then alphabetically
        entries.sort_by(|a, b| {
            let type_cmp = a.entry_type.cmp(&b.entry_type);
            if type_cmp == std::cmp::Ordering::Equal {
                a.name.to_lowercase().cmp(&b.name.to_lowercase())
            } else {
                type_cmp
            }
        });

        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use aionui_ai_agent::session_agent::{
        DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT, SessionAgentTask, SessionAnchorOrigin,
    };
    use aionui_ai_agent::shared_kernel::{ConfigKey, ModelId};
    use aionui_ai_agent::task_manager::AgentFactory;
    use aionui_ai_agent::{AgentSessionKind, IWorkerTaskManager, WorkerTaskManagerImpl};
    use aionui_api_types::{AgentHandshake, SendMessageRequest, WebSocketMessage};
    use aionui_db::models::ConversationRow;
    use aionui_db::{
        CreateAcpSessionParams, Database, IAcpSessionRepository, IConversationRepository, SqliteAcpSessionRepository,
        SqliteAgentMetadataRepository, SqliteConversationRepository, init_database_memory,
    };
    use aionui_realtime::EventBroadcaster;
    use aionui_session::testing::FakeAgentIo;
    use aionui_session::{CodexSessionBackend, SessionBackend};
    use futures_util::FutureExt as _;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use super::*;
    use crate::skill_resolver::FixedSkillResolver;

    const USER: &str = "config-resume-user";
    const DEAD: &str = "01a220bb-dead";
    const MODEL: &str = "gpt-5.4";
    const RESUME_RPC: u64 = 70;
    const MODEL_RPC: u64 = 71;
    const LIMIT: Duration = Duration::from_secs(5);

    #[derive(Clone, Copy)]
    enum RejectionOrder {
        ResumeOnly,
        TurnFirst,
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<WebSocketMessage<Value>>>);

    impl EventBroadcaster for Recorder {
        fn broadcast(&self, event: WebSocketMessage<Value>) {
            self.0.lock().unwrap().push(event);
        }
    }

    struct Attempt {
        backend: Arc<CodexSessionBackend>,
        release: Box<dyn Fn() + Send + Sync>,
        stdin: Arc<tokio::sync::Mutex<Vec<u8>>>,
        seed: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        thread: String,
    }

    impl Attempt {
        async fn wait_for_frame(&self, method: &str, count: usize) -> Value {
            tokio::time::timeout(LIMIT, async {
                loop {
                    let bytes = self.stdin.lock().await;
                    let found = bytes
                        .split(|byte| *byte == b'\n')
                        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                        .filter(|frame| frame["method"] == method)
                        .nth(count - 1);
                    drop(bytes);
                    if let Some(frame) = found {
                        break frame;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing {method} frame {count}"))
        }

        async fn release_dead_resume(&self) {
            (self.release)();
            tokio::time::timeout(LIMIT, async {
                while !self.backend.has_positive_resume_failure_proof() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("reader must observe the dead resume response");
        }
    }

    struct Fixture {
        service: ConversationService,
        manager: Arc<dyn IWorkerTaskManager>,
        acp: Arc<dyn IAcpSessionRepository>,
        recorder: Arc<Recorder>,
        attempts: mpsc::UnboundedReceiver<Attempt>,
        id: String,
        db: Database,
        _workspace: tempfile::TempDir,
    }

    fn lines(frames: &[Value]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for frame in frames {
            serde_json::to_writer(&mut bytes, frame).unwrap();
            bytes.push(b'\n');
        }
        bytes
    }

    fn successful_turn(thread: &str, turn: &str, reply: &str) -> Vec<u8> {
        lines(&[
            json!({"jsonrpc":"2.0","method":"turn/started","params":{"threadId":thread,"turn":{"id":turn}}}),
            json!({
                "jsonrpc":"2.0","method":"item/agentMessage/delta",
                "params":{"threadId":thread,"turnId":turn,"itemId":turn,"delta":reply}
            }),
            json!({
                "jsonrpc":"2.0","method":"turn/completed",
                "params":{"threadId":thread,"turn":{"id":turn,"status":"completed"}}
            }),
        ])
    }

    impl Fixture {
        async fn new(order: RejectionOrder, fresh_thread: &'static str) -> Self {
            let db = init_database_memory().await.unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let id = ConversationService::mint_msg_id();
            sqlx::query(
                "INSERT INTO users (id, username, password_hash, created_at, updated_at) VALUES (?, ?, 'hash', 0, 0)",
            )
            .bind(USER)
            .bind(USER)
            .execute(db.pool())
            .await
            .unwrap();
            let conversations = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
            let acp: Arc<dyn IAcpSessionRepository> = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
            conversations
                .create(&ConversationRow {
                    id: id.clone(),
                    user_id: USER.into(),
                    name: "Codex resume test".into(),
                    r#type: "acp".into(),
                    extra: json!({
                        "backend": "codex",
                        "workspace": workspace.path(),
                        "custom_workspace": true,
                    })
                    .to_string(),
                    model: None,
                    status: Some("pending".into()),
                    source: None,
                    channel_chat_id: None,
                    pinned: false,
                    pinned_at: None,
                    created_at: aionui_common::now_ms(),
                    updated_at: aionui_common::now_ms(),
                    project_id: None,
                    folder_id: None,
                    name_source: None,
                })
                .await
                .unwrap();
            acp.create(&CreateAcpSessionParams {
                user_id: USER,
                conversation_id: &id,
                agent_source: "builtin",
                agent_id: "codex",
            })
            .await
            .unwrap();
            acp.update_session_id_for_user(USER, &id, DEAD).await.unwrap();
            acp.save_runtime_state_for_user(
                USER,
                &id,
                &SaveRuntimeStateParams {
                    current_model_id: Some(Some(MODEL)),
                    current_mode_id: Some(Some("read-only")),
                    config_selection: Some(("effort", "medium")),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

            let (attempt_tx, attempts) = mpsc::unbounded_channel();
            let factory_repo = acp.clone();
            let factory: AgentFactory = Arc::new(move |options| {
                let repo = factory_repo.clone();
                let attempt_tx = attempt_tx.clone();
                async move {
                    let context = options.context;
                    let AgentSessionKind::Acp(acp) = context.kind else {
                        panic!("expected ACP build options");
                    };
                    let seed = acp.session_id.clone();
                    let snapshot = acp.session_snapshot.as_ref().unwrap();
                    let model = snapshot
                        .current_model_id
                        .as_ref()
                        .map(ModelId::as_str)
                        .map(str::to_owned);
                    let effort = snapshot
                        .config_selections
                        .get(&ConfigKey::new("effort"))
                        .map(|value| value.as_str().to_owned());
                    let thread = seed.clone().unwrap_or_else(|| fresh_thread.to_owned());
                    let mut segments = if seed.as_deref() == Some(DEAD) {
                        let resume_error = lines(&[json!({
                            "jsonrpc": "2.0", "id": RESUME_RPC,
                            "error": {"code": -32603, "message": format!("no rollout found for thread id {DEAD}")}
                        })]);
                        match order {
                            RejectionOrder::ResumeOnly => vec![resume_error],
                            RejectionOrder::TurnFirst => vec![
                                lines(&[json!({
                                    "jsonrpc": "2.0", "id": 1,
                                    "error": {"code": -32600, "message": format!("thread not found: {DEAD}")}
                                })]),
                                resume_error,
                            ],
                        }
                    } else {
                        vec![
                            lines(&[
                                json!({
                                    "jsonrpc":"2.0","method":"thread/started",
                                    "params":{"thread":{"id":thread}}
                                }),
                                json!({
                                    "jsonrpc": "2.0", "id": MODEL_RPC,
                                    "result": {"data": [{
                                        "id": MODEL, "displayName": MODEL, "isDefault": true,
                                        "supportedReasoningEfforts": [
                                            {"reasoningEffort":"medium","description":"Medium"},
                                            {"reasoningEffort":"high","description":"High"}
                                        ]
                                    }]}
                                }),
                            ]),
                            successful_turn(&thread, "turn-1", "reply"),
                        ]
                    };
                    segments.push(Vec::new());
                    let io = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(segments);
                    let release = io.segment_releaser();
                    let stdin = io.captured_stdin();
                    let backend = Arc::new(
                        CodexSessionBackend::build_with_io(context.conversation.conversation_id.clone(), Box::new(io))
                            .await,
                    );
                    if seed.as_deref() == Some(DEAD) {
                        backend.seed_thread_binding_for_test(DEAD).await;
                        backend.register_pending_resume_for_test(RESUME_RPC).await;
                    } else {
                        backend.register_model_discovery_for_test(MODEL_RPC).await;
                        release();
                        tokio::time::timeout(LIMIT, async {
                            while backend.capabilities().available_models.is_empty() {
                                tokio::task::yield_now().await;
                            }
                        })
                        .await
                        .expect("fresh model catalog must arrive before configuration");
                    }
                    let task = SessionAgentTask::new_with_preload_and_origin(
                        AgentType::Acp,
                        context.conversation.conversation_id,
                        context.conversation.user_id,
                        context.workspace.path,
                        backend.clone(),
                        Some(repo),
                        &AgentHandshake::default(),
                        None,
                        None,
                        SessionAnchorOrigin::Captured {
                            ticket: acp.anchor_ticket.unwrap(),
                            resume_session_id: seed.clone(),
                            requires_first_turn: false,
                        },
                    );
                    assert!(
                        attempt_tx
                            .send(Attempt {
                                backend,
                                release: Box::new(release),
                                stdin,
                                seed,
                                model,
                                effort,
                                thread,
                            })
                            .is_ok()
                    );
                    Ok(AgentInstance::Session(task))
                }
                .boxed()
            });

            let manager: Arc<dyn IWorkerTaskManager> = Arc::new(WorkerTaskManagerImpl::new(factory));
            let recorder = Arc::new(Recorder::default());
            let service = ConversationService::new(
                workspace.path().to_path_buf(),
                recorder.clone(),
                Arc::new(FixedSkillResolver { names: Vec::new() }),
                manager.clone(),
                conversations,
                Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())),
                acp.clone(),
            );
            Self {
                service,
                manager,
                acp,
                recorder,
                attempts,
                id,
                db,
                _workspace: workspace,
            }
        }

        async fn next_attempt(&mut self) -> Attempt {
            tokio::time::timeout(LIMIT, self.attempts.recv())
                .await
                .expect("agent must be built")
                .expect("attempt recorder closed")
        }

        async fn send(&self, content: &str) {
            let req: SendMessageRequest = serde_json::from_value(json!({"content": content})).unwrap();
            self.service
                .send_message(USER, &self.id, req, &self.manager)
                .await
                .unwrap();
        }

        async fn finish(&self, attempt: &Attempt) {
            let frame = attempt.wait_for_frame("turn/start", 1).await;
            assert_eq!(frame["params"]["threadId"], attempt.thread);
            (attempt.release)();
            tokio::time::timeout(LIMIT, async {
                while self.service.runtime_state().is_claimed(&self.id) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("turn must release its runtime claim");
        }

        async fn update_effort(&self) -> SetConfigOptionResponse {
            self.service
                .set_config_option(
                    USER,
                    &self.id,
                    "reasoning_effort",
                    SetConfigOptionRequest { value: "high".into() },
                )
                .await
                .unwrap()
        }

        async fn fact_tip_count(&self) -> usize {
            let rows: Vec<String> =
                sqlx::query_scalar("SELECT content FROM messages WHERE conversation_id = ? AND type = 'tips'")
                    .bind(&self.id)
                    .fetch_all(self.db.pool())
                    .await
                    .unwrap();
            rows.iter()
                .map(|row| serde_json::from_str::<Value>(row).unwrap())
                .filter(|value| value["content"] == DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT)
                .count()
        }

        async fn assistant_count(&self) -> i64 {
            sqlx::query_scalar(
                "SELECT count(*) FROM messages WHERE conversation_id = ? AND type = 'text' AND position = 'left'",
            )
            .bind(&self.id)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn codex_turn_rejection_before_resume_rejection_replays_with_cleared_anchor() {
        let mut fixture = Fixture::new(RejectionOrder::TurnFirst, "th-fresh-2").await;
        fixture.send("ping").await;
        let first = fixture.next_attempt().await;
        assert_eq!(first.seed.as_deref(), Some(DEAD));
        first.wait_for_frame("turn/start", 1).await;
        (first.release)();
        tokio::time::timeout(LIMIT, async {
            while first.backend.has_active_turn().await {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader must process the turn rejection first");
        assert!(!first.backend.has_positive_resume_failure_proof());
        first.release_dead_resume().await;

        let fresh = fixture.next_attempt().await;
        assert_eq!(fresh.seed, None);
        fixture.finish(&fresh).await;
        assert_eq!(fixture.assistant_count().await, 1);
        assert!(fixture.attempts.try_recv().is_err());
        fixture.manager.kill_and_wait(&fixture.id, None).await;
    }

    #[tokio::test]
    async fn codex_idle_warmup_dead_anchor_recovers_config_and_inherits_runtime_choices() {
        let mut fixture = Fixture::new(RejectionOrder::ResumeOnly, "th-fresh-1").await;
        fixture
            .service
            .warmup(USER, &fixture.id, &fixture.manager)
            .await
            .unwrap();
        let poisoned = fixture.next_attempt().await;
        poisoned.release_dead_resume().await;

        let response = fixture.update_effort().await;
        assert_eq!(response.confirmation, ConfigOptionConfirmation::Observed);
        let fresh = fixture.next_attempt().await;
        assert_eq!(fresh.seed, None);
        assert_eq!(fresh.model.as_deref(), Some(MODEL));
        assert_eq!(fresh.effort.as_deref(), Some("high"));
        let effort = fresh.wait_for_frame("thread/settings/update", 1).await;
        assert_eq!(effort["params"], json!({"threadId": "th-fresh-1", "effort": "high"}));

        let row = fixture.acp.get_for_user(USER, &fixture.id).await.unwrap().unwrap();
        assert!(matches!(row.session_id.as_deref(), None | Some("th-fresh-1")));
        let state = PersistedSessionState::decode(&row.session_config).unwrap();
        assert_eq!(state.current_model_id.as_deref(), Some(MODEL));
        assert_eq!(state.current_mode_id.as_deref(), Some("read-only"));
        assert_eq!(fixture.fact_tip_count().await, 1);
        let broadcasts = fixture
            .recorder
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|ev| {
                ev.name == "message.stream" && ev.data["data"]["content"] == DEAD_RESUME_ANCHOR_CLEARED_TIP_CONTENT
            })
            .count();
        assert_eq!(broadcasts, 1);

        fixture.send("ping").await;
        fixture.finish(&fresh).await;
        assert_eq!(fixture.assistant_count().await, 1);
        fixture.manager.kill_and_wait(&fixture.id, None).await;
    }

    #[tokio::test]
    async fn codex_dead_anchor_replays_once_and_reconnects_for_next_message() {
        let mut fixture = Fixture::new(RejectionOrder::ResumeOnly, "th-fresh-2").await;
        fixture
            .service
            .warmup(USER, &fixture.id, &fixture.manager)
            .await
            .unwrap();
        let poisoned = fixture.next_attempt().await;
        poisoned.release_dead_resume().await;
        fixture.send("ping").await;
        let fresh = fixture.next_attempt().await;
        assert_eq!(fresh.seed, None);
        fixture.finish(&fresh).await;
        assert_eq!(fixture.fact_tip_count().await, 1);
        assert_eq!(fixture.assistant_count().await, 1);
        assert!(fixture.attempts.try_recv().is_err());

        fixture.manager.kill_and_wait(&fixture.id, None).await;
        fixture
            .service
            .warmup(USER, &fixture.id, &fixture.manager)
            .await
            .unwrap();
        let reconnected = fixture.next_attempt().await;
        assert_eq!(reconnected.seed.as_deref(), Some("th-fresh-2"));
        assert_eq!(
            fixture.update_effort().await.confirmation,
            ConfigOptionConfirmation::Observed
        );
        let effort = reconnected.wait_for_frame("thread/settings/update", 1).await;
        assert_eq!(effort["params"]["effort"], "high");
        fixture.send("pong").await;
        fixture.finish(&reconnected).await;
        assert_eq!(fixture.fact_tip_count().await, 1);
        assert_eq!(fixture.assistant_count().await, 2);
        fixture.manager.kill_and_wait(&fixture.id, None).await;
    }
}
