use aionui_ai_agent::{AntigravityTransport, archive_aionrs_session_for_reset};
use aionui_api_types::{AcpBuildExtra, ContextResetDiagnostic, TeamSessionBinding};
use aionui_common::{AgentType, generate_id, now_ms};
use aionui_db::models::{AcpSessionRow, ConversationAssistantSnapshotRow, ConversationRow};
use aionui_db::{
    AcpAnchorControl, AcpAnchorTicket, AcpAnchorWrite, AcpResetConfigSeed, ConversationRowUpdate,
    SaveRuntimeStateParams, invalidate_acp_attach_attempt, lock_acp_session_anchor,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ConversationService;
use crate::ConversationError;
use crate::session_context::apply_team_seed_to_acp_config;

pub(crate) const AIONRS_CONTEXT_RESET_EXTRA_KEY: &str = "aionrs_context_reset";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct AionrsContextResetMeta {
    anchor_control: AcpAnchorControl,
    boot_generation: u64,
    state_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive_dir: Option<String>,
}

fn decode_aionrs_context_reset_meta(extra: &Value) -> Result<AionrsContextResetMeta, ConversationError> {
    match extra.get(AIONRS_CONTEXT_RESET_EXTRA_KEY) {
        None | Some(Value::Null) => Ok(AionrsContextResetMeta::default()),
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|error| ConversationError::internal(format!("Invalid aionrs context reset metadata: {error}"))),
    }
}

pub(crate) fn aionrs_anchor_ticket_from_extra(extra: &Value) -> Option<AcpAnchorTicket> {
    let raw = extra.get(AIONRS_CONTEXT_RESET_EXTRA_KEY)?;
    if raw.is_null() {
        return None;
    }
    let meta: AionrsContextResetMeta = serde_json::from_value(raw.clone()).ok()?;
    Some(meta.anchor_control.ticket(meta.bound_session_id))
}

fn is_aionrs_conversation(conversation: &ConversationRow) -> bool {
    conversation.r#type == AgentType::Aionrs.serde_name()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpContextResetSupport {
    Supported {
        session_id: Option<String>,
        control: AcpAnchorControl,
    },
    UnsupportedAgentType,
    MissingAcpSessionRow,
}

impl AcpContextResetSupport {
    pub fn diagnostic(&self) -> Option<ContextResetDiagnostic> {
        match self {
            Self::Supported { .. } => None,
            Self::UnsupportedAgentType => Some(ContextResetDiagnostic::UnsupportedAgentType),
            Self::MissingAcpSessionRow => Some(ContextResetDiagnostic::MissingAcpSessionRow),
        }
    }
}

pub struct AcpAnchorResetRequest<'a> {
    pub request_id: &'a str,
    /// The conversation row identifies the target within this reset scope.
    pub scope: &'a str,
    pub idempotency_key: Option<&'a str>,
    pub expected: &'a AcpAnchorTicket,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpAnchorResetOutcome {
    Cleared(AcpAnchorTicket),
    AlreadyClearedReattach(AcpAnchorTicket),
    AlreadyBound {
        new_backend_session_id: String,
        ticket: AcpAnchorTicket,
    },
}

