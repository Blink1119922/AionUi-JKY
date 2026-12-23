use super::*;
use crate::models::AcpSessionRow;
use crate::{AcpAnchorControl, AcpAnchorTicket, TeamDriverRebind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Sqlite, Transaction};

#[derive(Serialize, Deserialize)]
struct DriverJournal {
    request: String,
    phase: String,
    previous_type: String,
    previous_extra: Value,
    anchor: AcpSessionRow,
    snapshot: Option<ConversationAssistantSnapshotRow>,
    slot: Value,
}

fn decode<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, DbError> {
    serde_json::from_str(raw).map_err(|e| DbError::Init(format!("Invalid team runtime state: {e}")))
}

async fn slot_location(
    tx: &mut Transaction<'_, Sqlite>,
    user: &str,
    id: &str,
) -> Result<(String, i64, String), DbError> {
    Ok(sqlx::query_as(
        "SELECT t.id,e.key,e.value
             FROM teams t, json_each(t.agents) e
             WHERE t.user_id=?
               AND coalesce(json_extract(e.value,'$.conversation_id'),json_extract(e.value,'$.conversationId'))=?",
    )
    .bind(user)
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

async fn write_slot(tx: &mut Transaction<'_, Sqlite>, user: &str, id: &str, slot: &Value) -> Result<(), DbError> {
    let (team, index, _) = slot_location(tx, user, id).await?;
    sqlx::query("UPDATE teams SET agents=json_set(agents,?,json(?)) WHERE user_id=? AND id=?")
        .bind(format!("$[{index}]"))
        .bind(slot.to_string())
        .bind(user)
        .bind(team)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

impl SqliteConversationRepository {
    pub(super) async fn prepare_driver_journal(&self, user: &str, id: &str, request: &str) -> Result<(), DbError> {
        let mut tx = self.pool.begin().await?;
        let (previous_type, raw): (String, String) =
            sqlx::query_as("SELECT type,extra FROM conversations WHERE user_id=? AND id=?")
                .bind(user)
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        let previous_extra: Value = decode(&raw)?;
        if previous_extra.get("driver_switch").is_some() {
            return Err(DbError::Conflict("Driver switch already pending".into()));
        }
        let anchor = sqlx::query_as("SELECT * FROM acp_session WHERE conversation_id=?")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let snapshot = sqlx::query_as("SELECT * FROM conversation_assistant_snapshots WHERE conversation_id=?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        let (_, _, slot) = slot_location(&mut tx, user, id).await?;
        let journal = DriverJournal {
            request: request.into(),
            phase: "preparing".into(),
            previous_type,
            previous_extra,
            anchor,
            snapshot,
            slot: decode(&slot)?,
        };
        let raw = serde_json::to_string(&journal).map_err(|e| DbError::Init(e.to_string()))?;
        sqlx::query(
            "UPDATE conversations SET extra=json_set(extra,'$.driver_switch',json(?)) WHERE user_id=? AND id=?",
        )
        .bind(raw)
        .bind(user)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn write_driver_binding(
        &self,
        user: &str,
        id: &str,
        request: &str,
        binding: &TeamDriverRebind,
    ) -> Result<AcpAnchorTicket, DbError> {
        let mut tx = self.pool.begin().await?;
        let journal: String = sqlx::query_scalar(
            "SELECT json_extract(extra,'$.driver_switch')
             FROM conversations
             WHERE user_id=?
               AND id=?
               AND json_extract(extra,'$.driver_switch.request')=?
               AND json_extract(extra,'$.driver_switch.phase')='preparing'",
        )
        .bind(user)
        .bind(id)
        .bind(request)
        .fetch_one(&mut *tx)
        .await?;
        let mut journal: DriverJournal = decode(&journal)?;
        let old = AcpAnchorControl::decode(&journal.anchor.session_config)?;
        let control = AcpAnchorControl {
            anchor_epoch: old.anchor_epoch.saturating_add(1),
            active_reset_request_id: Some(request.into()),
            active_attach_attempt: 1,
            ..Default::default()
        };
        let mut config = json!({"anchor_control": control, "runtime": {}});
        if let Some(model) = &binding.model {
            config["runtime"]["current_model_id"] = json!(model);
            config["runtime"]["config_selections"] = json!({"model":model});
        }
        if let Some(mode) = binding.extra["session_mode"].as_str() {
            config["runtime"]["current_mode_id"] = json!(mode);
        }
        journal.phase = "rebound".into();
        let mut extra = binding.extra.clone();
        extra["driver_switch"] = serde_json::to_value(&journal).map_err(|e| DbError::Init(e.to_string()))?;
        sqlx::query("UPDATE conversations SET type=?, extra=? WHERE user_id=? AND id=?")
            .bind(&binding.agent_type)
            .bind(extra.to_string())
            .bind(user)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE acp_session
             SET agent_source=?,agent_id=?,session_id=NULL,
                 session_status='idle',session_config=?,suspended_at=NULL,last_active_at=NULL
             WHERE conversation_id=?",
        )
        .bind(&binding.agent_source)
        .bind(&binding.agent_id)
        .bind(config.to_string())
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE conversation_assistant_snapshots
             SET agent_id=?,resolved_model_id=?,rules_content=?,
                 resolved_permission_value=?,resolved_thought_level_value=NULL,updated_at=?
             WHERE conversation_id=?",
        )
        .bind(&binding.agent_id)
        .bind(&binding.model)
        .bind(&binding.rules)
        .bind(binding.extra["session_mode"].as_str())
        .bind(aionui_common::now_ms())
        .bind(id)
        .execute(&mut *tx)
        .await?;
        write_slot(&mut tx, user, id, &binding.roster_slot).await?;
        tx.commit().await?;
        crate::invalidate_acp_attach_attempt(id, &old.ticket(journal.anchor.session_id));
        Ok(control.ticket(None))
    }

    pub(super) async fn settle_driver_journal(
        &self,
        user: &str,
        id: &str,
        request: Option<&str>,
        rollback: bool,
    ) -> Result<(), DbError> {
        let mut tx = self.pool.begin().await?;
        let raw: Option<String> = sqlx::query_scalar(
            "SELECT json_extract(extra,'$.driver_switch') FROM conversations WHERE user_id=? AND id=?",
        )
        .bind(user)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let Some(raw) = raw else {
            return if request.is_none() {
                Ok(())
            } else {
                Err(DbError::Conflict("Driver switch journal missing".into()))
            };
        };
        let j: DriverJournal = decode(&raw)?;
        if request.is_some_and(|r| r != j.request) {
            return Err(DbError::Conflict("Driver switch owner changed".into()));
        }
        if rollback {
            let a = &j.anchor;
            sqlx::query("UPDATE conversations SET type=?,extra=? WHERE user_id=? AND id=?")
                .bind(&j.previous_type)
                .bind(j.previous_extra.to_string())
                .bind(user)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE acp_session
             SET agent_source=?,agent_id=?,session_id=?,
                 session_status=?,session_config=?,last_active_at=?,suspended_at=?
             WHERE conversation_id=?",
            )
            .bind(&a.agent_source)
            .bind(&a.agent_id)
            .bind(&a.session_id)
            .bind(&a.session_status)
            .bind(&a.session_config)
            .bind(a.last_active_at)
            .bind(a.suspended_at)
            .bind(id)
            .execute(&mut *tx)
            .await?;
            if let Some(s) = j.snapshot {
                sqlx::query(
                    "UPDATE conversation_assistant_snapshots
             SET agent_id=?,resolved_model_id=?,rules_content=?,
                 resolved_permission_value=?,resolved_thought_level_value=?,updated_at=?
             WHERE conversation_id=?",
                )
                .bind(s.agent_id)
                .bind(s.resolved_model_id)
                .bind(s.rules_content)
                .bind(s.resolved_permission_value)
                .bind(s.resolved_thought_level_value)
                .bind(s.updated_at)
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            write_slot(&mut tx, user, id, &j.slot).await?;
        } else {
            sqlx::query("UPDATE conversations SET extra=json_remove(extra,'$.driver_switch') WHERE user_id=? AND id=?")
                .bind(user)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
