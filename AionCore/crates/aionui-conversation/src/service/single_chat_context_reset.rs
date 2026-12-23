mod handoff;

use std::path::{Path, PathBuf};
use std::time::Duration;

use aionui_ai_agent::handoff_guard::{
    TargetFileIdentity, VerifiedHandoffFile, rules_snapshot_sha256, verify_rules_snapshot,
};
use aionui_ai_agent::{AgentInstance, AnchorBindingError, ContextBindingProgress};
use aionui_api_types::{
    ContextBindingState, ContextHandoffRetryRequest, ContextHandoffSkipRequest, ContextHandoffState,
    ContextResetDiagnostic as Diagnostic, ContextResetReceipt, ContextResetRequest, ContextResetStatus,
};
use aionui_common::{AgentKillReason, AgentType, ConversationStatus, generate_id};
use aionui_db::models::{AcpSessionRow, ConversationRow};
use aionui_db::{AcpAnchorControl, AcpAnchorTicket, AcpAnchorWrite, lock_acp_session_anchor};
use handoff::{FILE_CHANGED, SelectedHandoff};
use serde::{Deserialize, Serialize};
use tracing::info;

use super::{AcpAnchorResetOutcome, AcpAnchorResetRequest, ConversationService};
use crate::ConversationError;
use crate::runtime_state::{ContextOperation, ContextResetGuard};
use crate::service_ops::is_antigravity_conversation_row;
use crate::session_mentions::team_id_from_extra_str;

const RESET_SCOPE: &str = "conversation";
const BIND_TIMEOUT: Duration = Duration::from_secs(45);
const HANDOFF_INTERRUPTED: &str = "The handoff was interrupted.";
const RETIRED_KEY_LIMIT: usize = 128;

#[derive(Serialize, Deserialize)]
struct StoredReset {
    request_id: String,
    state_version: u64,
    #[serde(default)]
    boot_generation: u64,
    backend_session_id: Option<String>,
    previous_backend_session_id: Option<String>,
    handoff_state: ContextHandoffState,
    handoff_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    handoff_identity: Option<TargetFileIdentity>,
    #[serde(default)]
    handoff_uses_instance_root: bool,
    failure_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retry_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retry_key_in_flight: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skip_keys: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired_keys: Vec<String>,
}

impl StoredReset {
    fn decode(config: &str) -> Result<Option<Self>, ConversationError> {
        #[derive(Deserialize)]
        struct Config {
            context_reset_receipt: Option<StoredReset>,
        }
        serde_json::from_str::<Config>(config)
            .map(|config| config.context_reset_receipt)
            .map_err(|_| ConversationError::internal("Invalid stored context reset state"))
    }

    fn current(row: &AcpSessionRow) -> Result<Option<Self>, ConversationError> {
        let reset = Self::decode(&row.session_config)?;
        if let Some(reset) = &reset
            && !reset.handoff_pending()
            && AcpAnchorControl::decode(&row.session_config)?
                .active_reset_request_id
                .as_deref()
                != Some(reset.request_id.as_str())
        {
            return Ok(None);
        }
        Ok(reset)
    }

    fn receipt(&self, row: &AcpSessionRow) -> ContextResetReceipt {
        let bound = self.bound_session_id(row).map(str::to_owned);
        ContextResetReceipt {
            request_id: self.request_id.clone(),
            binding_state: if bound.is_some() {
                ContextBindingState::BackendBound
            } else {
                ContextBindingState::AnchorClearedAwaitingFirstTurn
            },
            new_backend_session_id: bound,
            handoff_state: self.handoff_state,
            handoff_path: self.handoff_path.clone(),
            failure_reason: self.failure_reason.clone(),
            preserved_unread_count: 0,
            boot_generation: self.boot_generation.to_string(),
            state_version: self.state_version,
        }
    }

    fn bound_session_id(&self, row: &AcpSessionRow) -> Option<&str> {
        self.backend_session_id
            .as_deref()
            .filter(|sid| !sid.is_empty() && row.session_id.as_deref() == Some(*sid))
    }

    fn handoff_pending(&self) -> bool {
        self.handoff_path.is_some()
            && !matches!(
                self.handoff_state,
                ContextHandoffState::VersionRead | ContextHandoffState::Skipped
            )
    }

    fn can_retry_or_skip(&self, row: &AcpSessionRow) -> bool {
        self.bound_session_id(row).is_some()
            && matches!(
                self.handoff_state,
                ContextHandoffState::FailedAwaitingRetry | ContextHandoffState::PendingProbeConfirmation
            )
    }

