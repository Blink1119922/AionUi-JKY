//! SQLite-backed `acp_session` repository.

use aionui_common::now_ms;
use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::DbError;
use crate::models::AcpSessionRow;
use crate::repository::acp_session::{
    CreateAcpSessionParams, IAcpSessionRepository, PersistedSessionState, SaveRuntimeStateParams,
};
use crate::repository::anchor_control::{
    AcpAnchorControl, AcpAnchorTicket, AcpAnchorWrite, AcpResetConfigSeed, lock_acp_session_anchor,
};

#[derive(Clone, Debug)]
pub struct SqliteAcpSessionRepository {
    pool: SqlitePool,
}

impl SqliteAcpSessionRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }

    #[cfg(test)]
    async fn get_unscoped(&self, conversation_id: &str) -> Result<Option<AcpSessionRow>, DbError> {
        let row = sqlx::query_as::<_, AcpSessionRow>("SELECT * FROM acp_session WHERE conversation_id = ?")
            .bind(conversation_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    #[cfg(test)]
    async fn update_session_id_unscoped(&self, conversation_id: &str, session_id: &str) -> Result<bool, DbError> {
        let now = now_ms();
        let result = sqlx::query("UPDATE acp_session SET session_id = ?, last_active_at = ? WHERE conversation_id = ?")
            .bind(session_id)
            .bind(now)
            .bind(conversation_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    #[cfg(test)]
    async fn delete_unscoped(&self, conversation_id: &str) -> Result<bool, DbError> {
        let result = sqlx::query("DELETE FROM acp_session WHERE conversation_id = ?")
            .bind(conversation_id)
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    #[cfg(test)]
    async fn load_runtime_state_unscoped(
        &self,
        conversation_id: &str,
    ) -> Result<Option<PersistedSessionState>, DbError> {
        let raw: Option<String> =
            sqlx::query_scalar("SELECT session_config FROM acp_session WHERE conversation_id = ?")
                .bind(conversation_id)
                .fetch_optional(&self.pool)
                .await?;

        let Some(raw) = raw else {
            return Ok(None);
        };

        Ok(Some(PersistedSessionState::decode(&raw)?))
    }

    #[cfg(test)]
    async fn save_runtime_state_unscoped(
        &self,
        conversation_id: &str,
        params: &SaveRuntimeStateParams<'_>,
    ) -> Result<bool, DbError> {
        if params.is_empty() {
            return Ok(true);
        }

        // Read-modify-write. The service layer serialises writes per
        // conversation_id through a single consumer task, so a naive
        // RMW is race-free for our callers.
        let raw: Option<String> =
            sqlx::query_scalar("SELECT session_config FROM acp_session WHERE conversation_id = ?")
                .bind(conversation_id)
                .fetch_optional(&self.pool)
                .await?;

        let Some(raw) = raw else {
            return Ok(false);
        };

        let new_config = merge_runtime_state(&raw, params)?;
        let now = now_ms();
        let result = sqlx::query(
            "UPDATE acp_session SET session_config = ?, last_active_at = ? \
             WHERE conversation_id = ?",
        )
        .bind(new_config)
        .bind(now)
        .bind(conversation_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }
}

fn is_unique_violation(err: &dyn sqlx::error::DatabaseError) -> bool {
    err.code().is_some_and(|c| c == "2067" || c == "1555")
}

fn context_reset_config(raw: &str) -> Result<Value, DbError> {
    let value: Value =
        serde_json::from_str(raw).map_err(|error| DbError::Init(format!("invalid session_config: {error}")))?;
    if !value.is_object() {
        return Err(DbError::Init("session_config is not a JSON object".into()));
    }
    Ok(value)
}

fn has_pending_bound_handoff(config: &Value, sid: Option<&str>) -> bool {
    config["context_reset_receipt"]["backend_session_id"].as_str() == sid && has_pending_handoff(config)
}

fn has_pending_handoff(config: &Value) -> bool {
    let receipt = &config["context_reset_receipt"];
    receipt["handoff_path"].is_string()
        && !matches!(receipt["handoff_state"].as_str(), Some("version_read" | "skipped"))
}

fn update_context_binding(config: &mut Value, sid: &str) -> Result<(), DbError> {
    let receipt = &mut config["context_reset_receipt"];
    let version = receipt["state_version"]
        .as_u64()
        .and_then(|version| version.checked_add(1))
        .ok_or_else(|| DbError::Init("invalid context reset state version".into()))?;
    receipt["state_version"] = Value::from(version);
    receipt["backend_session_id"] = Value::from(sid);
    Ok(())
}

fn merge_runtime_state(raw: &str, params: &SaveRuntimeStateParams<'_>) -> Result<String, DbError> {
    let mut parsed: Value = serde_json::from_str(raw).unwrap_or_else(|_| Value::Object(Default::default()));
    let runtime = parsed
        .as_object_mut()
        .ok_or_else(|| DbError::Init("session_config is not a JSON object".into()))?
        .entry("runtime")
        .or_insert_with(|| Value::Object(Default::default()));
    let runtime = runtime
        .as_object_mut()
        .ok_or_else(|| DbError::Init("session_config.runtime is not a JSON object".into()))?;

    if let Some(outer) = params.current_mode_id {
        match outer {
            Some(v) => {
                runtime.insert("current_mode_id".into(), Value::String(v.to_owned()));
            }
            None => {
                runtime.remove("current_mode_id");
            }
        }
    }
    if let Some(outer) = params.current_model_id {
        match outer {
            Some(v) => {
                runtime.insert("current_model_id".into(), Value::String(v.to_owned()));
            }
            None => {
                runtime.remove("current_model_id");
            }
        }
    }
    if let Some(outer) = params.config_selections_json {
        match outer {
            Some(json) => {
                let v: Value = serde_json::from_str(json)
                    .map_err(|e| DbError::Init(format!("invalid config_selections JSON: {e}")))?;
                runtime.insert("config_selections".into(), v);
            }
            None => {
                runtime.remove("config_selections");
            }
        }
    }
    if let Some((key, value)) = params.config_selection {
        let selections = runtime
            .entry("config_selections")
            .or_insert_with(|| Value::Object(Default::default()));
        if selections.is_null() {
            *selections = Value::Object(Default::default());
        }
        let selections = selections
            .as_object_mut()
            .ok_or_else(|| DbError::Init("session_config.runtime.config_selections is not an object".into()))?;
        if matches!(key, "effort" | "thought_level" | "reasoning_effort") {
            for alias in ["effort", "thought_level", "reasoning_effort"] {
                selections.remove(alias);
            }
        }
        selections.insert(key.to_owned(), Value::String(value.to_owned()));
    }
    if params.config_selections_json.is_none()
        && let Some(selections) = runtime.get_mut("config_selections").and_then(Value::as_object_mut)
    {
        for (key, update) in [("mode", params.current_mode_id), ("model", params.current_model_id)] {
            if params
                .config_selection
                .is_some_and(|(selected_key, _)| selected_key == key)
            {
                continue;
            }
            match update {
                Some(Some(value)) if selections.contains_key(key) => {
                    selections.insert(key.to_owned(), Value::String(value.to_owned()));
                }
                Some(None) => {
                    selections.remove(key);
                }
                _ => {}
            }
        }
    }
    if let Some(outer) = params.context_usage_json {
        match outer {
            Some(json) => {
                let v: Value = serde_json::from_str(json)
                    .map_err(|e| DbError::Init(format!("invalid context_usage JSON: {e}")))?;
                runtime.insert("context_usage".into(), v);
            }
            None => {
                runtime.remove("context_usage");
            }
        }
    }

    serde_json::to_string(&parsed).map_err(|e| DbError::Init(format!("encode session_config: {e}")))
}

fn lock_runtime_choices(raw: &str, seed: &AcpResetConfigSeed) -> Result<String, DbError> {
    let current = PersistedSessionState::decode(raw)?;
    let mut selections: std::collections::HashMap<String, String> = match current.config_selections_json.as_deref() {
        None | Some("null") => Default::default(),
        Some(json) => {
            serde_json::from_str(json).map_err(|error| DbError::Init(format!("invalid config_selections: {error}")))?
        }
    };
    let model = [
        selections.get("model").map(String::as_str),
        seed.assistant_snapshot_model_id.as_deref(),
        current.current_model_id.as_deref(),
        seed.current_model_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .map(str::to_owned);
    let mode = [
        selections.get("mode").map(String::as_str),
        current.current_mode_id.as_deref(),
        seed.current_mode_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .map(str::to_owned);
    let effort = ["effort", "thought_level", "reasoning_effort"];
    let has_effort = effort
        .iter()
        .any(|key| selections.get(*key).is_some_and(|value| !value.trim().is_empty()));
    for (key, value) in &seed.config_selections {
        if !(has_effort && effort.contains(&key.as_str())) {
            let choice = selections.entry(key.clone()).or_default();
            if choice.trim().is_empty() {
                choice.clone_from(value);
            }
        }
    }
    if let Some(value) = &model {
        selections.insert("model".into(), value.clone());
    }
    if let Some(value) = &mode {
        selections.insert("mode".into(), value.clone());
    }
    let selections = serde_json::to_string(&selections)
        .map_err(|error| DbError::Init(format!("encode config_selections: {error}")))?;
    merge_runtime_state(
        raw,
        &SaveRuntimeStateParams {
            current_mode_id: Some(mode.as_deref()),
            current_model_id: Some(model.as_deref()),
            config_selections_json: Some(Some(&selections)),
            context_usage_json: Some(None),
            ..Default::default()
        },
    )
}

#[async_trait::async_trait]
impl IAcpSessionRepository for SqliteAcpSessionRepository {
    async fn get_for_user(&self, user_id: &str, conversation_id: &str) -> Result<Option<AcpSessionRow>, DbError> {
        let row = sqlx::query_as::<_, AcpSessionRow>(
            "SELECT a.* FROM acp_session a \
             WHERE a.conversation_id = ? \
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = a.conversation_id AND c.user_id = ?)",
        )
        .bind(conversation_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    async fn list_with_context_reset(&self) -> Result<Vec<AcpSessionRow>, DbError> {
        Ok(sqlx::query_as::<_, AcpSessionRow>(
            "SELECT a.* FROM acp_session a JOIN conversations c ON c.id = a.conversation_id
             WHERE CASE WHEN json_valid(a.session_config)
                        THEN json_extract(a.session_config, '$.context_reset_receipt') IS NOT NULL
                        ELSE 0 END",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    async fn compare_and_swap_anchor_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected: &AcpAnchorTicket,
        write: AcpAnchorWrite<'_>,
    ) -> Result<bool, DbError> {
        let Some(row) = self.get_for_user(user_id, conversation_id).await? else {
            return Ok(false);
        };
        let raw = &row.session_config;
        let mut new_sid = row.session_id.as_deref();
        let mut config = None;
        let mut new_control = None;
        let cleared_control;
        let idle = match &write {
            AcpAnchorWrite::ClearForContextReset { idle, .. } => *idle,
            _ => None,
        };
        let receipt = match &write {
            AcpAnchorWrite::ClearForContextReset { receipt, .. } | AcpAnchorWrite::SaveContextResetReceipt(receipt) => {
                Some(*receipt)
            }
            _ => None,
        };
        match write {
            AcpAnchorWrite::Bind(sid) => {
                if sid.is_empty() {
                    return Ok(false);
                }
                if new_sid != Some(sid) {
                    let mut metadata = context_reset_config(raw)?;
                    if new_sid.is_some()
                        && (has_pending_bound_handoff(&metadata, new_sid)
                            || super::anchor_control::acp_handoff_anchor_is_pinned(conversation_id, expected))
                    {
                        return Ok(false);
                    }
                    if expected.request_id.as_deref().is_some_and(|request_id| {
                        metadata["context_reset_receipt"]["request_id"].as_str() == Some(request_id)
                    }) {
                        if metadata["context_reset_receipt"]["previous_backend_session_id"].as_str() == Some(sid) {
                            return Ok(false);
                        }
                        update_context_binding(&mut metadata, sid)?;
                        config = Some(metadata.to_string());
                    }
                }
                new_sid = Some(sid);
            }
            AcpAnchorWrite::ClearDeadAnchor => {
                let metadata = context_reset_config(raw)?;
                if has_pending_handoff(&metadata)
                    || super::anchor_control::acp_handoff_anchor_is_pinned(conversation_id, expected)
                {
                    return Ok(false);
                }
                new_sid = None;
                // Keep the inactive receipt as the version and idempotency history.
                config = Some(merge_runtime_state(
                    raw,
                    &SaveRuntimeStateParams {
                        context_usage_json: Some(None),
                        ..Default::default()
                    },
                )?);
                cleared_control = AcpAnchorControl {
                    anchor_epoch: expected.anchor_epoch,
                    ..Default::default()
                };
                new_control = Some(&cleared_control);
            }
            AcpAnchorWrite::SaveRuntime(params) => {
                config = Some(merge_runtime_state(raw, &params)?);
            }
            AcpAnchorWrite::ClearForReset { control, seed }
            | AcpAnchorWrite::ClearForContextReset { control, seed, .. } => {
                new_sid = None;
                config = Some(lock_runtime_choices(raw, seed)?);
                new_control = Some(control);
            }
            AcpAnchorWrite::SaveContextResetReceipt(_) => {}
            AcpAnchorWrite::AdvanceAttempt(control) => new_control = Some(control),
        }
        if let Some(receipt) = receipt {
            let mut metadata = context_reset_config(config.as_deref().unwrap_or(raw))?;
            metadata["context_reset_receipt"] = receipt.clone();
            config = Some(metadata.to_string());
        }
        let control_json = new_control
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| DbError::Init(format!("encode anchor_control: {error}")))?;
        let epoch = i64::try_from(expected.anchor_epoch)
            .map_err(|_| DbError::Init("anchor epoch exceeds SQLite integer range".into()))?;
        let attempt = i64::try_from(expected.attach_attempt)
            .map_err(|_| DbError::Init("attach attempt exceeds SQLite integer range".into()))?;
        let query = sqlx::query(
            "UPDATE acp_session
             SET session_id = ?, last_active_at = ?,
                 session_config = CASE WHEN ? = 0 THEN ?
                                       ELSE json_set(?, '$.anchor_control', json(?)) END
             WHERE conversation_id = ? AND session_config = ? AND session_id IS ?
               AND json_extract(session_config, '$.anchor_control.active_reset_request_id') IS ?
               AND COALESCE(json_extract(session_config, '$.anchor_control.anchor_epoch'), 0) = ?
               AND COALESCE(json_extract(session_config, '$.anchor_control.active_attach_attempt'), 0) = ?
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
        )
        .bind(new_sid)
        .bind(now_ms())
        .bind(i32::from(control_json.is_some()))
        .bind(config.as_ref().unwrap_or(raw))
        .bind(config.as_ref().unwrap_or(raw))
        .bind(control_json)
        .bind(conversation_id)
        .bind(raw)
        .bind(expected.expected_prev_session_id.as_deref())
        .bind(expected.request_id.as_deref())
        .bind(epoch)
        .bind(attempt)
        .bind(user_id);
        let Some(idle) = idle else {
            return Ok(query.execute(&self.pool).await?.rows_affected() == 1);
        };
        let mut tx = self.pool.begin().await?;
        if query.execute(&mut *tx).await?.rows_affected() != 1 || !idle.apply(&mut tx, user_id).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    async fn create(&self, params: &CreateAcpSessionParams<'_>) -> Result<AcpSessionRow, DbError> {
        let now = now_ms();
        let result = sqlx::query(
            "INSERT INTO acp_session \
                (conversation_id, agent_source, agent_id, \
                 session_id, session_status, session_config, last_active_at) \
             SELECT c.id, ?, ?, NULL, 'idle', '{}', ? \
             FROM conversations c \
             WHERE c.id = ? AND c.user_id = ?",
        )
        .bind(params.agent_source)
        .bind(params.agent_id)
        .bind(now)
        .bind(params.conversation_id)
        .bind(params.user_id)
        .execute(&self.pool)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db_err) if is_unique_violation(db_err.as_ref()) => DbError::Conflict(format!(
                "acp_session row for conversation '{}' already exists",
                params.conversation_id
            )),
            _ => DbError::Query(e),
        })?;

        if result.rows_affected() == 0 {
            let conversation_owner = sqlx::query_scalar::<_, String>("SELECT user_id FROM conversations WHERE id = ?")
                .bind(params.conversation_id)
                .fetch_optional(&self.pool)
                .await?;

            if conversation_owner
                .as_deref()
                .is_some_and(|user_id| user_id != params.user_id)
            {
                return Err(DbError::Conflict(format!(
                    "CROSS_ACCOUNT_REFERENCE: acp_session conversation '{}' belongs to another user",
                    params.conversation_id
                )));
            }

            return Err(DbError::NotFound(format!(
                "conversation '{}' for user '{}'",
                params.conversation_id, params.user_id
            )));
        }

        self.get_for_user(params.user_id, params.conversation_id)
            .await?
            .ok_or_else(|| {
                DbError::Init(format!(
                    "create did not produce acp_session row for '{}'",
                    params.conversation_id
                ))
            })
    }

    async fn update_session_id_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        session_id: &str,
    ) -> Result<bool, DbError> {
        let now = now_ms();
        let result = sqlx::query(
            "UPDATE acp_session SET session_id = ?, last_active_at = ? \
             WHERE conversation_id = ? \
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
        )
        .bind(session_id)
        .bind(now)
        .bind(conversation_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn update_session_id_if_matches_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected_previous: Option<&str>,
        session_id: &str,
    ) -> Result<bool, DbError> {
        let now = now_ms();
        let result = match expected_previous {
            Some(prev) => {
                sqlx::query(
                    "UPDATE acp_session SET session_id = ?, last_active_at = ? \
                     WHERE conversation_id = ? \
                       AND (session_id = ? OR session_id = ?) \
                       AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
                )
                .bind(session_id)
                .bind(now)
                .bind(conversation_id)
                .bind(prev)
                .bind(session_id)
                .bind(user_id)
                .execute(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "UPDATE acp_session SET session_id = ?, last_active_at = ? \
                     WHERE conversation_id = ? \
                       AND (session_id IS NULL OR session_id = ?) \
                       AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
                )
                .bind(session_id)
                .bind(now)
                .bind(conversation_id)
                .bind(session_id)
                .bind(user_id)
                .execute(&self.pool)
                .await?
            }
        };
        Ok(result.rows_affected() > 0)
    }

    async fn clear_session_id_for_user(&self, user_id: &str, conversation_id: &str) -> Result<bool, DbError> {
        let now = now_ms();
        let result = sqlx::query(
            "UPDATE acp_session SET session_id = NULL, last_active_at = ? \
             WHERE conversation_id = ? \
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
        )
        .bind(now)
        .bind(conversation_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn clear_session_id_if_matches_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        expected_session_id: &str,
    ) -> Result<bool, DbError> {
        let now = now_ms();
        let result = sqlx::query(
            "UPDATE acp_session SET session_id = NULL, last_active_at = ? \
             WHERE conversation_id = ? \
               AND session_id = ? \
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
        )
        .bind(now)
        .bind(conversation_id)
        .bind(expected_session_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn delete_for_user(&self, user_id: &str, conversation_id: &str) -> Result<bool, DbError> {
        let result = sqlx::query(
            "DELETE FROM acp_session \
             WHERE conversation_id = ? \
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
        )
        .bind(conversation_id)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    async fn load_runtime_state_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<PersistedSessionState>, DbError> {
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT a.session_config FROM acp_session a \
             WHERE a.conversation_id = ? \
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = a.conversation_id AND c.user_id = ?)",
        )
        .bind(conversation_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(raw) = raw else {
            return Ok(None);
        };

        Ok(Some(PersistedSessionState::decode(&raw)?))
    }

    async fn save_runtime_state_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        params: &SaveRuntimeStateParams<'_>,
    ) -> Result<bool, DbError> {
        if params.is_empty() {
            return Ok(true);
        }

        let _commit = lock_acp_session_anchor(conversation_id).await;
        let Some(row) = self.get_for_user(user_id, conversation_id).await? else {
            return Ok(false);
        };
        let new_config = merge_runtime_state(&row.session_config, params)?;
        let now = now_ms();
        let result = sqlx::query(
            "UPDATE acp_session SET session_config = ?, last_active_at = ? \
             WHERE conversation_id = ? AND session_config = ? \
               AND EXISTS (SELECT 1 FROM conversations c WHERE c.id = acp_session.conversation_id AND c.user_id = ?)",
        )
        .bind(new_config)
        .bind(now)
        .bind(conversation_id)
        .bind(row.session_config)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init_database_memory;

    #[tokio::test]
    async fn anchor_cas_rejects_each_stale_field_and_keeps_other_json_sections() {
        use crate::AcpAnchorControl;

        let (repo, _db) = setup().await;
        let user = "user-1";
        let cid = "conv-1";
        let _commit = lock_acp_session_anchor(cid).await;
        let initial = AcpAnchorTicket::default();
        assert!(
            !repo
                .compare_and_swap_anchor_for_user(user, cid, &initial, AcpAnchorWrite::Bind("missing"))
                .await
                .unwrap()
        );
        repo.create(&create_params(cid)).await.unwrap();
        assert!(
            repo.compare_and_swap_anchor_for_user(user, cid, &initial, AcpAnchorWrite::Bind("old"))
                .await
                .unwrap()
        );
        let bound = AcpAnchorControl::default().ticket(Some("old".into()));
        let picked = SaveRuntimeStateParams {
            current_model_id: Some(Some("confirmed-model")),
            config_selections_json: Some(Some(r#"{"theme":"dark","thought_level":"high"}"#)),
            context_usage_json: Some(Some(r#"{"used":123}"#)),
            ..Default::default()
        };
        assert!(
            repo.compare_and_swap_anchor_for_user(user, cid, &bound, AcpAnchorWrite::SaveRuntime(picked))
                .await
                .unwrap()
        );
        let control = AcpAnchorControl {
            anchor_epoch: 1,
            active_attach_attempt: 1,
            active_reset_request_id: Some("one".into()),
            idempotency_key: Some("same".into()),
            idempotency_scope: Some("team".into()),
        };
        let seed = AcpResetConfigSeed {
            current_model_id: Some("old-seed".into()),
            current_mode_id: Some("plan".into()),
            config_selections: [("effort".into(), "low".into())].into(),
            ..Default::default()
        };
        let reset = || AcpAnchorWrite::ClearForReset {
            control: &control,
            seed: &seed,
        };
        assert!(
            !repo
                .compare_and_swap_anchor_for_user(user, cid, &initial, reset())
                .await
                .unwrap()
        );
        let wrong_epoch = AcpAnchorTicket {
            anchor_epoch: 4,
            ..bound.clone()
        };
        assert!(
            !repo
                .compare_and_swap_anchor_for_user(user, cid, &wrong_epoch, reset())
                .await
                .unwrap()
        );
        assert_eq!(
            repo.get_for_user(user, cid)
                .await
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("old")
        );
        assert!(
            repo.compare_and_swap_anchor_for_user(user, cid, &bound, reset())
                .await
                .unwrap()
        );
        let expected = control.ticket(None);
        for stale in [
            AcpAnchorTicket {
                request_id: Some("different".into()),
                ..expected.clone()
            },
            AcpAnchorTicket {
                anchor_epoch: 0,
                ..expected.clone()
            },
            AcpAnchorTicket {
                attach_attempt: 0,
                ..expected.clone()
            },
            AcpAnchorTicket {
                expected_prev_session_id: Some("old".into()),
                ..expected.clone()
            },
        ] {
            assert!(
                !repo
                    .compare_and_swap_anchor_for_user(user, cid, &stale, AcpAnchorWrite::Bind("stale"))
                    .await
                    .unwrap()
            );
            assert!(
                !repo
                    .compare_and_swap_anchor_for_user(user, cid, &stale, AcpAnchorWrite::ClearDeadAnchor)
                    .await
                    .unwrap()
            );
            assert!(
                !repo
                    .compare_and_swap_anchor_for_user(
                        user,
                        cid,
                        &stale,
                        AcpAnchorWrite::SaveRuntime(SaveRuntimeStateParams {
                            current_model_id: Some(Some("stale")),
                            ..Default::default()
                        })
                    )
                    .await
                    .unwrap()
            );
        }
        assert!(
            !repo
                .compare_and_swap_anchor_for_user("other", cid, &expected, AcpAnchorWrite::Bind("wrong-user"))
                .await
                .unwrap()
        );
        let row = repo.get_for_user(user, cid).await.unwrap().unwrap();
        assert_eq!(AcpAnchorControl::decode(&row.session_config).unwrap(), control);
        assert_eq!(row.session_id, None);
        let state = PersistedSessionState::decode(&row.session_config).unwrap();
        assert_eq!(state.current_model_id.as_deref(), Some("confirmed-model"));
        assert_eq!(state.current_mode_id.as_deref(), Some("plan"));
        assert_eq!(state.context_usage_json, None);
        let selections: Value = serde_json::from_str(&state.config_selections_json.unwrap()).unwrap();
        assert_eq!(selections["theme"], "dark");
        assert_eq!(selections["thought_level"], "high");
        assert_eq!(selections.get("effort"), None);
        assert!(
            repo.compare_and_swap_anchor_for_user(user, cid, &expected, AcpAnchorWrite::Bind("new"))
                .await
                .unwrap()
        );
        assert_eq!(
            repo.get_for_user(user, cid)
                .await
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("new")
        );
    }

    #[tokio::test]
    async fn context_reset_binding_is_versioned_and_dead_anchor_recovery_clears_request() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (repo, _db) = setup().await;
            let user = "user-1";
            let cid = "conv-1";
            let _commit = lock_acp_session_anchor(cid).await;
            repo.create(&create_params(cid)).await.unwrap();
            let initial = AcpAnchorTicket::default();
            assert!(
                repo.compare_and_swap_anchor_for_user(user, cid, &initial, AcpAnchorWrite::Bind("old"))
                    .await
                    .unwrap()
            );
            let control = AcpAnchorControl {
                anchor_epoch: 1,
                active_reset_request_id: Some("reset-key".into()),
                active_attach_attempt: 1,
                idempotency_key: Some("reset-key".into()),
                idempotency_scope: Some("conversation".into()),
            };
            let mut receipt = serde_json::json!({
                "request_id":"reset-key", "state_version":1, "backend_session_id":null,
                "previous_backend_session_id":"old", "handoff_path":"handoff.md", "handoff_state":"none",
            });
            let old = AcpAnchorControl::default().ticket(Some("old".into()));
            assert!(
                repo.compare_and_swap_anchor_for_user(
                    user,
                    cid,
                    &old,
                    AcpAnchorWrite::ClearForContextReset {
                        idle: None,
                        control: &control,
                        seed: &AcpResetConfigSeed::default(),
                        receipt: &receipt,
                    }
                )
                .await
                .unwrap()
            );
            let cleared = control.ticket(None);
            assert!(
                !repo
                    .compare_and_swap_anchor_for_user(user, cid, &cleared, AcpAnchorWrite::Bind("old"))
                    .await
                    .unwrap()
            );
            assert!(
                repo.compare_and_swap_anchor_for_user(user, cid, &cleared, AcpAnchorWrite::Bind("new"))
                    .await
                    .unwrap()
            );
            let bound = control.ticket(Some("new".into()));
            let row = repo.get_for_user(user, cid).await.unwrap().unwrap();
            let binding = context_reset_config(&row.session_config).unwrap();
            assert_eq!(binding["context_reset_receipt"]["state_version"], 2);
            assert_eq!(binding["context_reset_receipt"]["backend_session_id"], "new");
            assert!(
                !repo
                    .compare_and_swap_anchor_for_user(user, cid, &bound, AcpAnchorWrite::ClearDeadAnchor)
                    .await
                    .unwrap()
            );
            assert!(
                !repo
                    .compare_and_swap_anchor_for_user(user, cid, &bound, AcpAnchorWrite::Bind("wrong"))
                    .await
                    .unwrap()
            );
            receipt["backend_session_id"] = Value::from("new");
            receipt["handoff_state"] = Value::from("version_read");
            receipt["state_version"] = Value::from(3);
            assert!(
                repo.compare_and_swap_anchor_for_user(
                    user,
                    cid,
                    &bound,
                    AcpAnchorWrite::SaveContextResetReceipt(&receipt)
                )
                .await
                .unwrap()
            );
            assert!(
                repo.compare_and_swap_anchor_for_user(user, cid, &bound, AcpAnchorWrite::ClearDeadAnchor)
                    .await
                    .unwrap()
            );
            let row = repo.get_for_user(user, cid).await.unwrap().unwrap();
            assert_eq!(row.session_id, None);
            assert_eq!(
                AcpAnchorControl::decode(&row.session_config).unwrap(),
                AcpAnchorControl {
                    anchor_epoch: 1,
                    ..Default::default()
                }
            );
            assert_eq!(
                context_reset_config(&row.session_config).unwrap()["context_reset_receipt"],
                receipt
            );
            let fresh = AcpAnchorControl::decode(&row.session_config).unwrap().ticket(None);
            assert!(
                repo.compare_and_swap_anchor_for_user(user, cid, &fresh, AcpAnchorWrite::Bind("healed"))
                    .await
                    .unwrap()
            );
            let row = repo.get_for_user(user, cid).await.unwrap().unwrap();
            assert_eq!(row.session_id.as_deref(), Some("healed"));
            assert_eq!(
                context_reset_config(&row.session_config).unwrap()["context_reset_receipt"],
                receipt
            );
        })
        .await
        .expect("dead anchor recovery");
    }

    #[tokio::test]
    async fn team_handoff_pin_blocks_anchor_switch_and_later_allows_ordinary_dead_anchor_recovery() {
        let (repo, _db) = setup().await;
        let (user, id) = ("user-1", "conv-1");
        let _commit = lock_acp_session_anchor(id).await;
        repo.create(&create_params(id)).await.unwrap();
        let control = AcpAnchorControl {
            anchor_epoch: 1,
            active_reset_request_id: Some("team-handoff".into()),
            active_attach_attempt: 1,
            idempotency_scope: Some("team".into()),
            ..Default::default()
        };
        assert!(
            repo.compare_and_swap_anchor_for_user(
                user,
                id,
                &AcpAnchorTicket::default(),
                AcpAnchorWrite::ClearForReset {
                    control: &control,
                    seed: &AcpResetConfigSeed::default()
                }
            )
            .await
            .unwrap()
        );
        let pin = crate::pin_acp_handoff_anchor(id, "team-handoff");
        assert!(
            repo.compare_and_swap_anchor_for_user(user, id, &control.ticket(None), AcpAnchorWrite::Bind("new"))
                .await
                .unwrap()
        );
        let bound = control.ticket(Some("new".into()));
        for write in [AcpAnchorWrite::ClearDeadAnchor, AcpAnchorWrite::Bind("replacement")] {
            assert!(
                !repo
                    .compare_and_swap_anchor_for_user(user, id, &bound, write)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(
            repo.get_for_user(user, id)
                .await
                .unwrap()
                .unwrap()
                .session_id
                .as_deref(),
            Some("new")
        );
        drop(pin);
        assert!(
            repo.compare_and_swap_anchor_for_user(user, id, &bound, AcpAnchorWrite::ClearDeadAnchor)
                .await
                .unwrap()
        );
        let healed = repo.get_for_user(user, id).await.unwrap().unwrap();
        assert_eq!(healed.session_id, None);
        let healed = AcpAnchorControl::decode(&healed.session_config).unwrap();
        assert_eq!(healed.anchor_epoch, control.anchor_epoch);
        assert_eq!(healed.active_reset_request_id, None);
    }

    async fn setup() -> (SqliteAcpSessionRepository, crate::Database) {
        let db = init_database_memory().await.unwrap();
        let repo = SqliteAcpSessionRepository::new(db.pool().clone());
        insert_conversation(&repo, "user-1", "conv-1").await;
        (repo, db)
    }

    fn create_params<'a>(conversation_id: &'a str) -> CreateAcpSessionParams<'a> {
        CreateAcpSessionParams {
            user_id: "user-1",
            conversation_id,
            agent_source: "builtin",
            agent_id: "2d23ff1c",
        }
    }

    async fn insert_conversation(repo: &SqliteAcpSessionRepository, user_id: &str, conversation_id: &str) {
        let now = now_ms();
        sqlx::query(
            "INSERT OR IGNORE INTO users \
                (id, user_type, username, password_hash, status, session_generation, created_at, updated_at) \
             VALUES (?, 'local', ?, 'hash', 'active', 0, ?, ?)",
        )
        .bind(user_id)
        .bind(user_id)
        .bind(now)
        .bind(now)
        .execute(&repo.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO conversations \
                (id, user_id, name, type, extra, model, status, source, \
                 channel_chat_id, pinned, pinned_at, created_at, updated_at) \
             VALUES (?, ?, 'Test', 'acp', '{}', NULL, 'pending', NULL, NULL, 0, NULL, ?, ?)",
        )
        .bind(conversation_id)
        .bind(user_id)
        .bind(now)
        .bind(now)
        .execute(&repo.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn create_then_get_roundtrips() {
        let (repo, _db) = setup().await;
        let row = repo.create(&create_params("conv-1")).await.unwrap();
        assert_eq!(row.conversation_id, "conv-1");
        assert_eq!(row.agent_id, "2d23ff1c");
        assert_eq!(row.session_id, None);
        assert_eq!(row.session_status, "idle");
        assert_eq!(row.session_config, "{}");

        let fetched = repo.get_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(fetched.conversation_id, "conv-1");
    }

    #[tokio::test]
    async fn create_duplicate_returns_conflict() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();
        let err = repo.create(&create_params("conv-1")).await.unwrap_err();
        assert!(matches!(err, DbError::Conflict(_)));
    }

    #[tokio::test]
    async fn create_rejects_cross_user_parent() {
        let (repo, _db) = setup().await;
        let err = repo
            .create(&CreateAcpSessionParams {
                user_id: "user-2",
                conversation_id: "conv-1",
                agent_source: "builtin",
                agent_id: "2d23ff1c",
            })
            .await
            .unwrap_err();

        assert!(matches!(
            err,
            DbError::Conflict(msg) if msg.starts_with("CROSS_ACCOUNT_REFERENCE:")
        ));
        assert!(repo.get_for_user("user-1", "conv-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn update_session_id_flips_field() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();
        assert!(repo.update_session_id_unscoped("conv-1", "sess-abc").await.unwrap());

        let fetched = repo.get_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(fetched.session_id.as_deref(), Some("sess-abc"));
        assert!(fetched.last_active_at.is_some());
    }

    #[tokio::test]
    async fn update_session_id_missing_row_returns_false() {
        let (repo, _db) = setup().await;
        assert!(!repo.update_session_id_unscoped("nope", "sid").await.unwrap());
    }

    #[tokio::test]
    async fn update_session_id_for_user_rejects_other_owner() {
        let (repo, _db) = setup().await;
        insert_conversation(&repo, "user-1", "conv-1").await;
        repo.create(&create_params("conv-1")).await.unwrap();

        assert!(
            !repo
                .update_session_id_for_user("user-2", "conv-1", "sess-other")
                .await
                .unwrap()
        );
        assert!(
            repo.update_session_id_for_user("user-1", "conv-1", "sess-owner")
                .await
                .unwrap()
        );

        let fetched = repo.get_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(fetched.session_id.as_deref(), Some("sess-owner"));
    }

    #[tokio::test]
    async fn clear_session_id_nulls_field_but_keeps_row() {
        let (repo, _db) = setup().await;
        insert_conversation(&repo, "user-1", "conv-1").await;
        repo.create(&create_params("conv-1")).await.unwrap();
        repo.update_session_id_unscoped("conv-1", "sess-abc").await.unwrap();

        assert!(repo.clear_session_id_for_user("user-1", "conv-1").await.unwrap());
        let fetched = repo.get_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(fetched.session_id, None, "the resume anchor must be nulled");
        assert_eq!(
            fetched.session_status, "idle",
            "the row (and its config) survives the clear"
        );
    }

    #[tokio::test]
    async fn clear_session_id_rejects_other_owner() {
        let (repo, _db) = setup().await;
        insert_conversation(&repo, "user-1", "conv-1").await;
        repo.create(&create_params("conv-1")).await.unwrap();
        repo.update_session_id_unscoped("conv-1", "sess-abc").await.unwrap();

        assert!(!repo.clear_session_id_for_user("intruder", "conv-1").await.unwrap());
        let fetched = repo.get_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(
            fetched.session_id.as_deref(),
            Some("sess-abc"),
            "a foreign user must not clear another owner's resume anchor"
        );
    }

    #[tokio::test]
    async fn clear_session_id_missing_row_returns_false() {
        let (repo, _db) = setup().await;
        assert!(!repo.clear_session_id_for_user("user-1", "nope").await.unwrap());
    }

    #[tokio::test]
    async fn delete_removes_row() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();
        assert!(repo.delete_unscoped("conv-1").await.unwrap());
        assert!(repo.get_unscoped("conv-1").await.unwrap().is_none());
        assert!(!repo.delete_unscoped("conv-1").await.unwrap());
    }

    #[tokio::test]
    async fn get_and_delete_for_user_are_owner_scoped() {
        let (repo, _db) = setup().await;
        insert_conversation(&repo, "user-1", "conv-1").await;
        repo.create(&create_params("conv-1")).await.unwrap();

        assert!(repo.get_for_user("user-2", "conv-1").await.unwrap().is_none());
        assert!(repo.get_for_user("user-1", "conv-1").await.unwrap().is_some());
        assert!(!repo.delete_for_user("user-2", "conv-1").await.unwrap());
        assert!(repo.get_unscoped("conv-1").await.unwrap().is_some());
        assert!(repo.delete_for_user("user-1", "conv-1").await.unwrap());
        assert!(repo.get_unscoped("conv-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn load_runtime_state_missing_row() {
        let (repo, _db) = setup().await;
        assert!(repo.load_runtime_state_unscoped("nope").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn load_runtime_state_empty_config_returns_defaults() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();
        let state = repo.load_runtime_state_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(state, PersistedSessionState::default());
    }

    #[tokio::test]
    async fn save_runtime_state_writes_each_field() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();

        assert!(
            repo.save_runtime_state_unscoped(
                "conv-1",
                &SaveRuntimeStateParams {
                    current_mode_id: Some(Some("code")),
                    current_model_id: Some(Some("claude-sonnet-4")),
                    config_selections_json: Some(Some(r#"{"reasoning":"high"}"#)),
                    context_usage_json: Some(Some(r#"{"used":10,"total":100}"#)),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
        );

        let state = repo.load_runtime_state_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(state.current_mode_id.as_deref(), Some("code"));
        assert_eq!(state.current_model_id.as_deref(), Some("claude-sonnet-4"));
        // The stored JSON should parse back to the same payload
        // regardless of key order (serde_json::Map preserves insertion
        // order but the caller shouldn't depend on it here).
        let selections: Value = serde_json::from_str(state.config_selections_json.as_deref().unwrap()).unwrap();
        assert_eq!(selections["reasoning"], "high");
        let usage: Value = serde_json::from_str(state.context_usage_json.as_deref().unwrap()).unwrap();
        assert_eq!(usage["used"], 10);
        assert_eq!(usage["total"], 100);
    }

    #[tokio::test]
    async fn runtime_state_for_user_is_owner_scoped() {
        let (repo, _db) = setup().await;
        insert_conversation(&repo, "user-1", "conv-1").await;
        repo.create(&create_params("conv-1")).await.unwrap();

        assert!(
            !repo
                .save_runtime_state_for_user(
                    "user-2",
                    "conv-1",
                    &SaveRuntimeStateParams {
                        current_mode_id: Some(Some("other-mode")),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
        );
        assert!(
            repo.save_runtime_state_for_user(
                "user-1",
                "conv-1",
                &SaveRuntimeStateParams {
                    current_mode_id: Some(Some("owner-mode")),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
        );

        assert!(
            repo.load_runtime_state_for_user("user-2", "conv-1")
                .await
                .unwrap()
                .is_none()
        );
        let state = repo
            .load_runtime_state_for_user("user-1", "conv-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.current_mode_id.as_deref(), Some("owner-mode"));
    }

    #[tokio::test]
    async fn save_runtime_state_partial_preserves_siblings() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();

        repo.save_runtime_state_unscoped(
            "conv-1",
            &SaveRuntimeStateParams {
                current_mode_id: Some(Some("code")),
                current_model_id: Some(Some("sonnet-4")),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Later write only touches current_model_id.
        repo.save_runtime_state_unscoped(
            "conv-1",
            &SaveRuntimeStateParams {
                current_model_id: Some(Some("opus-4")),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let state = repo.load_runtime_state_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(
            state.current_mode_id.as_deref(),
            Some("code"),
            "mode must survive the model-only write"
        );
        assert_eq!(state.current_model_id.as_deref(), Some("opus-4"));
    }

    #[tokio::test]
    async fn save_runtime_state_some_none_clears_field() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();

        repo.save_runtime_state_unscoped(
            "conv-1",
            &SaveRuntimeStateParams {
                current_mode_id: Some(Some("code")),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        repo.save_runtime_state_unscoped(
            "conv-1",
            &SaveRuntimeStateParams {
                current_mode_id: Some(None),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let state = repo.load_runtime_state_unscoped("conv-1").await.unwrap().unwrap();
        assert!(state.current_mode_id.is_none());
    }

    #[tokio::test]
    async fn save_runtime_state_empty_params_is_noop() {
        let (repo, _db) = setup().await;
        repo.create(&create_params("conv-1")).await.unwrap();
        assert!(
            repo.save_runtime_state_unscoped("conv-1", &SaveRuntimeStateParams::default())
                .await
                .unwrap()
        );
        let state = repo.load_runtime_state_unscoped("conv-1").await.unwrap().unwrap();
        assert_eq!(state, PersistedSessionState::default());
    }

    #[tokio::test]
    async fn save_runtime_state_missing_row_returns_false() {
        let (repo, _db) = setup().await;
        let ok = repo
            .save_runtime_state_unscoped(
                "nope",
                &SaveRuntimeStateParams {
                    current_mode_id: Some(Some("x")),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!ok);
    }
}