impl ConversationService {
    /// Keep direct conversation turns (including cron) out of the gap between
    /// checking an idle team and committing its leader's anchor.
    pub fn reserve_idle_conversation<'a>(
        &'a self,
        id: &'a str,
        request: &str,
    ) -> Result<Box<dyn Send + Sync + 'a>, ConversationError> {
        self.runtime_state.check_context_send(id)?;
        let guard =
            self.runtime_state
                .begin_context_reset(id, crate::runtime_state::ContextOperation::Reset, request)?;
        Ok(Box::new(guard))
    }

    /// Inspect the current team reset inputs before the old runtime is stopped.
    pub async fn prepare_team_context_reset(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<(Option<AntigravityTransport>, String, u64), ConversationError> {
        self.initialize_context_state().await?;
        let _lock = lock_acp_session_anchor(id).await;
        let conversation = self.owned_reset_conversation(user_id, id).await?;
        self.team_rules_locked(&conversation, true, false).await?;
        let conversation = self.owned_reset_conversation(user_id, id).await?;
        if is_aionrs_conversation(&conversation) {
            let extra: Value = serde_json::from_str(&conversation.extra)
                .map_err(|_| ConversationError::bad_request("Invalid AionRS build options"))?;
            let _ = decode_aionrs_context_reset_meta(&extra)?;
            let rules = self.context_rules_fingerprint(&conversation).await?;
            return Ok((None, rules, self.runtime_state.boot_generation()));
        }
        let row = self.reset_session_row(user_id, id).await?;
        let transport = if crate::service_ops::is_antigravity_conversation_row(&conversation) {
            Some(self.resolve_reset_antigravity_transport(&conversation, &row).await?)
        } else {
            None
        };
        self.reset_seed_and_check_transport(&conversation, &row, transport)
            .await?;
        let rules = self.context_rules_fingerprint(&conversation).await?;
        Ok((transport, rules, self.runtime_state.boot_generation()))
    }

    pub async fn verify_team_context_reset_rules(
        &self,
        user_id: &str,
        id: &str,
        expected_rules: &str,
    ) -> Result<(), ConversationError> {
        let row = self.owned_reset_conversation(user_id, id).await?;
        if self.context_rules_fingerprint(&row).await? != expected_rules {
            return Err(ContextResetDiagnostic::GuardFailedRulesChanged.into());
        }
        Ok(())
    }

    /// Commit a team reset with the same guarded anchor write as single-chat
    /// reset. The marker records binding and the boot watermark. Team queue and
    /// handoff ownership are tied to the live team session.
    pub async fn commit_team_context_reset(
        &self,
        user_id: &str,
        id: &str,
        request: AcpAnchorResetRequest<'_>,
        transport: Option<AntigravityTransport>,
        rules_sha256: &str,
        idle: Option<&aionui_db::LeaderIdleCommit>,
    ) -> Result<AcpAnchorTicket, ConversationError> {
        let _commit = lock_acp_session_anchor(id).await;
        let conversation = self.owned_reset_conversation(user_id, id).await?;
        if is_aionrs_conversation(&conversation) {
            return self
                .commit_aionrs_team_context_reset_locked(user_id, &conversation, request, rules_sha256)
                .await;
        }
        let row = self.reset_session_row(user_id, id).await?;
        let control = AcpAnchorControl::decode(&row.session_config)?;
        if control.ticket(row.session_id.clone()) != *request.expected {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }
        if self
            .context_rules_fingerprint(&conversation)
            .await
            .map_err(|_| ContextResetDiagnostic::GuardFailedRulesChanged)?
            != rules_sha256
        {
            return Err(ContextResetDiagnostic::GuardFailedRulesChanged.into());
        }
        let seed = self
            .reset_seed_and_check_transport(&conversation, &row, transport)
            .await?;
        let receipt_marker = serde_json::json!({
            "request_id": request.request_id,
            "boot_generation": self.runtime_state.boot_generation(),
            "state_version": 1,
            "backend_session_id": null,
            "previous_backend_session_id": row.session_id,
            "handoff_state": "none",
            "handoff_path": null,
            "failure_reason": null
        });
        let ticket = match self
            .begin_acp_anchor_reset_locked(user_id, id, request, transport, Some((&receipt_marker, &seed)), idle)
            .await?
        {
            AcpAnchorResetOutcome::Cleared(ticket)
            | AcpAnchorResetOutcome::AlreadyClearedReattach(ticket)
            | AcpAnchorResetOutcome::AlreadyBound { ticket, .. } => ticket,
        };
        self.clear_conversation_last_token_usage_locked(user_id, &conversation)
            .await?;
        Ok(ticket)
    }

    pub(super) async fn clear_conversation_last_token_usage_locked(
        &self,
        user_id: &str,
        conversation: &ConversationRow,
    ) -> Result<(), ConversationError> {
        let Ok(mut extra) = serde_json::from_str::<Value>(&conversation.extra) else {
            return Ok(());
        };
        let Some(obj) = extra.as_object_mut() else {
            return Ok(());
        };
        let removed_last = obj.remove("last_token_usage").is_some();
        let removed_limit = obj.remove("last_context_limit").is_some();
        let removed_aionrs = obj.remove("aionrs_context_usage").is_some();
        if !removed_last && !removed_limit && !removed_aionrs {
            return Ok(());
        }
        let serialized = serde_json::to_string(&extra)
            .map_err(|e| ConversationError::internal(format!("Failed to serialize cleared extra: {e}")))?;
        self.conversation_repo()
            .update(
                user_id,
                &conversation.id,
                &ConversationRowUpdate {
                    extra: Some(serialized),
                    updated_at: Some(now_ms()),
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    pub(super) fn broadcast_context_usage_reset(&self, user_id: &str, conversation_id: &str) {
        let payload = serde_json::json!({
            "conversation_id": conversation_id,
            "user_id": user_id,
            "msg_id": "",
            "turn_id": "",
            "type": "acp_context_usage",
            "data": {
                "used": 0,
                "size": Value::Null,
                "reset": true,
            },
            "hidden": false,
        });
        self.broadcaster
            .broadcast(aionui_api_types::WebSocketMessage::new("message.stream", payload));
    }

    async fn commit_aionrs_team_context_reset_locked(
        &self,
        user_id: &str,
        conversation: &ConversationRow,
        request: AcpAnchorResetRequest<'_>,
        rules_sha256: &str,
    ) -> Result<AcpAnchorTicket, ConversationError> {
        let mut extra: Value = serde_json::from_str(&conversation.extra)
            .map_err(|_| ConversationError::bad_request("Invalid AionRS build options"))?;
        let Some(obj) = extra.as_object_mut() else {
            return Err(ConversationError::bad_request("Invalid AionRS build options"));
        };
        let mut meta = decode_aionrs_context_reset_meta(&Value::Object(obj.clone()))?;
        let stored = meta.anchor_control.ticket(meta.bound_session_id.clone());

        if self
            .context_rules_fingerprint(conversation)
            .await
            .map_err(|_| ContextResetDiagnostic::GuardFailedRulesChanged)?
            != rules_sha256
        {
            return Err(ContextResetDiagnostic::GuardFailedRulesChanged.into());
        }

        let same_request = meta.anchor_control.active_reset_request_id.as_deref() == Some(request.request_id)
            && meta.anchor_control.idempotency_scope.as_deref() == Some(request.scope);
        let same_key = request.idempotency_key.is_some()
            && meta.anchor_control.idempotency_key.as_deref() == request.idempotency_key
            && meta.anchor_control.idempotency_scope.as_deref() == Some(request.scope);

        if same_request || same_key {
            if meta.bound_session_id.is_some() {
                return Ok(stored);
            }
            if &stored != request.expected {
                return Err(ContextResetDiagnostic::AnchorCasConflict.into());
            }
            meta.anchor_control.active_attach_attempt = next_counter(meta.anchor_control.active_attach_attempt)?;
            obj.insert(
                AIONRS_CONTEXT_RESET_EXTRA_KEY.to_owned(),
                serde_json::to_value(&meta).map_err(|e| {
                    ConversationError::internal(format!("Failed to encode aionrs context reset metadata: {e}"))
                })?,
            );
            self.persist_conversation_extra_locked(user_id, &conversation.id, &extra)
                .await?;
            invalidate_acp_attach_attempt(&conversation.id, &stored);
            return Ok(meta.anchor_control.ticket(None));
        }

        if &stored != request.expected {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }

        let data_dir = self.data_dir.as_deref().unwrap_or(&self.workspace_root);
        let workspace = obj.get("workspace").and_then(Value::as_str).unwrap_or("");
        let archived_dir = archive_aionrs_session_for_reset(data_dir, workspace, &conversation.id, request.request_id)
            .map_err(ConversationError::from)?;

        obj.remove("fork");
        obj.remove("last_token_usage");
        obj.remove("last_context_limit");
        obj.remove("aionrs_context_usage");

        let boot_generation = self.runtime_state.boot_generation();
        let state_version = if meta.boot_generation == boot_generation {
            meta.state_version.saturating_add(1).max(1)
        } else {
            1
        };
        let next_control = AcpAnchorControl {
            anchor_epoch: next_counter(request.expected.anchor_epoch)?,
            active_reset_request_id: Some(request.request_id.to_owned()),
            active_attach_attempt: 1,
            idempotency_key: request.idempotency_key.map(str::to_owned),
            idempotency_scope: Some(request.scope.to_owned()),
        };
        let updated_meta = AionrsContextResetMeta {
            anchor_control: next_control.clone(),
            boot_generation,
            state_version,
            bound_session_id: None,
            archive_dir: archived_dir.map(|path| path.to_string_lossy().into_owned()),
        };
        obj.insert(
            AIONRS_CONTEXT_RESET_EXTRA_KEY.to_owned(),
            serde_json::to_value(&updated_meta).map_err(|e| {
                ConversationError::internal(format!("Failed to encode aionrs context reset metadata: {e}"))
            })?,
        );
        self.persist_conversation_extra_locked(user_id, &conversation.id, &extra)
            .await?;
        invalidate_acp_attach_attempt(&conversation.id, request.expected);
        Ok(next_control.ticket(None))
    }

    pub(super) async fn bind_aionrs_context_reset_if_pending(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected_anchor: Option<&AcpAnchorTicket>,
    ) -> Result<(), ConversationError> {
        let _commit = lock_acp_session_anchor(conversation_id).await;
        let Some(conversation) = self.conversation_repo().get(user_id, conversation_id).await? else {
            return Ok(());
        };
        if !is_aionrs_conversation(&conversation) {
            return Ok(());
        }
        let Ok(mut extra) = serde_json::from_str::<Value>(&conversation.extra) else {
            return Ok(());
        };
        if extra.get(AIONRS_CONTEXT_RESET_EXTRA_KEY).is_none_or(Value::is_null) {
            return Ok(());
        }
        let mut meta = decode_aionrs_context_reset_meta(&extra)?;
        if meta.bound_session_id.is_some() || meta.anchor_control.active_reset_request_id.is_none() {
            return Ok(());
        }
        let current_ticket = meta.anchor_control.ticket(None);
        if let Some(expected) = expected_anchor
            && !current_ticket.same_attempt(expected)
        {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }
        meta.bound_session_id = Some(format!(
            "aionrs:{conversation_id}:e{}",
            meta.anchor_control.anchor_epoch
        ));
        meta.state_version = meta.state_version.saturating_add(1).max(1);
        if let Some(obj) = extra.as_object_mut() {
            obj.insert(
                AIONRS_CONTEXT_RESET_EXTRA_KEY.to_owned(),
                serde_json::to_value(&meta).map_err(|e| {
                    ConversationError::internal(format!("Failed to encode aionrs context reset metadata: {e}"))
                })?,
            );
            self.persist_conversation_extra_locked(user_id, conversation_id, &extra)
                .await?;
        }
        Ok(())
    }

    async fn persist_conversation_extra_locked(
        &self,
        user_id: &str,
        conversation_id: &str,
        extra: &Value,
    ) -> Result<(), ConversationError> {
        let serialized = serde_json::to_string(extra)
            .map_err(|e| ConversationError::internal(format!("Failed to serialize conversation extra: {e}")))?;
        self.conversation_repo()
            .update(
                user_id,
                conversation_id,
                &ConversationRowUpdate {
                    extra: Some(serialized),
                    updated_at: Some(now_ms()),
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    /// Team-scoped reset support check: supports ACP/Antigravity (requiring an
    /// `acp_session` row) AND team AionRS teammates (backed by
    /// `conversations.extra.aionrs_context_reset`, never creating `acp_session`
    /// rows). Single-chat reset continues to use `inspect_acp_context_reset_support`.
    pub async fn inspect_team_context_reset_support(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<AcpContextResetSupport, ConversationError> {
        let conversation = self.owned_reset_conversation(user_id, conversation_id).await?;
        if is_aionrs_conversation(&conversation) {
            let extra: Value = serde_json::from_str(&conversation.extra)
                .map_err(|_| ConversationError::bad_request("Invalid AionRS build options"))?;
            let meta = decode_aionrs_context_reset_meta(&extra)?;
            return Ok(AcpContextResetSupport::Supported {
                session_id: meta.bound_session_id,
                control: meta.anchor_control,
            });
        }
        self.inspect_acp_context_reset_support(user_id, conversation_id).await
    }

    pub async fn supports_acp_context_reset(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<bool, ConversationError> {
        Ok(matches!(
            self.inspect_acp_context_reset_support(user_id, conversation_id).await?,
            AcpContextResetSupport::Supported { .. }
        ))
    }

    pub async fn inspect_acp_context_reset_support(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<AcpContextResetSupport, ConversationError> {
        let conversation = self.owned_reset_conversation(user_id, conversation_id).await?;
        if !supports_reset_type(&conversation) {
            return Ok(AcpContextResetSupport::UnsupportedAgentType);
        }
        let Some(row) = self.acp_session_repo().get_for_user(user_id, conversation_id).await? else {
            return Ok(AcpContextResetSupport::MissingAcpSessionRow);
        };
        let control = AcpAnchorControl::decode(&row.session_config)?;
        Ok(AcpContextResetSupport::Supported {
            session_id: row.session_id,
            control,
        })
    }

    pub(crate) async fn save_acp_runtime_choice(
        &self,
        user_id: &str,
        conversation_id: &str,
        option: &str,
        value: &str,
        expected: Option<&AcpAnchorTicket>,
    ) -> Result<(), ConversationError> {
        let conversation = self.owned_reset_conversation(user_id, conversation_id).await?;
        if !supports_reset_type(&conversation) {
            if expected.is_some() {
                return Err(ContextResetDiagnostic::AnchorCasConflict.into());
            }
            return Ok(());
        }
        let ticket = match self.acp_anchor_write_ticket(user_id, conversation_id, expected).await {
            Ok(ticket) => ticket,
            Err(ConversationError::ContextReset(ContextResetDiagnostic::MissingAcpSessionRow))
                if expected.is_none() =>
            {
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        let update = AcpAnchorWrite::SaveRuntime(SaveRuntimeStateParams {
            current_model_id: (option == "model").then_some(Some(value)),
            current_mode_id: (option == "mode").then_some(Some(value)),
            config_selection: Some((option, value)),
            ..Default::default()
        });
        if !self
            .acp_session_repo()
            .compare_and_swap_anchor_for_user(user_id, conversation_id, &ticket, update)
            .await?
        {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }
        Ok(())
    }

    /// Called with the commit barrier held. Allow a bind within the same
    /// attempt to advance the previous session ID used in the final CAS.
    pub(crate) async fn acp_anchor_write_ticket(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected: Option<&AcpAnchorTicket>,
    ) -> Result<AcpAnchorTicket, ConversationError> {
        let Some(row) = self.acp_session_repo().get_for_user(user_id, conversation_id).await? else {
            return Err(if expected.is_some() {
                ContextResetDiagnostic::AnchorCasConflict
            } else {
                ContextResetDiagnostic::MissingAcpSessionRow
            }
            .into());
        };
        let current = AcpAnchorControl::decode(&row.session_config)?.ticket(row.session_id);
        if expected.is_some_and(|expected| expected != &current) {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }
        Ok(current)
    }

    /// Existing team reset entry point. Clear only the backend resume anchor.
    pub async fn clear_acp_context_anchor(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<bool, ConversationError> {
        let expected = match self.inspect_acp_context_reset_support(user_id, conversation_id).await? {
            AcpContextResetSupport::Supported { session_id, control } => control.ticket(session_id),
            rejected => {
                return Err(rejected
                    .diagnostic()
                    .expect("rejected capability has a diagnostic")
                    .into());
            }
        };
        let request_id = generate_id();
        self.begin_acp_anchor_reset(
            user_id,
            conversation_id,
            AcpAnchorResetRequest {
                request_id: &request_id,
                scope: "team",
                idempotency_key: None,
                expected: &expected,
            },
        )
        .await?;
        Ok(true)
    }

    /// Call after the reset owner has stopped or excluded the old runtime.
    /// The ticket returned for reattachment identifies this exact attempt.
    pub async fn begin_acp_anchor_reset(
        &self,
        user_id: &str,
        conversation_id: &str,
        request: AcpAnchorResetRequest<'_>,
    ) -> Result<AcpAnchorResetOutcome, ConversationError> {
        self.begin_acp_anchor_reset_with_transport(user_id, conversation_id, request, None)
            .await
    }

    pub(crate) async fn begin_acp_anchor_reset_with_transport(
        &self,
        user_id: &str,
        conversation_id: &str,
        request: AcpAnchorResetRequest<'_>,
        transport: Option<AntigravityTransport>,
    ) -> Result<AcpAnchorResetOutcome, ConversationError> {
        let _commit = lock_acp_session_anchor(conversation_id).await;
        self.begin_acp_anchor_reset_locked(user_id, conversation_id, request, transport, None, None)
            .await
    }

    pub(super) async fn begin_acp_anchor_reset_locked(
        &self,
        user_id: &str,
        conversation_id: &str,
        request: AcpAnchorResetRequest<'_>,
        transport: Option<AntigravityTransport>,
        context: Option<(&serde_json::Value, &AcpResetConfigSeed)>,
        idle: Option<&aionui_db::LeaderIdleCommit>,
    ) -> Result<AcpAnchorResetOutcome, ConversationError> {
        let conversation = self.owned_reset_conversation(user_id, conversation_id).await?;
        if !supports_reset_type(&conversation) {
            return Err(ContextResetDiagnostic::UnsupportedAgentType.into());
        }
        let row = self.reset_session_row(user_id, conversation_id).await?;
        let mut active = AcpAnchorControl::decode(&row.session_config)?;
        let stored = active.ticket(row.session_id.clone());
        let same_request = active.active_reset_request_id.as_deref() == Some(request.request_id)
            && (context.is_none() || active.idempotency_scope.as_deref() == Some(request.scope));
        let same_key = request.idempotency_key.is_some()
            && active.idempotency_key.as_deref() == request.idempotency_key
            && active.idempotency_scope.as_deref() == Some(request.scope);

        if same_request || same_key {
            if let Some(new_backend_session_id) = &row.session_id {
                return Ok(AcpAnchorResetOutcome::AlreadyBound {
                    new_backend_session_id: new_backend_session_id.clone(),
                    ticket: stored,
                });
            }
            if context.is_none() {
                self.reset_seed_and_check_transport(&conversation, &row, transport)
                    .await?;
            }
            active.active_attach_attempt = next_counter(active.active_attach_attempt)?;
            self.commit_reset_anchor(
                user_id,
                conversation_id,
                &stored,
                AcpAnchorWrite::AdvanceAttempt(&active),
            )
            .await?;
            return Ok(AcpAnchorResetOutcome::AlreadyClearedReattach(active.ticket(None)));
        }

        active = AcpAnchorControl {
            anchor_epoch: next_counter(request.expected.anchor_epoch)?,
            active_reset_request_id: Some(request.request_id.to_owned()),
            active_attach_attempt: 1,
            idempotency_key: request.idempotency_key.map(str::to_owned),
            idempotency_scope: (context.is_some() || request.idempotency_key.is_some())
                .then(|| request.scope.to_owned()),
        };
        if &stored != request.expected {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }
        let reset_seed;
        let write = match context {
            Some((receipt, seed)) => AcpAnchorWrite::ClearForContextReset {
                idle,
                control: &active,
                seed,
                receipt,
            },
            None => {
                reset_seed = self
                    .reset_seed_and_check_transport(&conversation, &row, transport)
                    .await?;
                AcpAnchorWrite::ClearForReset {
                    control: &active,
                    seed: &reset_seed,
                }
            }
        };
        self.commit_reset_anchor(user_id, conversation_id, request.expected, write)
            .await?;
        Ok(AcpAnchorResetOutcome::Cleared(active.ticket(None)))
    }

    pub(super) async fn reset_seed_and_check_transport(
        &self,
        conversation: &ConversationRow,
        row: &AcpSessionRow,
        resolved_transport: Option<AntigravityTransport>,
    ) -> Result<AcpResetConfigSeed, ConversationError> {
        let snapshot = self
            .conversation_repo()
            .get_assistant_snapshot(&conversation.user_id, &conversation.id)
            .await?;
        let seed = reset_config_seed(conversation, snapshot.as_ref())?;
        if crate::service_ops::is_antigravity_conversation_row(conversation) {
            let runtime = aionui_db::PersistedSessionState::decode(&row.session_config)?;
            let choices: std::collections::HashMap<String, String> = match runtime.config_selections_json.as_deref() {
                None | Some("null") => Default::default(),
                Some(raw) => serde_json::from_str(raw)
                    .map_err(|error| ConversationError::internal(format!("Invalid ACP runtime selections: {error}")))?,
            };
            if aionui_ai_agent::session_agent::has_legacy_unsupported_config(
                choices
                    .iter()
                    .chain(&seed.config_selections)
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            ) {
                let transport = match resolved_transport {
                    Some(transport) => transport,
                    None => self.resolve_reset_antigravity_transport(conversation, row).await?,
                };
                if transport == AntigravityTransport::DirectCli {
                    return Err(ContextResetDiagnostic::LegacyFallbackUnsupportedConfig.into());
                }
            }
        }
        Ok(seed)
    }

    pub(super) async fn resolve_reset_antigravity_transport(
        &self,
        conversation: &ConversationRow,
        row: &AcpSessionRow,
    ) -> Result<AntigravityTransport, ConversationError> {
        let Some(spawner) = self.session_spawner.as_ref() else {
            return Ok(aionui_ai_agent::current_antigravity_transport_sync());
        };
        let config: AcpBuildExtra = serde_json::from_str(&conversation.extra)
            .map_err(|_| ConversationError::bad_request("Invalid ACP build options"))?;
        let agent_id = config
            .agent_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .unwrap_or(&row.agent_id);
        let rows = self
            .agent_metadata_repo
            .list_all_for_user(&conversation.user_id)
            .await?;
        let program = aionui_ai_agent::resolve_antigravity_cli_program_from_rows(&rows, Some(agent_id));
        let (transport, _) =
            aionui_ai_agent::resolve_antigravity_transport(spawner, program.as_deref(), &conversation.id).await;
        Ok(transport)
    }

    /// Revoke a timed-out or cancelled in-flight bind. An already committed
    /// binding wins and returns a conflict to the cancelling caller.
    pub async fn revoke_acp_anchor_attempt(
        &self,
        user_id: &str,
        conversation_id: &str,
        ticket: &AcpAnchorTicket,
    ) -> Result<(), ConversationError> {
        let _commit = lock_acp_session_anchor(conversation_id).await;
        let conversation = self.owned_reset_conversation(user_id, conversation_id).await?;
        if is_aionrs_conversation(&conversation) {
            if ticket.request_id.is_none() || ticket.expected_prev_session_id.is_some() {
                return Err(ContextResetDiagnostic::AnchorCasConflict.into());
            }
            let mut extra: Value = serde_json::from_str(&conversation.extra)
                .map_err(|_| ConversationError::bad_request("Invalid AionRS build options"))?;
            let mut meta = decode_aionrs_context_reset_meta(&extra)?;
            let current = meta.anchor_control.ticket(meta.bound_session_id.clone());
            if &current != ticket {
                return Err(ContextResetDiagnostic::AnchorCasConflict.into());
            }
            meta.anchor_control.active_attach_attempt = next_counter(meta.anchor_control.active_attach_attempt)?;
            if let Some(obj) = extra.as_object_mut() {
                obj.insert(
                    AIONRS_CONTEXT_RESET_EXTRA_KEY.to_owned(),
                    serde_json::to_value(&meta).map_err(|e| {
                        ConversationError::internal(format!("Failed to encode aionrs context reset metadata: {e}"))
                    })?,
                );
                self.persist_conversation_extra_locked(user_id, conversation_id, &extra)
                    .await?;
            }
            invalidate_acp_attach_attempt(conversation_id, ticket);
            return Ok(());
        }
        let row = self.reset_session_row(user_id, conversation_id).await?;
        let mut active = AcpAnchorControl::decode(&row.session_config)?;
        if ticket.request_id.is_none() || ticket.expected_prev_session_id.is_some() {
            return Err(ContextResetDiagnostic::AnchorCasConflict.into());
        }
        active.active_attach_attempt = next_counter(active.active_attach_attempt)?;
        self.commit_reset_anchor(
            user_id,
            conversation_id,
            ticket,
            AcpAnchorWrite::AdvanceAttempt(&active),
        )
        .await
    }

    pub(super) async fn owned_reset_conversation(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<ConversationRow, ConversationError> {
        self.conversation_repo()
            .get(user_id, id)
            .await?
            .ok_or_else(|| ConversationError::NotFound { id: id.to_owned() })
    }

    pub(super) async fn reset_session_row(&self, user_id: &str, id: &str) -> Result<AcpSessionRow, ConversationError> {
        self.acp_session_repo()
            .get_for_user(user_id, id)
            .await?
            .ok_or_else(|| ContextResetDiagnostic::MissingAcpSessionRow.into())
    }

    async fn commit_reset_anchor(
        &self,
        user_id: &str,
        conversation_id: &str,
        ticket: &AcpAnchorTicket,
        write: AcpAnchorWrite<'_>,
    ) -> Result<(), ConversationError> {
        if self
            .acp_session_repo()
            .compare_and_swap_anchor_for_user(user_id, conversation_id, ticket, write)
            .await?
        {
            invalidate_acp_attach_attempt(conversation_id, ticket);
            return Ok(());
        }
        tracing::warn!(
            conversation_id,
            anchor_epoch = ticket.anchor_epoch,
            attach_attempt = ticket.attach_attempt,
            code = ContextResetDiagnostic::AnchorCasConflict.as_str(),
            "ACP context reset commit rejected"
        );
        Err(ContextResetDiagnostic::AnchorCasConflict.into())
    }
}

fn supports_reset_type(conversation: &ConversationRow) -> bool {
    conversation.r#type == AgentType::Acp.serde_name() || conversation.r#type == AgentType::Antigravity.serde_name()
}

fn next_counter(value: u64) -> Result<u64, ConversationError> {
    value
        .checked_add(1)
        .filter(|value| i64::try_from(*value).is_ok())
        .ok_or_else(|| ConversationError::internal("ACP reset counter exhausted"))
}

fn reset_config_seed(
    conversation: &ConversationRow,
    snapshot: Option<&ConversationAssistantSnapshotRow>,
) -> Result<AcpResetConfigSeed, ConversationError> {
    let extra: serde_json::Value = serde_json::from_str(&conversation.extra)
        .map_err(|_| ConversationError::bad_request("Invalid ACP build options"))?;
    let mut config: AcpBuildExtra = serde_json::from_value(extra.clone())
        .map_err(|_| ConversationError::bad_request("Invalid ACP build options"))?;
    let team = TeamSessionBinding::from_extra_value(&extra)
        .map_err(|_| ConversationError::bad_request("Invalid team runtime context"))?;
    let belongs_to_team = team.is_some();
    let is_antigravity = crate::service_ops::is_antigravity_conversation_row(conversation);
    apply_team_seed_to_acp_config(&team, &mut config);
    let mode = config.session_mode.or_else(|| {
        extra
            .get("current_mode_id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    });
    let mut seed = AcpResetConfigSeed {
        current_mode_id: mode.filter(|value| !value.is_empty()),
        current_model_id: crate::service_ops::normalize_conversation_model(
            config.current_model_id.as_deref(),
            is_antigravity,
        )
        .map(str::to_owned),
        assistant_snapshot_model_id: (!belongs_to_team)
            .then(|| {
                snapshot
                    .and_then(|s| {
                        crate::service_ops::normalize_conversation_model(s.resolved_model_id.as_deref(), is_antigravity)
                    })
                    .map(str::to_owned)
            })
            .flatten(),
        ..Default::default()
    };
    let snapshot_effort = snapshot.and_then(|snapshot| snapshot.resolved_thought_level_value.as_deref());
    if let Some(effort) = snapshot_effort
        .into_iter()
        .chain(config.thought_level.as_deref())
        .map(str::trim)
        .find(|value| !value.is_empty())
    {
        seed.config_selections.insert("effort".into(), effort.to_owned());
    }
    Ok(seed)
}