    fn record_handoff_file(&mut self, selection: &SelectedHandoff<'_>) {
        self.handoff_path = Some(handoff_display_path(&selection.file));
        self.handoff_sha256 = Some(selection.file.sha256_hex.clone());
        self.handoff_identity = Some(selection.file.file_identity);
        self.handoff_uses_instance_root = selection.reservation.is_some();
    }

    fn matches_handoff_file(&self, file: &VerifiedHandoffFile) -> bool {
        self.handoff_identity == Some(file.file_identity)
            && self.handoff_sha256.as_deref() == Some(file.sha256_hex.as_str())
    }

    fn rejects_handoff_key(&self, key: Option<&str>) -> bool {
        key.is_some_and(|key| key == self.request_id || self.retired_keys.iter().any(|retired| retired == key))
    }

    fn keys_to_retire(&self) -> Vec<String> {
        let mut keys = self
            .retired_keys
            .iter()
            .chain(std::iter::once(&self.request_id))
            .chain(&self.retry_keys)
            .chain(&self.retry_key_in_flight)
            .chain(&self.skip_keys)
            .rev()
            .take(RETIRED_KEY_LIMIT)
            .cloned()
            .collect::<Vec<_>>();
        keys.reverse();
        keys
    }

    fn settle_retry_key(&mut self) {
        if let Some(key) = self.retry_key_in_flight.take() {
            self.retry_keys.push(key);
        }
    }

    fn transition(&mut self, state: ContextHandoffState, failure: Option<&str>) -> Result<(), ConversationError> {
        self.state_version = next_state_version(self.state_version)?;
        self.handoff_state = state;
        self.failure_reason = failure.map(str::to_owned);
        Ok(())
    }
}

struct RulesSnapshot {
    injection: String,
    sources: String,
}

