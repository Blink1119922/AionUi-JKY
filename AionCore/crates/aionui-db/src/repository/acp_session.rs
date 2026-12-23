//! Repository trait for the `acp_session` table.
//!
//! Each ACP-type conversation owns exactly one `acp_session` row. The
//! row is created alongside the conversation (not on first message) so
//! the runtime-state write path can assume the row exists.
//!
//! `session_config` is a JSON blob that carries everything that is not
//! session identity. Under the `"runtime"` key it holds the user's last
//! per-session choices: current mode, current model, config selections,
//! context usage. `AcpAgentService` updates those fields through
//! [`IAcpSessionRepository::save_runtime_state_for_user`] and
//! `AcpAgentManager` preloads them on resume through
//! [`IAcpSessionRepository::load_runtime_state_for_user`].

use super::anchor_control::{AcpAnchorTicket, AcpAnchorWrite};
use crate::error::DbError;
use crate::models::AcpSessionRow;

/// Parameters for [`IAcpSessionRepository::create`].
///
/// `session_id` stays `None` until the CLI returns one (first
/// `session/new` or `session/load`), at which point the caller flips
/// it through [`IAcpSessionRepository::update_session_id_for_user`].
#[derive(Debug, Clone)]
pub struct CreateAcpSessionParams<'a> {
    pub user_id: &'a str,
    pub conversation_id: &'a str,
    pub agent_source: &'a str,
    pub agent_id: &'a str,
}

/// The decoded `session_config.runtime` payload. See module docs.
///
/// All fields are optional because we persist partials — the service
/// may write just the mode or just the usage without touching siblings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersistedSessionState {
    pub current_mode_id: Option<String>,
    pub current_model_id: Option<String>,
    /// JSON-encoded map of `config_id -> value`. Stored as a raw string
    /// so the repository layer does not have to know the shape.
    pub config_selections_json: Option<String>,
    /// JSON-encoded `UsageUpdate`. Same rationale as
    /// `config_selections_json`.
    pub context_usage_json: Option<String>,
}

impl PersistedSessionState {
    /// Decode the runtime snapshot from the same row that supplied the anchor.
    pub fn decode(raw: &str) -> Result<Self, DbError> {
        use serde_json::Value;

        let value: Value = serde_json::from_str(raw)
            .map_err(|error| DbError::Init(format!("invalid session_config JSON: {error}")))?;
        let Some(runtime) = value.get("runtime") else {
            return Ok(Self::default());
        };
        Ok(Self {
            current_mode_id: runtime
                .get("current_mode_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            current_model_id: runtime
                .get("current_model_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            config_selections_json: runtime.get("config_selections").map(Value::to_string),
            context_usage_json: runtime.get("context_usage").map(Value::to_string),
        })
    }
}

/// Partial update for [`IAcpSessionRepository::save_runtime_state_for_user`].
///
/// `Option<Option<_>>` lets callers distinguish "leave untouched"
/// (outer `None`) from "clear to null" (inner `None`).
#[derive(Debug, Clone, Default)]
pub struct SaveRuntimeStateParams<'a> {
    pub current_mode_id: Option<Option<&'a str>>,
    pub current_model_id: Option<Option<&'a str>>,
    pub config_selections_json: Option<Option<&'a str>>,
    /// Merge a confirmed option without replacing unrelated selections.
    pub config_selection: Option<(&'a str, &'a str)>,
    pub context_usage_json: Option<Option<&'a str>>,
}

impl SaveRuntimeStateParams<'_> {
    pub fn is_empty(&self) -> bool {
        self.current_mode_id.is_none()
            && self.current_model_id.is_none()
            && self.config_selections_json.is_none()
            && self.config_selection.is_none()
            && self.context_usage_json.is_none()
    }
}

#[async_trait::async_trait]
pub trait IAcpSessionRepository: Send + Sync {
    /// Fetch the full row only when the owning conversation belongs to `user_id`.
    async fn get_for_user(&self, user_id: &str, conversation_id: &str) -> Result<Option<AcpSessionRow>, DbError>;

    /// Reset records for initializing the process generation and file ownership.
    async fn list_with_context_reset(&self) -> Result<Vec<AcpSessionRow>, DbError> {
        Ok(Vec::new())
    }

