//! Skill-only compare-and-swap. Keep unrelated model, rules and overlay fields intact.
use super::{AssistantService, generate_prefixed_id, now_ms};
use aionui_db::{AssistantDefinitionRow, DbError};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSet {
    pub mode: String,
    pub ids: Vec<String>,
    pub disabled: Vec<String>,
}
impl TryFrom<&AssistantDefinitionRow> for SkillSet {
    type Error = DbError;
    fn try_from(row: &AssistantDefinitionRow) -> Result<Self, DbError> {
        let parse =
            |s: &str| serde_json::from_str(s).map_err(|e| DbError::Init(format!("invalid assistant skills: {e}")));
        Ok(Self {
            mode: row.default_skills_mode.clone(),
            ids: parse(&row.default_skill_ids)?,
            disabled: parse(&row.default_disabled_builtin_skill_ids)?,
        })
    }
}
pub fn resolve_effective_skill_set(
    set: &SkillSet,
    selectable: &BTreeSet<String>,
    auto: &BTreeSet<String>,
) -> BTreeSet<String> {
    if set.mode == "auto" {
        return selectable.union(auto).cloned().collect();
    }
    set.ids
        .iter()
        .chain(auto.iter().filter(|name| !set.disabled.contains(name)))
        .cloned()
        .collect()
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillChange {
    pub before: SkillSet,
    pub after: SkillSet,
}

impl AssistantService {
    /// Read-only view. The repository applies user tombstones and source_ref shadowing.
    pub async fn skill_governance_catalog(
        &self,
        user_id: &str,
    ) -> Result<Vec<(AssistantDefinitionRow, bool)>, DbError> {
        let definitions = self.definition_repo.list_for_user(user_id).await?;
        let states: BTreeMap<_, _> = self
            .state_repo
            .list_for_user(user_id)
            .await?
            .into_iter()
            .map(|state| (state.assistant_definition_id.clone(), state))
            .collect();
        Ok(definitions
            .into_iter()
            .map(|row| {
                let (_, enabled) = self.listing_state(&row, states.get(&row.id));
                (row, enabled)
            })
            .collect())
    }

    pub async fn batch_apply_skill_sets_in_tx(
        &self,
        user_id: &str,
        updates: &BTreeMap<String, SkillChange>,
    ) -> Result<(), DbError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        for (assistant, change) in updates {
            let row = sqlx::query_as::<_, AssistantDefinitionRow>(
                "SELECT * FROM assistant_definitions
                 WHERE assistant_id=? AND (user_id=? OR user_id IS NULL) AND deleted_at IS NULL
                 ORDER BY user_id IS NULL LIMIT 1",
            )
            .bind(assistant)
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| DbError::Conflict("assistant removed".into()))?;
            if SkillSet::try_from(&row)? != change.before {
                return Err(DbError::Conflict("assistant changed".into()));
            }
            let now = now_ms();
            let id = if row.source == "builtin" && row.owner_type == "system" {
                let new = generate_prefixed_id("asstdef");
                sqlx::query(
                    "INSERT INTO assistant_definitions
                     (id,user_id,assistant_id,source,owner_type,source_ref,name,name_i18n,
                      description,description_i18n,avatar_type,avatar_value,agent_id,
                      rule_resource_type,rule_resource_ref,recommended_prompts,recommended_prompts_i18n,
                      default_model_mode,default_model_value,default_permission_mode,default_permission_value,
                      default_thought_level_mode,default_thought_level_value,
                      default_skills_mode,default_skill_ids,custom_skill_names,
                      default_disabled_builtin_skill_ids,default_mcps_mode,default_mcp_ids,created_at,updated_at)
                     SELECT ?,?,assistant_id,source,'user',source_ref,name,name_i18n,
                      description,description_i18n,avatar_type,avatar_value,agent_id,
                      rule_resource_type,rule_resource_ref,recommended_prompts,recommended_prompts_i18n,
                      default_model_mode,default_model_value,default_permission_mode,default_permission_value,
                      default_thought_level_mode,default_thought_level_value,
                      default_skills_mode,default_skill_ids,custom_skill_names,
                      default_disabled_builtin_skill_ids,default_mcps_mode,default_mcp_ids,?,?
                     FROM assistant_definitions WHERE id=? AND user_id IS NULL",
                )
                .bind(&new)
                .bind(user_id)
                .bind(now)
                .bind(now)
                .bind(&row.id)
                .execute(&mut *tx)
                .await
                .map_err(DbError::from_assistant_definition_write)?;
                for statement in [
                    "UPDATE assistant_overlays SET assistant_definition_id=? WHERE assistant_definition_id=? AND user_id=?",
                    "UPDATE assistant_preferences SET assistant_definition_id=? WHERE assistant_definition_id=? AND user_id=?",
                ] {
                    sqlx::query(statement)
                        .bind(&new)
                        .bind(&row.id)
                        .bind(user_id)
                        .execute(&mut *tx)
                        .await?;
                }
                new
            } else {
                row.id
            };
            let set = &change.after;
            let ids = serde_json::json!(set.ids).to_string();
            let disabled = serde_json::json!(set.disabled).to_string();
            let result = sqlx::query(
                "UPDATE assistant_definitions SET default_skills_mode=?, default_skill_ids=?,
                 default_disabled_builtin_skill_ids=?, updated_at=? WHERE id=? AND user_id=?",
            )
            .bind(&set.mode)
            .bind(&ids)
            .bind(&disabled)
            .bind(now)
            .bind(&id)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
            if result.rows_affected() != 1 {
                return Err(DbError::Conflict("assistant scope changed".into()));
            }
            sqlx::query(
                "UPDATE assistants SET enabled_skills=?, disabled_builtin_skills=?, updated_at=?
                 WHERE id=? AND user_id=?",
            )
            .bind(&ids)
            .bind(&disabled)
            .bind(now)
            .bind(assistant)
            .bind(user_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO assistant_preferences(user_id,assistant_definition_id,last_skill_ids,
                 last_disabled_builtin_skill_ids,created_at,updated_at)
                 VALUES(?,?,?,?,?,?) ON CONFLICT(user_id,assistant_definition_id) DO UPDATE SET
                 last_skill_ids=excluded.last_skill_ids,
                 last_disabled_builtin_skill_ids=excluded.last_disabled_builtin_skill_ids,
                 updated_at=excluded.updated_at",
            )
            .bind(user_id)
            .bind(&id)
            .bind(ids)
            .bind(disabled)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