impl ConversationService {
    pub async fn reset_context(
        &self,
        user_id: &str,
        id: &str,
        request: ContextResetRequest,
    ) -> Result<ContextResetReceipt, ConversationError> {
        self.owned_single_context_conversation(user_id, id).await?;
        let key = context_key(request.idempotency_key.as_deref())?;
        if let Some(key) = key
            && let Some(receipt) = self
                .settled_context_request(user_id, id, |row, reset| {
                    reset.request_id == key && reset.bound_session_id(row).is_some()
                })
                .await?
        {
            return Ok(receipt);
        }
        let request_id = key.map_or_else(generate_id, str::to_owned);
        let guard = match self
            .runtime_state
            .begin_context_reset(id, ContextOperation::Reset, &request_id)
        {
            Err(error @ ConversationError::ConversationBusy { .. }) if key.is_some() => {
                if let Some(row) = self.acp_session_repo.get_for_user(user_id, id).await? {
                    let control = AcpAnchorControl::decode(&row.session_config)?;
                    if control.idempotency_scope.as_deref() == Some(RESET_SCOPE)
                        && control.active_reset_request_id.as_deref() == key
                    {
                        return Err(context_attachment_error(error));
                    }
                }
                return Err(error);
            }
            admission => admission?,
        };
        let (row, prior) = self
            .load_context_session(user_id, id, true)
            .await?
            .ok_or(Diagnostic::MissingAcpSessionRow)?;
        let control = AcpAnchorControl::decode(&row.session_config)?;
        let same_request = prior.as_ref().filter(|prior| key == Some(prior.request_id.as_str()));
        let retired = if prior.is_none() {
            StoredReset::decode(&row.session_config)?
        } else {
            None
        };
        let previous = prior.as_ref().or(retired.as_ref());
        if let Some(prior) = same_request {
            if prior.bound_session_id(&row).is_some() {
                return Ok(prior.receipt(&row));
            }
            if row.session_id.is_some()
                || control.active_reset_request_id.as_deref() != key
                || control.idempotency_scope.as_deref() != Some(RESET_SCOPE)
            {
                return Err(Diagnostic::AnchorCasConflict.into());
            }
        } else {
            if previous.is_some_and(|reset| reset.rejects_handoff_key(key)) {
                return Err(ConversationError::Busy {
                    reason: "This context reset key belongs to an earlier round.".into(),
                });
            }
            if prior.as_ref().is_some_and(StoredReset::handoff_pending) {
                return Err(ConversationError::conversation_busy(
                    id,
                    "Wait for the handoff to complete, retry it, or skip it before starting another context reset.",
                ));
            }
        }

        let during_reset = |error| {
            if same_request.is_some() {
                context_attachment_error(error)
            } else {
                error
            }
        };
        let conversation = self
            .owned_single_context_conversation(user_id, id)
            .await
            .map_err(during_reset)?;
        self.check_context_task_idle(id).map_err(during_reset)?;
        let expected = control.ticket(row.session_id.clone());
        let transport = self
            .resolve_reset_antigravity_transport(&conversation, &row)
            .await
            .map_err(during_reset)?;
        let seed = self
            .reset_seed_and_check_transport(&conversation, &row, Some(transport))
            .await
            .map_err(during_reset)?;
        let rules = if same_request.is_none() {
            Some(self.context_rules_snapshot(&conversation).await?)
        } else {
            None
        };
        let (mut handoff, file_changed) = if let Some(prior) = same_request {
            let handoff = self
                .verify_single_handoff(&conversation, prior.handoff_path.as_deref())
                .ok()
                .flatten()
                .filter(|selected| prior.matches_handoff_file(&selected.file));
            let file_changed = prior.handoff_path.is_some() && handoff.is_none();
            (handoff, file_changed)
        } else {
            (
                self.verify_single_handoff(&conversation, nonblank(request.handoff_path.as_deref()))?,
                false,
            )
        };

        // Reopen the rule source before stopping the old runtime or clearing its anchor.
        if let Some(rules) = &rules {
            self.check_context_rules(user_id, id, rules).await?;
        }
        if self.task_manager.get_task(id).is_some() {
            tokio::select! {
                biased;
                error = guard.interrupted() => return Err(during_reset(error)),
                stopped = self.task_manager.kill_and_wait_checked(id, Some(AgentKillReason::RuntimeRestart)) => {
                    stopped.map_err(ConversationError::from).map_err(during_reset)?;
                    self.runtime_state.clear_turn_state_for_restart(id);
                }
            }
        }

        let metadata;
        let reset_to_write = if let Some(prior) = same_request {
            prior
        } else {
            let mut reset = StoredReset {
                request_id: request_id.clone(),
                state_version: next_state_version(previous.map_or(0, |receipt| receipt.state_version))?,
                boot_generation: self.runtime_state.boot_generation(),
                backend_session_id: None,
                previous_backend_session_id: row.session_id,
                handoff_state: ContextHandoffState::None,
                handoff_path: None,
                handoff_sha256: None,
                handoff_identity: None,
                handoff_uses_instance_root: false,
                failure_reason: None,
                retry_keys: Vec::new(),
                retry_key_in_flight: None,
                skip_keys: Vec::new(),
                retired_keys: previous.map_or_else(Vec::new, StoredReset::keys_to_retire),
            };
            if let Some(handoff) = &handoff {
                reset.record_handoff_file(handoff);
            }
            metadata = reset;
            &metadata
        };
        let has_handoff = reset_to_write.handoff_pending();
        let write = serde_json::to_value(reset_to_write)
            .map_err(|_| ConversationError::internal("Could not encode context reset state"))?;
        let ticket = {
            let _commit = lock_acp_session_anchor(id).await;
            guard.ensure_active().map_err(during_reset)?;
            self.runtime_state.set_pending_handoff(id, has_handoff)?;
            match self
                .begin_acp_anchor_reset_locked(
                    user_id,
                    id,
                    AcpAnchorResetRequest {
                        request_id: &request_id,
                        scope: RESET_SCOPE,
                        idempotency_key: key,
                        expected: &expected,
                    },
                    Some(transport),
                    Some((&write, &seed)),
                    None,
                )
                .await
            {
                Ok(AcpAnchorResetOutcome::Cleared(ticket)) => {
                    self.clear_conversation_last_token_usage_locked(user_id, &conversation)
                        .await?;
                    self.commit_handoff_selection(id, handoff.as_mut());
                    self.broadcast_context_usage_reset(user_id, id);
                    info!(
                        conversation_id = id,
                        anchor_epoch = ticket.anchor_epoch,
                        "Conversation context anchor cleared"
                    );
                    ticket
                }
                Ok(AcpAnchorResetOutcome::AlreadyClearedReattach(ticket)) => ticket,
                Ok(AcpAnchorResetOutcome::AlreadyBound { .. }) => {
                    drop(_commit);
                    return self
                        .current_reset_receipt(user_id, id)
                        .await
                        .map_err(context_attachment_error);
                }
                Err(error) => {
                    self.runtime_state
                        .set_pending_handoff(id, prior.as_ref().is_some_and(StoredReset::handoff_pending))?;
                    return Err(during_reset(error));
                }
            }
        };
        let attach = async {
            let agent = if transport.is_acp() || handoff.is_some() {
                match self
                    .prepare_context_agent(user_id, id, &guard, &ticket, transport.is_acp())
                    .await
                {
                    Ok(agent) => Some(agent),
                    Err(error) => {
                        self.fail_context_attachment(user_id, id, &guard, &ticket, has_handoff)
                            .await;
                        return Err(error);
                    }
                }
            } else {
                None
            };
            if file_changed {
                return self
                    .update_context_handoff(user_id, id, &guard, &ticket, |reset, _| {
                        reset.transition(ContextHandoffState::FailedAwaitingRetry, Some(FILE_CHANGED))
                    })
                    .await;
            }

            if let (Some(handoff), Some(agent)) = (handoff, agent) {
                let dispatch = HandoffDispatch {
                    user_id,
                    id,
                    guard,
                    ticket: &ticket,
                    record_selection: false,
                    retry_key: None,
                };
                self.dispatch_context_handoff(dispatch, handoff, agent).await
            } else {
                self.current_reset_receipt(user_id, id).await
            }
        };
        attach.await.map_err(context_attachment_error)
    }

