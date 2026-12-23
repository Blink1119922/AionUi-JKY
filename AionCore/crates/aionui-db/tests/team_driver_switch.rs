use aionui_db::{
    Database, IConversationRepository, SqliteConversationRepository, TeamDriverRebind, init_database_memory,
};
use serde_json::{Value, json};

const USER: &str = "system_default_user";
async fn fixture() -> (Database, SqliteConversationRepository) {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool();
    let slot = json!({"slot_id":"slot","conversation_id":"chat","backend":"claude","model":"opus","name":"worker","role":"teammate"});
    sqlx::query("INSERT INTO teams(id,user_id,name,agents,created_at,updated_at) VALUES ('team',?,'Team',?,1,1)")
        .bind(USER)
        .bind(json!([slot,{"slot_id":"other","name":"unrelated"}]).to_string())
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO conversations(id,user_id,name,type,extra,created_at,updated_at) VALUES ('chat',?,'Old chat','acp',?,1,1)").bind(USER)
        .bind(json!({"teamId":"team","slot_id":"slot","backend":"claude","preset_context":"A","custom":42}).to_string()).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO acp_session(conversation_id,agent_id,agent_source,session_id,session_status,session_config,last_active_at) VALUES ('chat','old-agent','builtin','old-native','idle','{}',499)").execute(pool).await.unwrap();
    sqlx::query("INSERT INTO assistant_definitions(id,user_id,assistant_id,source,owner_type,name,agent_id,rule_resource_type,default_model_mode,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at) VALUES ('def',?,'role','user','user','Role','old-agent','none','auto','auto','auto','auto',1,1)")
        .bind(USER).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO conversation_assistant_snapshots(conversation_id,assistant_definition_id,assistant_id,assistant_source,agent_id,rules_content,default_model_mode,resolved_model_id,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at) VALUES ('chat','def','role','user','old-agent','A','auto','opus','auto','auto','auto',1,1)")
        .execute(pool).await.unwrap();
    let repo = SqliteConversationRepository::new(pool.clone());
    (db, repo)
}

fn target() -> TeamDriverRebind {
    TeamDriverRebind {
        extra: json!({"teamId":"team","slot_id":"slot","backend":"antigravity","session_mode":"yolo","preset_context":"B"}),
        agent_type: "antigravity".into(),
        agent_source: "builtin".into(),
        agent_id: "new-agent".into(),
        model: Some("gemini".into()),
        rules: "B".into(),
        roster_slot: json!({"slot_id":"slot","conversation_id":"chat","role":"teammate","backend":"antigravity","model":"gemini","context_governance":{"context_reset_epoch":1}}),
    }
}

