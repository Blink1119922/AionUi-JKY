use crate::{DbError, IClientPreferenceRepository, LEADER_IDLE_PREFIX, SqliteClientPreferenceRepository};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

pub const CRON_DELIVERY_PREFIX: &str = "server.cron_delivery.";
pub const WEIXIN_CONTEXT_KEY: &str = "server.weixin_context";

fn encrypted_key(key: &str) -> bool {
    key.starts_with(CRON_DELIVERY_PREFIX) || key == WEIXIN_CONTEXT_KEY
}

pub fn is_server_managed_key(key: &str) -> bool {
    encrypted_key(key) || key.starts_with(LEADER_IDLE_PREFIX)
}

#[derive(Clone)]
pub struct ServerPrefStore {
    pool: SqlitePool,
    secret: [u8; 32],
}

/// Keep the original ciphertext as an opaque CAS token, even for equal values.
#[derive(Clone)]
pub struct ServerPref {
    pub key: String,
    pub value: String,
    owner: String,
    revision: String,
}

impl std::fmt::Debug for ServerPref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerPref")
            .field("key", &self.key)
            .field("value", &"<redacted>")
            .field("revision", &"<redacted>")
            .finish()
    }
}
#[derive(Serialize, Deserialize)]
struct Envelope<'a> {
    purpose: &'a str,
    version: u8,
    owner: String,
    key: String,
    value: String,
}

fn invalid() -> DbError {
    DbError::Conflict("Invalid encrypted server preference".into())
}

impl ServerPrefStore {
    pub fn new(pool: SqlitePool, secret: [u8; 32]) -> Self {
        Self { pool, secret }
    }

    fn seal(&self, owner: &str, key: &str, value: &str) -> Result<String, DbError> {
        if !encrypted_key(key) {
            return Err(invalid());
        }
        let envelope = Envelope {
            purpose: "server_pref",
            version: 1,
            owner: owner.into(),
            key: key.into(),
            value: value.into(),
        };
        let json = serde_json::to_string(&envelope).map_err(|_| invalid())?;
        aionui_common::encrypt_string(&json, &self.secret).map_err(|_| invalid())
    }

    fn open(&self, owner: &str, key: &str, revision: String) -> Result<ServerPref, DbError> {
        let json = aionui_common::decrypt_string(&revision, &self.secret).map_err(|_| invalid())?;
        let env: Envelope<'_> = serde_json::from_str(&json).map_err(|_| invalid())?;
        if env.purpose != "server_pref"
            || env.version != 1
            || env.owner != owner
            || env.key != key
            || !encrypted_key(key)
        {
            return Err(invalid());
        }
        Ok(ServerPref {
            key: env.key,
            value: env.value,
            owner: env.owner,
            revision,
        })
    }

    pub async fn get(&self, owner: &str, key: &str) -> Result<Option<ServerPref>, DbError> {
        if !encrypted_key(key) {
            return Err(invalid());
        }
        let raw = sqlx::query_scalar("SELECT value FROM client_preferences WHERE user_id=? AND key=?")
            .bind(owner)
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        raw.map(|v| self.open(owner, key, v)).transpose()
    }