    pub async fn context_reset_status(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<Option<ContextResetStatus>, ConversationError> {
        self.owned_single_context_conversation(user_id, id).await?;
        Ok(self
            .load_context_session(user_id, id, false)
            .await?
            .and_then(|(row, reset)| reset.map(|reset| reset.receipt(&row))))
    }

    pub async fn retry_context_handoff(
        &self,
        user_id: &str,
        id: &str,
        request: ContextHandoffRetryRequest,
    ) -> Result<ContextResetReceipt, ConversationError> {
        self.owned_single_context_conversation(user_id, id).await?;
        let key = context_key(request.idempotency_key.as_deref())?;
        if let Some(key) = key
            && let Some(receipt) = self
                .settled_context_request(user_id, id, |_, reset| {
                    !reset.rejects_handoff_key(Some(key)) && reset.retry_keys.iter().any(|completed| completed == key)
                })
                .await?
        {
            return Ok(receipt);
        }
        let request_id = key.map_or_else(generate_id, str::to_owned);
        let guard = self
            .runtime_state
            .begin_context_reset(id, ContextOperation::Retry, &request_id)?;
        let (row, reset) = self.require_stored_reset(user_id, id).await?;
        if reset.rejects_handoff_key(key) {
            return Err(handoff_conflict());
        }
        if key.is_some_and(|key| reset.retry_keys.iter().any(|completed| completed == key)) {
            return Ok(reset.receipt(&row));
        }
        if !reset.can_retry_or_skip(&row) {
            return Err(handoff_conflict());
        }
        self.check_context_task_idle(id)?;
        let conversation = self.owned_single_context_conversation(user_id, id).await?;
        let handoff_path = nonblank(request.handoff_path.as_deref()).or(reset.handoff_path.as_deref());
        let handoff = self
            .verify_single_handoff(&conversation, handoff_path)?
            .ok_or(Diagnostic::HandoffPathUnavailable)?;
        let ticket = AcpAnchorControl::decode(&row.session_config)?.ticket(row.session_id);
        let agent = self
            .prepare_context_agent(user_id, id, &guard, &ticket, false)
            .await
            .map_err(context_attachment_error)?;
        let dispatch = HandoffDispatch {
            user_id,
            id,
            guard,
            ticket: &ticket,
            record_selection: true,
            retry_key: key,
        };
        self.dispatch_context_handoff(dispatch, handoff, agent)
            .await
            .map_err(context_attachment_error)
    }

    pub async fn skip_context_handoff(
        &self,
        user_id: &str,
        id: &str,
        request: ContextHandoffSkipRequest,
    ) -> Result<ContextResetReceipt, ConversationError> {
        self.owned_single_context_conversation(user_id, id).await?;
        let key = context_key(request.idempotency_key.as_deref())?;
        let matches_skip = |reset: &StoredReset| {
            reset.handoff_state == ContextHandoffState::Skipped
                && key.is_some_and(|key| reset.skip_keys.iter().any(|completed| completed == key))
        };
        if key.is_some()
            && let Some(receipt) = self
                .settled_context_request(user_id, id, |_, reset| {
                    !reset.rejects_handoff_key(key) && matches_skip(reset)
                })
                .await?
        {
            return Ok(receipt);
        }
        let request_id = key.map_or_else(generate_id, str::to_owned);
        let guard = self
            .runtime_state
            .begin_context_reset(id, ContextOperation::Skip, &request_id)?;
        let (row, reset) = self.require_stored_reset(user_id, id).await?;
        if reset.rejects_handoff_key(key) {
            return Err(handoff_conflict());
        }
        if matches_skip(&reset) {
            return Ok(reset.receipt(&row));
        }
        if !reset.can_retry_or_skip(&row) {
            return Err(handoff_conflict());
        }
        let ticket = AcpAnchorControl::decode(&row.session_config)?.ticket(row.session_id);
        self.update_context_handoff(user_id, id, &guard, &ticket, |reset, _| {
            if let Some(key) = key {
                reset.skip_keys.push(key.to_owned());
            }
            reset.transition(ContextHandoffState::Skipped, None)
        })
        .await
        .map_err(context_attachment_error)
    }

    pub(super) async fn hydrate_context_handoff(&self, row: &ConversationRow) -> Result<(), ConversationError> {
        if is_antigravity_conversation_row(row) && team_id_from_extra_str(&row.extra).is_none() {
            self.load_context_session(&row.user_id, &row.id, false).await?;
        }
        Ok(())
    }

    pub(super) async fn clear_handoff_after_destructive_reset(
        &self,
        conversation: &ConversationRow,
    ) -> Result<(), ConversationError> {
        let user_id = &conversation.user_id;
        let id = &conversation.id;
        if is_antigravity_conversation_row(conversation) && team_id_from_extra_str(&conversation.extra).is_none() {
            let _commit = lock_acp_session_anchor(id).await;
            if let Some(row) = self.acp_session_repo.get_for_user(user_id, id).await?
                && let Some(mut reset) = StoredReset::decode(&row.session_config)?
                && reset.handoff_pending()
            {
                reset.transition(ContextHandoffState::Skipped, None)?;
                self.save_context_metadata(user_id, id, &row, &reset).await?;
            }
        }
        self.runtime_state.set_pending_handoff(id, false)?;
        self.release_context_handoff_file(id).await;
        Ok(())
    }

    pub(super) async fn release_context_handoff_file(&self, id: &str) {
        // Wait for a scan that may have read the row before it was removed or settled.
        let _hydration = self.runtime_state.context_hydrated.lock().await;
        self.runtime_state.handoff_ownership.release_conversation(id);
    }

    pub(super) async fn initialize_context_state(&self) -> Result<(), ConversationError> {
        let mut hydrated = self.runtime_state.context_hydrated.lock().await;
        if *hydrated {
            return Ok(());
        }
        let mut max_generation = 0;
        let mut owners = Vec::new();
        for row in self.acp_session_repo.list_with_context_reset().await? {
            if let Some(reset) = StoredReset::decode(&row.session_config)? {
                max_generation = max_generation.max(reset.boot_generation);
                if reset.handoff_pending()
                    && reset.handoff_uses_instance_root
                    && let Some(identity) = reset.handoff_identity
                {
                    owners.push((row.conversation_id, identity));
                }
            }
        }
        self.runtime_state.ensure_boot_generation_above(max_generation)?;
        for (id, identity) in owners {
            self.runtime_state.handoff_ownership.restore(&id, identity)?;
        }
        *hydrated = true;
        Ok(())
    }

    async fn owned_single_context_conversation(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<ConversationRow, ConversationError> {
        let row = self.owned_reset_conversation(user_id, id).await?;
        if let Some(team_id) = team_id_from_extra_str(&row.extra) {
            return Err(ConversationError::TeamRuntimeRequired {
                conversation_id: id.to_owned(),
                team_id,
            });
        }
        if row.r#type != AgentType::Antigravity.serde_name() {
            return Err(Diagnostic::UnsupportedAgentType.into());
        }
        Ok(row)
    }

    fn check_context_task_idle(&self, id: &str) -> Result<(), ConversationError> {
        if self.task_manager.get_task(id).is_some_and(|task| {
            task.status() == Some(ConversationStatus::Running) || !task.get_confirmations().is_empty()
        }) {
            return Err(ConversationError::conversation_busy(
                id,
                "A turn or permission request is still active.",
            ));
        }
        Ok(())
    }

    async fn load_context_session(
        &self,
        user_id: &str,
        id: &str,
        recover_abandoned: bool,
    ) -> Result<Option<(AcpSessionRow, Option<StoredReset>)>, ConversationError> {
        self.initialize_context_state().await?;
        let _commit = lock_acp_session_anchor(id).await;
        let Some(row) = self.acp_session_repo.get_for_user(user_id, id).await? else {
            return Ok(None);
        };
        let mut reset = StoredReset::current(&row)?;
        if let Some(reset) = reset.as_mut() {
            let generation = self.runtime_state.boot_generation();
            let interrupted = reset.handoff_pending()
                && matches!(
                    reset.handoff_state,
                    ContextHandoffState::None | ContextHandoffState::Dispatched
                )
                && (recover_abandoned || !self.runtime_state.is_context_resetting(id));
            if interrupted {
                reset.settle_retry_key();
                reset.transition(ContextHandoffState::FailedAwaitingRetry, Some(HANDOFF_INTERRUPTED))?;
            }
            if interrupted || reset.boot_generation != generation {
                reset.boot_generation = generation;
                self.save_context_metadata(user_id, id, &row, reset).await?;
            }
        }
        self.runtime_state
            .set_pending_handoff(id, reset.as_ref().is_some_and(StoredReset::handoff_pending))?;
        Ok(Some((row, reset)))
    }

    async fn require_stored_reset(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<(AcpSessionRow, StoredReset), ConversationError> {
        let (row, Some(reset)) = self
            .load_context_session(user_id, id, true)
            .await?
            .ok_or(handoff_conflict())?
        else {
            return Err(handoff_conflict());
        };
        Ok((row, reset))
    }

    /// Read a settled idempotent result without interfering with a later ordinary turn.
    async fn settled_context_request(
        &self,
        user_id: &str,
        id: &str,
        matches_request: impl FnOnce(&AcpSessionRow, &StoredReset) -> bool + Send,
    ) -> Result<Option<ContextResetReceipt>, ConversationError> {
        if self.runtime_state.is_context_resetting(id)
            || self.runtime_state.is_deleting(id)
            || self.runtime_state.is_shutting_down()
        {
            return Ok(None);
        }
        let Some((row, Some(reset))) = self.load_context_session(user_id, id, false).await? else {
            return Ok(None);
        };
        if !matches_request(&row, &reset) || self.runtime_state.is_context_resetting(id) {
            return Ok(None);
        }
        if reset.handoff_pending()
            && matches!(
                reset.handoff_state,
                ContextHandoffState::None | ContextHandoffState::Dispatched
            )
        {
            // Interrupted work needs the normal coordinator to recover before this key settles.
            return Ok(None);
        }
        Ok(Some(reset.receipt(&row)))
    }

    async fn current_reset_receipt(&self, user_id: &str, id: &str) -> Result<ContextResetReceipt, ConversationError> {
        let (row, Some(reset)) = self
            .load_context_session(user_id, id, false)
            .await?
            .ok_or(Diagnostic::AnchorCasConflict)?
        else {
            return Err(Diagnostic::AnchorCasConflict.into());
        };
        Ok(reset.receipt(&row))
    }

    async fn save_context_metadata(
        &self,
        user_id: &str,
        id: &str,
        row: &AcpSessionRow,
        reset: &StoredReset,
    ) -> Result<(), ConversationError> {
        let ticket = AcpAnchorControl::decode(&row.session_config)?.ticket(row.session_id.clone());
        let value = serde_json::to_value(reset)
            .map_err(|_| ConversationError::internal("Could not encode context reset state"))?;
        if !self
            .acp_session_repo
            .compare_and_swap_anchor_for_user(user_id, id, &ticket, AcpAnchorWrite::SaveContextResetReceipt(&value))
            .await?
        {
            return Err(Diagnostic::AnchorCasConflict.into());
        }
        info!(conversation_id = id, state_version = reset.state_version, handoff_state = ?reset.handoff_state, "Conversation handoff state saved");
        Ok(())
    }

    async fn update_context_handoff(
        &self,
        user_id: &str,
        id: &str,
        guard: &ContextResetGuard<'_>,
        ticket: &AcpAnchorTicket,
        update: impl FnOnce(&mut StoredReset, &AcpSessionRow) -> Result<(), ConversationError> + Send,
    ) -> Result<ContextResetReceipt, ConversationError> {
        let _commit = lock_acp_session_anchor(id).await;
        guard.ensure_active()?;
        let row = self.reset_session_row(user_id, id).await?;
        let current = AcpAnchorControl::decode(&row.session_config)?.ticket(row.session_id.clone());
        let mut reset = StoredReset::decode(&row.session_config)?.ok_or(Diagnostic::AnchorCasConflict)?;
        if !current.same_attempt(ticket)
            || ticket.request_id.as_deref() != Some(reset.request_id.as_str())
            || ticket.expected_prev_session_id.is_some()
                && ticket.expected_prev_session_id != current.expected_prev_session_id
        {
            return Err(Diagnostic::AnchorCasConflict.into());
        }
        update(&mut reset, &row)?;
        self.save_context_metadata(user_id, id, &row, &reset).await?;
        if !reset.handoff_pending() {
            self.runtime_state.handoff_ownership.release_conversation(id);
        }
        self.runtime_state.set_pending_handoff(id, reset.handoff_pending())?;
        Ok(reset.receipt(&row))
    }

    async fn prepare_context_agent(
        &self,
        user_id: &str,
        id: &str,
        guard: &ContextResetGuard<'_>,
        ticket: &AcpAnchorTicket,
        must_bind_fresh: bool,
    ) -> Result<AgentInstance, ConversationError> {
        let prepare = async {
            let agent = self
                .warmup_acp_reset_attempt(user_id, id, &self.task_manager, ticket)
                .await?;
            if must_bind_fresh || ticket.expected_prev_session_id.is_some() {
                match agent
                    .wait_for_context_binding(BIND_TIMEOUT)
                    .await
                    .map_err(binding_error)?
                {
                    ContextBindingProgress::BackendBound(info)
                        if info.matches_attempt(ticket)
                            && info.persisted
                            && !info.backend_session_id.is_empty()
                            && ticket
                                .expected_prev_session_id
                                .as_ref()
                                .is_none_or(|sid| sid == &info.backend_session_id) => {}
                    _ => return Err(Diagnostic::AnchorCasConflict.into()),
                }
            }
            Ok(agent)
        };
        tokio::select! {
            biased;
            error = guard.interrupted() => Err(error),
            result = tokio::time::timeout(BIND_TIMEOUT, prepare) => result.map_err(|_| binding_error(AnchorBindingError::Timeout))?,
        }
    }

    async fn fail_context_attachment(
        &self,
        user_id: &str,
        id: &str,
        guard: &ContextResetGuard<'_>,
        ticket: &AcpAnchorTicket,
        has_handoff: bool,
    ) {
        if guard.ensure_active().is_err() {
            return;
        }
        if has_handoff {
            let _ = self
                .update_context_handoff(user_id, id, guard, ticket, |reset, _| {
                    reset.transition(
                        ContextHandoffState::FailedAwaitingRetry,
                        Some("Could not attach the new session for handoff."),
                    )
                })
                .await;
        }
        if ticket.expected_prev_session_id.is_none()
            && let Err(error) = self.revoke_acp_anchor_attempt(user_id, id, ticket).await
        {
            tracing::warn!(
                conversation_id = id,
                code = error.error_code(),
                "Could not revoke the context attach attempt"
            );
        }
    }

    async fn context_rules_snapshot(&self, row: &ConversationRow) -> Result<RulesSnapshot, Diagnostic> {
        let injected = if row.r#type == AgentType::Aionrs.serde_name() {
            let extra: aionui_api_types::AionrsBuildExtra =
                serde_json::from_str(&row.extra).map_err(|_| Diagnostic::GuardFailedRulesUnavailable)?;
            serde_json::json!([extra.preset_rules, extra.system_prompt]).to_string()
        } else {
            let extra: aionui_api_types::AcpBuildExtra =
                serde_json::from_str(&row.extra).map_err(|_| Diagnostic::GuardFailedRulesUnavailable)?;
            extra.preset_context.unwrap_or_default()
        };
        let snapshot = self
            .conversation_repo
            .get_assistant_snapshot(&row.user_id, &row.id)
            .await
            .map_err(|_| Diagnostic::GuardFailedRulesUnavailable)?;
        let live = if let (Some(snapshot), Some(dispatcher)) = (&snapshot, self.assistant_dispatcher()) {
            if aionui_api_types::TeamSessionBinding::team_id_marker_from_extra_str(&row.extra).is_some() {
                let extra: serde_json::Value =
                    serde_json::from_str(&row.extra).map_err(|_| Diagnostic::GuardFailedRulesUnavailable)?;
                match dispatcher
                    .read_effective_rule(
                        &row.user_id,
                        &snapshot.assistant_id,
                        extra["backend"].as_str().or(Some(&row.r#type)),
                        None,
                    )
                    .await
                {
                    Ok(rule) if rule.content == snapshot.rules_content => rule.content,
                    Ok(_) => return Err(Diagnostic::GuardFailedRulesChanged),
                    Err(aionui_extension::ExtensionError::NotFound(_)) => snapshot.rules_content.clone(),
                    Err(_) => return Err(Diagnostic::GuardFailedRulesUnavailable),
                }
            } else {
                dispatcher
                    .read_rule(&row.user_id, &snapshot.assistant_id, None)
                    .await
                    .map_err(|_| Diagnostic::GuardFailedRulesUnavailable)?
            }
        } else {
            String::new()
        };
        let frozen = snapshot.as_ref().map_or("", |snapshot| snapshot.rules_content.as_str());
        Ok(RulesSnapshot {
            injection: injected,
            sources: rules_snapshot_sha256(Some(frozen.as_bytes()), Some(live.as_bytes()))?,
        })
    }

    pub(super) async fn context_rules_fingerprint(&self, row: &ConversationRow) -> Result<String, Diagnostic> {
        let snapshot = self.context_rules_snapshot(row).await?;
        rules_snapshot_sha256(Some(snapshot.injection.as_bytes()), Some(snapshot.sources.as_bytes()))
    }

    async fn check_context_rules(
        &self,
        user_id: &str,
        id: &str,
        expected: &RulesSnapshot,
    ) -> Result<(), ConversationError> {
        let row = self.owned_reset_conversation(user_id, id).await?;
        let current = self.context_rules_snapshot(&row).await?;
        let expected_sha256 = rules_snapshot_sha256(Some(expected.injection.as_bytes()), Some(b""))?;
        verify_rules_snapshot(&expected_sha256, Some(current.injection.as_bytes()), Some(b""))?;
        if expected.sources != current.sources {
            return Err(Diagnostic::GuardFailedRulesChanged.into());
        }
        Ok(())
    }
}

struct HandoffDispatch<'a> {
    user_id: &'a str,
    id: &'a str,
    guard: ContextResetGuard<'a>,
    ticket: &'a AcpAnchorTicket,
    record_selection: bool,
    retry_key: Option<&'a str>,
}

fn context_key(value: Option<&str>) -> Result<Option<&str>, ConversationError> {
    if value.is_some_and(|raw| raw.len() > 256) {
        return Err(ConversationError::bad_request(
            "The idempotency key must be at most 256 bytes.",
        ));
    }
    Ok(nonblank(value))
}

fn nonblank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn next_state_version(version: u64) -> Result<u64, ConversationError> {
    version
        .checked_add(1)
        .ok_or_else(|| ConversationError::internal("Context reset state version exhausted"))
}

fn handoff_conflict() -> ConversationError {
    ConversationError::Busy {
        reason: "The current context is not ready to retry or skip its handoff.".into(),
    }
}

fn binding_error(error: AnchorBindingError) -> ConversationError {
    match error {
        AnchorBindingError::AnchorCasConflict => Diagnostic::AnchorCasConflict.into(),
        AnchorBindingError::Timeout => ConversationError::Timeout {
            reason: error.to_string(),
        },
        _ => ConversationError::BadGateway {
            reason: error.to_string(),
        },
    }
}

fn context_attachment_error(error: ConversationError) -> ConversationError {
    match error {
        ConversationError::ConversationBusy { reason, .. } => ConversationError::Busy { reason },
        ConversationError::ContextReset(Diagnostic::AnchorCasConflict)
        | ConversationError::ContextRequestInFlight
        | ConversationError::Busy { .. }
        | ConversationError::BadGateway { .. }
        | ConversationError::Timeout { .. }
        | ConversationError::Internal { .. }
        | ConversationError::Acp(_) => error,
        _ => ConversationError::BadGateway {
            reason: "Could not reattach the new context.".into(),
        },
    }
}

fn handoff_display_path(handoff: &VerifiedHandoffFile) -> String {
    display_handoff_path(&handoff.canonical_path)
        .to_string_lossy()
        .into_owned()
}

fn display_handoff_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = path.to_str() {
        if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(drive) = path.strip_prefix(r"\\?\") {
            return PathBuf::from(drive);
        }
    }
    path.to_path_buf()
}