async fn roster(db: &Database) -> Value {
    let text: String = sqlx::query_scalar("SELECT agents FROM teams WHERE id='team'")
        .fetch_one(db.pool())
        .await
        .unwrap();
    serde_json::from_str(&text).unwrap()
}
async fn native(db: &Database) -> (String, Option<String>, String) {
    sqlx::query_as("SELECT agent_id,session_id,session_config FROM acp_session WHERE conversation_id='chat'")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn switch_recovery_restores_both_journal_phases_and_preserves_sibling_changes() {
    for phase in ["preparing", "rebound"] {
        let (db, repo) = fixture().await;
        let before = repo.get(USER, "chat").await.unwrap().unwrap();
        let old_snapshot = repo.get_assistant_snapshot(USER, "chat").await.unwrap().unwrap();
        let old_slot = roster(&db).await[0].clone();
        let old_anchor = native(&db).await;
        repo.prepare_team_driver_switch(USER, "chat", "req").await.unwrap();
        assert!(
            repo.prepare_team_driver_switch(USER, "chat", "other-request")
                .await
                .is_err()
        );
        if phase == "rebound" {
            repo.rebind_team_driver(USER, "chat", "req", &target()).await.unwrap();
            assert_eq!(native(&db).await.1, None);
            assert_eq!(roster(&db).await[0]["backend"], "antigravity");
            assert_eq!(repo.get(USER, "chat").await.unwrap().unwrap().r#type, "antigravity");
            assert_eq!(
                repo.get_assistant_snapshot(USER, "chat")
                    .await
                    .unwrap()
                    .unwrap()
                    .rules_content,
                "B"
            );
        }
        sqlx::query("UPDATE teams SET agents=json_set(agents,'$[1].name','new sibling name')")
            .execute(db.pool())
            .await
            .unwrap();
        let restarted = SqliteConversationRepository::new(db.pool().clone());
        assert_eq!(
            restarted.interrupted_team_driver_switches().await.unwrap(),
            [(USER.to_owned(), "chat".to_owned())]
        );
        restarted
            .finish_team_driver_switch(USER, "chat", None, true)
            .await
            .unwrap();
        let row = restarted.get(USER, "chat").await.unwrap().unwrap();
        assert_eq!(row.r#type, before.r#type);
        assert_eq!(
            serde_json::from_str::<Value>(&row.extra).unwrap(),
            serde_json::from_str::<Value>(&before.extra).unwrap()
        );
        assert_eq!(native(&db).await, old_anchor);
        assert_eq!(roster(&db).await[0], old_slot);
        assert_eq!(roster(&db).await[1]["name"], "new sibling name");
        assert_eq!(
            serde_json::to_value(restarted.get_assistant_snapshot(USER, "chat").await.unwrap().unwrap()).unwrap(),
            serde_json::to_value(old_snapshot).unwrap()
        );
        restarted
            .finish_team_driver_switch(USER, "chat", None, true)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn completed_switch_keeps_new_identity_and_cannot_replay_old_native_anchor() {
    let (db, repo) = fixture().await;
    let history = aionui_db::models::MessageRow {
        id: "history".into(),
        conversation_id: "chat".into(),
        msg_id: Some("prior".into()),
        r#type: "text".into(),
        content: json!({"content":"old driver output"}).to_string(),
        position: Some("left".into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: 1,
        backend_turn_id: Some("old-turn".into()),
    };
    repo.insert_message(USER, &history).await.unwrap();
    repo.prepare_team_driver_switch(USER, "chat", "req").await.unwrap();
    let ticket = repo.rebind_team_driver(USER, "chat", "req", &target()).await.unwrap();
    assert_eq!(ticket.anchor_epoch, 1);
    assert!(
        repo.finish_team_driver_switch(USER, "chat", Some("other-request"), true)
            .await
            .is_err()
    );
    repo.finish_team_driver_switch(USER, "chat", Some("req"), false)
        .await
        .unwrap();
    repo.finish_team_driver_switch(USER, "chat", None, true).await.unwrap();
    let (agent, id, config) = native(&db).await;
    let visible = repo
        .get_message_by_msg_id(USER, "chat", "prior", "text")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(visible.content, history.content);
    assert_eq!(visible.backend_turn_id, history.backend_turn_id);
    assert!(!visible.hidden);
    assert_eq!(agent, "new-agent");
    assert_eq!(id, None);
    let cfg: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(cfg["runtime"]["config_selections"]["model"], "gemini");
    assert_eq!(roster(&db).await[0]["conversation_id"], "chat");
    assert!(
        !repo
            .get(USER, "chat")
            .await
            .unwrap()
            .unwrap()
            .extra
            .contains("driver_switch")
    );
}

#[tokio::test]
async fn hot_apply_updates_frozen_and_injected_rules_together_with_delivery_but_preserves_anchor() {
    let (db, repo) = fixture().await;
    let anchor = native(&db).await;
    let marker = json!({"sha256":"digest","requested_at_ms":1234});
    let meta = json!({"sha256":"digest","source":"driver_specific","applied_at":1234});
    repo.update_team_assistant_rules(USER, "chat", "B", &meta, Some(&marker))
        .await
        .unwrap();
    let raw = repo.get(USER, "chat").await.unwrap().unwrap().extra;
    let extra: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(extra["custom"], 42);
    assert_eq!(extra["preset_context"], "B");
    assert_eq!(extra["assistant_rules_meta"], meta);
    assert_eq!(
        repo.get_assistant_snapshot(USER, "chat")
            .await
            .unwrap()
            .unwrap()
            .rules_content,
        "B"
    );
    assert_eq!(
        roster(&db).await[0]["context_governance"]["pending_rules_delivery"],
        marker
    );
    assert_eq!(native(&db).await, anchor);
    sqlx::query("UPDATE teams SET agents='[]'")
        .execute(db.pool())
        .await
        .unwrap();
    assert!(
        repo.update_team_assistant_rules(USER, "chat", "C", &meta, Some(&marker))
            .await
            .is_err()
    );
    assert_eq!(
        repo.get_assistant_snapshot(USER, "chat")
            .await
            .unwrap()
            .unwrap()
            .rules_content,
        "B"
    );
    assert_eq!(repo.get(USER, "chat").await.unwrap().unwrap().extra, raw);
}