    pub async fn list_prefix(&self, owner: &str, prefix: &str) -> Result<Vec<ServerPref>, DbError> {
        if !prefix.starts_with(CRON_DELIVERY_PREFIX) || prefix.contains('\0') {
            return Err(invalid());
        }
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT key,value FROM client_preferences WHERE user_id=? AND substr(key,1,length(?))=? ORDER BY key",
        )
        .bind(owner)
        .bind(prefix)
        .bind(prefix)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(|(key, v)| self.open(owner, &key, v)).collect()
    }

    pub async fn put(&self, owner: &str, key: &str, value: &str) -> Result<(), DbError> {
        let raw = self.seal(owner, key, value)?;
        SqliteClientPreferenceRepository::new(self.pool.clone())
            .upsert_batch(owner, &[(key, &raw)])
            .await
    }

    pub async fn replace_if_eq(
        &self,
        owner: &str,
        key: &str,
        expected_old: &ServerPref,
        new: &str,
    ) -> Result<bool, DbError> {
        if expected_old.owner != owner || expected_old.key != key {
            return Ok(false);
        }
        let raw = self.seal(owner, key, new)?;
        let result =
            sqlx::query("UPDATE client_preferences SET value=?,updated_at=? WHERE user_id=? AND key=? AND value=?")
                .bind(raw)
                .bind(aionui_common::now_ms())
                .bind(owner)
                .bind(key)
                .bind(&expected_old.revision)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn delete(&self, owner: &str, key: &str) -> Result<(), DbError> {
        if !encrypted_key(key) {
            return Err(invalid());
        }
        SqliteClientPreferenceRepository::new(self.pool.clone())
            .delete_keys(owner, &[key])
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: &str = "server.cron_delivery.a";

    async fn setup() -> (crate::Database, ServerPrefStore) {
        let db = crate::init_database_memory().await.unwrap();
        for id in ["alice", "bob"] {
            sqlx::query("INSERT INTO users (id,user_type,username,password_hash,status,session_generation,created_at,updated_at) VALUES (?,'local',?,'','active',0,1,1)")
                .bind(id).bind(id).execute(db.pool()).await.unwrap();
        }
        let store = ServerPrefStore::new(db.pool().clone(), [7; 32]);
        (db, store)
    }

    #[tokio::test]
    async fn only_one_claim_even_when_plaintext_is_unchanged() {
        let (_db, store) = setup().await;
        store.put("alice", KEY, "ready").await.unwrap();
        let old = store.get("alice", KEY).await.unwrap().unwrap();
        assert_eq!(old.value, "ready");
        let claim = || store.replace_if_eq("alice", KEY, &old, "ready");
        let (a, b) = tokio::join!(claim(), claim());
        assert_ne!(a.unwrap(), b.unwrap());
        store.delete("alice", KEY).await.unwrap();
        assert!(!claim().await.unwrap());
        assert!(store.get("alice", KEY).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rejects_forgery_and_transplant() {
        let (db, store) = setup().await;
        store.put("alice", KEY, "secret").await.unwrap();
        let repo = SqliteClientPreferenceRepository::new(db.pool().clone());
        let raw = repo.get_all("alice").await.unwrap().pop().unwrap().value;
        let old = store.get("alice", KEY).await.unwrap().unwrap();
        let debug = format!("{old:?}");
        assert!(!debug.contains("secret"));
        assert!(!debug.contains(&raw));
        assert_eq!(debug.matches("<redacted>").count(), 2);
        assert!(!raw.contains("secret"));
        for (owner, key, value) in [
            ("bob", KEY, raw.as_str()),
            ("alice", "server.cron_delivery.b", &raw),
            ("alice", "server.weixin_context", &raw),
            ("alice", KEY, "secret"),
            ("alice", KEY, &raw[1..]),
        ] {
            repo.upsert_batch(owner, &[(key, value)]).await.unwrap();
            let Err(err) = store.get(owner, key).await else {
                panic!("accepted invalid preference")
            };
            assert!(!format!("{err:?}").contains("secret"));
            assert!(!store.replace_if_eq(owner, key, &old, "new").await.unwrap());
        }
    }

    #[tokio::test]
    async fn list_is_literal_and_owner_scoped() {
        let (db, store) = setup().await;
        store.put("alice", KEY, "one").await.unwrap();
        store.put("bob", KEY, "two").await.unwrap();
        SqliteClientPreferenceRepository::new(db.pool().clone())
            .upsert_batch("alice", &[("server.cronXdelivery.a", "fake")])
            .await
            .unwrap();
        let rows = store.list_prefix("alice", CRON_DELIVERY_PREFIX).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, KEY);
        assert_eq!(rows[0].value, "one");
        assert!(store.put("alice", "appearance.theme", "x").await.is_err());
    }
    #[tokio::test]
    async fn rejects_foreign_purpose_and_version() {
        let (db, store) = setup().await;
        for (purpose, version) in [("foreign", 1), ("server_pref", 2)] {
            let json =
                serde_json::json!({"purpose":purpose,"version":version,"owner":"alice","key":KEY,"value":"secret"});
            let raw = aionui_common::encrypt_string(&json.to_string(), &[7; 32]).unwrap();
            SqliteClientPreferenceRepository::new(db.pool().clone())
                .upsert_batch("alice", &[(KEY, &raw)])
                .await
                .unwrap();
            assert!(store.get("alice", KEY).await.is_err());
            assert!(store.list_prefix("alice", CRON_DELIVERY_PREFIX).await.is_err());
        }
    }
}