    /// The caller holds the conversation commit lock until local publication
    /// completes. A false result must leave local state untouched.
    async fn compare_and_swap_anchor_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected: &AcpAnchorTicket,
        write: AcpAnchorWrite<'_>,
    ) -> Result<bool, DbError>;

    /// Insert a fresh `acp_session` row. Called by `ConversationService`
    /// when an ACP-type conversation is created; primary-key conflict
    /// surfaces as `DbError::Conflict`.
    async fn create(&self, params: &CreateAcpSessionParams<'_>) -> Result<AcpSessionRow, DbError>;

    /// Record the CLI-assigned `session_id` after `session/new` or
    /// `session/load` succeeds. Returns `true` when the row existed and
    /// belongs to `user_id`.
    async fn update_session_id_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        session_id: &str,
    ) -> Result<bool, DbError>;

    /// Compare-and-swap update of `acp_session.session_id` (`B13`): writes `session_id`
    /// ONLY when the stored column still matches `expected_previous` (`None` requires
    /// `session_id IS NULL`) or already equals `session_id`, preventing a stale runtime
    /// generation `G1` from clobbering `G2`'s newer session anchor.
    async fn update_session_id_if_matches_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected_previous: Option<&str>,
        session_id: &str,
    ) -> Result<bool, DbError> {
        let Some(row) = self.get_for_user(user_id, conversation_id).await? else {
            return Ok(false);
        };
        if row.session_id.as_deref() != expected_previous && row.session_id.as_deref() != Some(session_id) {
            return Ok(false);
        }
        self.update_session_id_for_user(user_id, conversation_id, session_id)
            .await
    }

    /// Null the stored `session_id`, dropping the resume anchor while keeping the
    /// row (config/runtime state) intact. Called on an unrecoverable resume error
    /// ("No conversation found" / `error_during_execution`) so the NEXT turn opens
    /// Fresh instead of re-resuming a dead backend session forever. Distinct from
    /// [`delete_for_user`](Self::delete_for_user), which drops the whole row.
    /// Returns `true` when the row existed under `user_id`'s conversation. This
    /// is the direct-CLI equivalent of the clean-slate `Orchestrator` emitting
    /// `BackendBound{None}` and the legacy ACP
    /// `rebuild_after_session_not_found` → `clear_session_id` self-heal.
    async fn clear_session_id_for_user(&self, user_id: &str, conversation_id: &str) -> Result<bool, DbError>;

    /// Compare-and-swap clear of `acp_session.session_id` (`B13` + `B15`): nulls
    /// `session_id` ONLY when the stored value still equals `expected_session_id`,
    /// ensuring neither a stale `G1` late error nor a `Fresh` turn failure can wipe
    /// a newly bound anchor.
    async fn clear_session_id_if_matches_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected_session_id: &str,
    ) -> Result<bool, DbError> {
        let Some(row) = self.get_for_user(user_id, conversation_id).await? else {
            return Ok(false);
        };
        if row.session_id.as_deref() != Some(expected_session_id) {
            return Ok(false);
        }
        self.clear_session_id_for_user(user_id, conversation_id).await
    }

    /// Delete the row when the owning conversation belongs to `user_id`.
    /// Called by the conversation delete hook — no DB foreign key, so this
    /// must be invoked explicitly.
    async fn delete_for_user(&self, user_id: &str, conversation_id: &str) -> Result<bool, DbError>;

    /// Decode and return the `session_config.runtime` sub-object.
    /// Returns `None` when the row does not exist or the JSON lacks a
    /// `runtime` key; returns `Some(Default::default())` when the key
    /// is present but empty. Only returns a row when the owning conversation
    /// belongs to `user_id`.
    async fn load_runtime_state_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<PersistedSessionState>, DbError>;

    /// Merge a partial runtime update into `session_config.runtime` when the
    /// owning conversation belongs to `user_id`. Assumes the row exists
    /// (created alongside the conversation); returns `Ok(false)` when it does
    /// not.
    async fn save_runtime_state_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        params: &SaveRuntimeStateParams<'_>,
    ) -> Result<bool, DbError>;
}
