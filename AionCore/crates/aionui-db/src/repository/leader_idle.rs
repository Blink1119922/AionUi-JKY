use crate::{DbError, SqliteClientPreferenceRepository};
use sqlx::SqlitePool;

pub const LEADER_IDLE_PREFIX: &str = "server.leader_idle_reset.";

/// The anchor and governance receipt must either commit together or both remain unchanged.
pub struct LeaderIdleCommit {
    pub team_id: String,
    pub previous_agents: String,
    pub next_agents: String,
    pub cutoff_ms: i64,
    pub require_no_active_tasks: bool,
}

impl LeaderIdleCommit {
    pub(super) async fn apply(&self, conn: &mut sqlx::SqliteConnection, user: &str) -> Result<bool, DbError> {
        let result = sqlx::query(
            "UPDATE teams SET agents = ?, updated_at = ?
            WHERE user_id = ? AND id = ? AND agents = ? AND archived_at IS NULL",
        )
        .bind(&self.next_agents)
        .bind(aionui_common::now_ms())
        .bind(user)
        .bind(&self.team_id)
        .bind(&self.previous_agents)
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() != 1 {
            return Ok(false);
        }
        // Under SQLite's writer lock, reject any activity committed while
        // checking rules, draining the runtime, or waiting for the anchor lock.
        Ok(activity_on(conn, user, &self.team_id, self.require_no_active_tasks)
            .await?
            .is_some_and(|timestamp| timestamp <= self.cutoff_ms))
    }
}

pub struct SqliteLeaderIdleStore {
    pool: SqlitePool,
    pub preferences: SqliteClientPreferenceRepository,
}

impl SqliteLeaderIdleStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self {
            preferences: SqliteClientPreferenceRepository::new(pool.clone()),
            pool,
        }
    }

    pub async fn active_teams(&self) -> Result<Vec<(String, String)>, DbError> {
        Ok(
            sqlx::query_as("SELECT user_id, id FROM teams WHERE archived_at IS NULL")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// Distinguish an archived team from a standalone conversation. The latter
    /// can run directly, while an archived lead cannot acquire a live seat.
    pub async fn team_for_conversation(
        &self,
        user: &str,
        conversation: &str,
    ) -> Result<Option<(String, bool)>, DbError> {
        Ok(sqlx::query_as(
            "SELECT t.id, t.archived_at IS NOT NULL
             FROM teams t, json_each(CASE WHEN json_valid(t.agents) THEN t.agents ELSE '[]' END) a
             WHERE t.user_id = ?
             AND coalesce(json_extract(a.value,'$.conversation_id'),json_extract(a.value,'$.conversationId')) = ?",
        )
        .bind(user)
        .bind(conversation)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Include hidden cron messages. Never substitute teams.updated_at: metadata
    /// edits and a freshly booted server are not evidence of a completed turn.
    pub async fn activity(
        &self,
        user: &str,
        team: &str,
        require_no_active_tasks: bool,
    ) -> Result<Option<i64>, DbError> {
        activity_on(&self.pool, user, team, require_no_active_tasks).await
    }
}

async fn activity_on<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    user: &str,
    team: &str,
    require_no_active_tasks: bool,
) -> Result<Option<i64>, DbError> {
    Ok(sqlx::query_scalar::<_, Option<i64>>(
            "WITH owned AS (SELECT agents FROM teams WHERE id = ?1 AND user_id = ?2 AND archived_at IS NULL),
             activity(ts) AS (
                SELECT created_at FROM messages WHERE conversation_id IN (
                    SELECT coalesce(json_extract(a.value,'$.conversation_id'),json_extract(a.value,'$.conversationId'))
                    FROM owned, json_each(CASE WHEN json_valid(owned.agents) THEN owned.agents ELSE '[]' END) a)
                UNION ALL SELECT created_at FROM mailbox WHERE team_id = ?1
                UNION ALL SELECT updated_at FROM team_tasks WHERE team_id = ?1
             )
             SELECT CASE WHEN min(ts) > 0 AND min(typeof(ts) = 'integer') AND EXISTS (SELECT 1 FROM owned)
                AND (NOT ?3 OR NOT EXISTS (SELECT 1 FROM team_tasks WHERE team_id = ?1 AND status IN ('pending','in_progress')))
                THEN max(ts) END FROM activity")
            .bind(team).bind(user).bind(require_no_active_tasks).fetch_one(executor).await?)
}
