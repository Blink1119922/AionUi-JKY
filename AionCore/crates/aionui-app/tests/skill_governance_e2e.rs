use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use std::fs;
use tower::ServiceExt;

async fn call(app: &Router, path: &str, body: Value, expected: u16) -> Value {
    let req = Request::builder()
        .uri(format!("/api/skill-governance/{path}"))
        .method(if path == "overview" { "GET" } else { "POST" })
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, expected, "{path}: {}", String::from_utf8_lossy(&bytes));
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    if expected == 200 {
        assert_eq!(v["success"], true);
        v["data"].clone()
    } else {
        v
    }
}

async fn services_for(root: &tempfile::TempDir) -> aionui_app::AppServices {
    let config = aionui_app::AppConfig {
        data_dir: root.path().into(),
        work_dir: root.path().into(),
        local: true,
        identity_mode: aionui_app::IdentityMode::Local,
        ..Default::default()
    };
    let db = aionui_db::init_database_memory().await.unwrap();
    aionui_app::AppServices::from_config(db, &config).await.unwrap()
}

async fn fixture(root: &tempfile::TempDir) -> (Router, aionui_app::AppServices) {
    let services = services_for(root).await;
    let app = aionui_app::create_router(&services).await.unwrap();
    (app, services)
}

#[tokio::test]
async fn isolated_preview_apply_conflict_rollback() {
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    assert_eq!(call(&app, "overview", Value::Null, 200).await["revision"], 0);
    assert_eq!(
        call(&app, "suggestions/refresh", json!({}), 200).await["status"],
        "isolated_disabled"
    );
    let req = json!({"expectedRevision":0,"action":{"type":"set_config","observationDays":28}});
    assert_eq!(call(&app, "preview", req.clone(), 200).await["revision"], 0);
    assert!(!root.path().join("skill-governance").exists());
    assert_eq!(call(&app, "apply", req.clone(), 200).await["revision"], 1);
    call(&app, "apply", req, 409).await;
    assert_eq!(
        call(&app, "overview", Value::Null, 200).await["settings"]["observationDays"],
        28
    );
    assert_eq!(
        call(&app, "rollback", json!({"expectedRevision":1}), 200).await["revision"],
        2
    );
    assert_eq!(
        call(&app, "overview", Value::Null, 200).await["settings"]["observationDays"],
        21
    );
    let dry = call(
        &app,
        "cold-standby",
        json!({"expectedRevision":2,"skillName":"handoff","action":"archive","dryRun":true}),
        200,
    )
    .await;
    assert!(!dry["blockers"].as_array().unwrap().is_empty());
    s.database.close().await;
}

const USER: &str = "system_default_user";
const DIR: &str = "skill-governance/users/system_default_user";
async fn seed(s: &aionui_app::AppServices, root: &tempfile::TempDir) {
    let pool = s.database.pool();
    sqlx::query("UPDATE assistant_definitions SET default_skills_mode='fixed',default_skill_ids='[]'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO assistant_definitions (id,assistant_id,source,owner_type,name,agent_id,rule_resource_type,default_model_mode,default_model_value,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at) VALUES('seed','governed','builtin','system','Fixture','codex','none','fixed','keep-model','auto','auto','auto',1,1)").execute(pool).await.unwrap();
    sqlx::query("INSERT INTO assistant_overlays(user_id,assistant_definition_id,enabled,created_at,updated_at) VALUES(?,'seed',0,1,1)").bind(USER).execute(pool).await.unwrap();
    for n in ["foo", "bar", "baz"] {
        let path = root.path().join("primary").join(n);
        fs::create_dir_all(&path).unwrap();
        fs::write(
            path.join("SKILL.md"),
            format!("---\nname: {n}\ndescription: test\n---\nsecret content"),
        )
        .unwrap();
        sqlx::query("INSERT INTO skills(id,user_id,name,path,description,source,enabled,created_at,updated_at) VALUES(?,?,?,?,'Test','user',1,1,1)").bind(n).bind(USER).bind(n).bind(path.to_str().unwrap()).execute(pool).await.unwrap();
    }
}
async fn apply(app: &Router, rev: u64, action: Value) -> Value {
    call(app, "apply", json!({"expectedRevision":rev,"action":action}), 200).await
}
fn person(v: &Value) -> &Value {
    v["assistants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["assistantId"] == "governed")
        .unwrap()
}
fn read(path: impl AsRef<std::path::Path>) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}
fn write(path: impl AsRef<std::path::Path>, v: &Value) {
    fs::create_dir_all(path.as_ref().parent().unwrap()).unwrap();
    fs::write(path, v.to_string()).unwrap()
}
fn foo(v: &Value) -> &Value {
    v["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "foo")
        .unwrap()
}

#[tokio::test]
async fn startup_repairs_existing_rows_without_reviving_or_crossing_users() {
    let root = tempfile::tempdir().unwrap();
    let s = services_for(&root).await;
    seed(&s, &root).await;
    let pool = s.database.pool();
    sqlx::query(
        "INSERT INTO users(id,user_type,username,password_hash,status,session_generation,created_at,updated_at)
        VALUES('foreign','local','foreign','hash','active',0,1,1)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE skills SET user_id='foreign' WHERE id='bar'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE skills SET source='builtin', user_id=NULL WHERE id='baz'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO skills(id,name,path,description,source,enabled,created_at,updated_at)
        VALUES('hidden-foo','foo','ignored','hidden','builtin',0,1,1)",
    )
    .execute(pool)
    .await
    .unwrap();
    let app = aionui_app::create_router(&s).await.unwrap();
    let v = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let v = call(&app, "overview", Value::Null, 200).await;
            if v["catalogSync"]["lastRefreshedAt"].is_i64() {
                break v;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(foo(&v)["description"], "test");
    assert_eq!(v["catalogSync"]["refreshedCount"], 1);
    assert_eq!(v["hiddenSkills"], json!([]));
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM skills WHERE id IN ('bar','baz') AND description='Test' AND updated_at=1"
        )
        .fetch_one(pool)
        .await
        .unwrap(),
        2
    );
    for invalid in [
        b"---\nname: foo\n---".as_slice(),
        b"\xff",
        b"---\nname: different\ndescription: oops\n---\n",
    ] {
        fs::write(root.path().join("primary/foo/SKILL.md"), invalid).unwrap();
        assert_eq!(
            call(&app, "suggestions/refresh", json!({}), 200).await["catalogRefreshedCount"],
            0
        );
    }
    assert_eq!(
        foo(&call(&app, "overview", Value::Null, 200).await)["description"],
        "test"
    );
    s.database.close().await;
}

#[tokio::test]
async fn refresh_updates_only_live_owned_descriptions() {
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let pool = s.database.pool();
    sqlx::query("UPDATE skills SET deleted_at=42 WHERE id='bar'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE skills SET enabled=0 WHERE id='baz'")
        .execute(pool)
        .await
        .unwrap();
    let exchange = root.path().join("exchange");
    write(
        root.path().join("skill-governance/config.json"),
        &json!({"exchangeDir":exchange}),
    );
    let lf = "---\nname: foo\ndescription: test\n---\nsecret content";
    fs::write(root.path().join("primary/foo/SKILL.md"), lf.replace('\n', "\r\n")).unwrap();
    assert!(s.skill_paths.builtin_skills_dir.starts_with(root.path()));
    let builtin = s.skill_paths.builtin_skills_dir.join("foo");
    fs::create_dir_all(&builtin).unwrap();
    fs::write(builtin.join("SKILL.md"), lf).unwrap();
    write(
        root.path().join("skill-governance/install.json"),
        &json!({"installId":"legacy","ledgerStartedAt":1}),
    );
    let result = call(&app, "suggestions/refresh", json!({}), 200).await;
    assert_eq!(result["catalogRefreshedCount"], 1);
    let v = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(foo(&v)["description"], "test");
    assert_eq!(v["catalogSync"]["refreshedCount"], 1);
    assert_eq!(v["catalogSync"]["hiddenCount"], 2);
    let export = read(exchange.join("exports/system_default_user.json"));
    assert_eq!(
        export["hiddenSkills"],
        json!([
            {"name":"bar","source":"user","reason":"deleted","isBuiltin":false},
            {"name":"baz","source":"user","reason":"disabled","isBuiltin":false}
        ])
    );
    assert_eq!(v["hiddenSkills"], export["hiddenSkills"]);
    assert_eq!(export["installId"], "legacy");
    assert_eq!(v["ledgerStartedAt"], 1);
    assert_eq!(v["ledgerStartedAt"], export["channelStartedAt"]["showCat"]);
    assert!(export["channelStartedAt"]["protocolBody"].is_i64());
    assert!(export["channelStartedAt"]["nativeSkill"].is_i64());
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(lf));
    assert_eq!(export["builtinSkillHashes"]["foo"], hash);
    assert_eq!(foo(&export)["manifestSha256"], hash);
    assert_eq!(foo(&export)["diskDescriptionMatches"], true);
    assert_eq!(foo(&export)["isAutoInject"], false);
    assert!(!export.to_string().contains("secret content"));
    assert_eq!(v["catalogSync"]["staleCount"], 0);
    assert!(v["catalogSync"]["lastRefreshedAt"].is_i64());
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT COUNT(*) FROM skills WHERE id IN ('foo','bar','baz') AND created_at=1 AND (id='foo' OR (description='Test' AND updated_at=1 AND (deleted_at=42 OR enabled=0)))").fetch_one(pool).await.unwrap(),3);
    assert_eq!(
        call(&app, "suggestions/refresh", json!({}), 200).await["catalogRefreshedCount"],
        0
    );
    s.database.close().await;
}

#[tokio::test]
async fn rework_overview_uses_builtin_default_and_user_overlay() {
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let pool = s.database.pool();
    sqlx::query("UPDATE assistant_definitions SET default_skills_mode='fixed' WHERE id='seed'")
        .execute(pool)
        .await
        .unwrap();
    let (id, assistant): (String, String) = sqlx::query_as(
        "UPDATE assistant_definitions SET default_skills_mode='auto'
         WHERE source='builtin' AND source_ref='word-creator' AND user_id IS NULL RETURNING id,assistant_id",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    for enabled in [false, true] {
        if enabled {
            sqlx::query("INSERT INTO assistant_overlays(user_id,assistant_definition_id,enabled,created_at,updated_at) VALUES(?,?,1,1,1)")
                .bind(USER).bind(&id).execute(pool).await.unwrap();
        }
        let v = call(&app, "overview", Value::Null, 200).await;
        let row = v["assistants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["assistantId"] == assistant)
            .unwrap();
        assert_eq!(row["enabled"], enabled);
        assert_eq!(foo(&v)["usedByAssistantIds"], json!([assistant]));
        assert_eq!(foo(&v)["usedByDisabledAssistantCount"], u64::from(!enabled));
    }
    apply(
        &app,
        0,
        json!({"type":"update_assistants","operations":[{"assistantId":assistant,"mode":"set","skills":[]}]}),
    )
    .await;
    let deleted = sqlx::query("UPDATE assistant_definitions SET deleted_at=1 WHERE user_id=? AND assistant_id=?")
        .bind(USER)
        .bind(&assistant)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(deleted.rows_affected(), 1);
    let hidden = call(&app, "overview", Value::Null, 200).await;
    assert!(
        !hidden["assistants"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["assistantId"] == assistant)
    );
    assert_eq!(foo(&hidden)["usedByAssistantIds"], json!([]));
    s.database.close().await;
}

#[tokio::test]
async fn rework_mixed_suggestions_commit_unattached_skill_and_rollback() {
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let dir = root.path().join(DIR);
    apply(
        &app,
        0,
        json!({"type":"update_assistants","operations":[{"assistantId":"governed","mode":"set","skills":[]}]}),
    )
    .await;
    apply(
        &app,
        1,
        json!({"type":"sync_role","role":"executor","skills":["foo"],"disabledAutoInjectSkills":[]}),
    )
    .await;
    write(
        dir.join("audit-snapshot.json"),
        &json!({
            "generatedAt":chrono::Utc::now().to_rfc3339(),
            "coverage":{"runtimeLedger":true,"memoryComplete":true},
            "skills":{
                "foo":{"status":"ok","memorySessions30d":0,"runtimeSessions30d":0},
                "bar":{"status":"ok","memorySessions30d":1,"runtimeSessions30d":0}
            },
            "suggestions":[
                {"id":"valid","skillName":"foo","action":"demote_to_dormant","reason":"unused_30d"},
                {"id":"expired","skillName":"bar","action":"demote_to_dormant","reason":"unused_30d"}
            ]
        }),
    );
    let before = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(foo(&before)["usedByAssistantIds"], json!([]));
    assert_eq!(before["roleTemplates"]["executor"]["skills"], json!(["foo"]));
    assert_eq!(before["auditSnapshot"]["suggestions"][0]["id"], "valid");
    let action = json!({"type":"apply_suggestions","suggestionIds":["valid","expired"]});
    let result = apply(&app, 2, action.clone()).await;
    assert_eq!(result["revision"], 3);
    assert!(result["backupId"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(result["updatedAssistantIds"], json!([]));
    assert_eq!(result["skippedSuggestions"], json!(["expired"]));
    assert_eq!(read(dir.join("state.json"))["skillTiers"]["foo"], "dormant");
    let after = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(after["revision"], 3);
    assert_eq!(after["lastBackup"]["backupId"], result["backupId"]);
    assert_eq!(foo(&after)["tier"], "dormant");
    assert_eq!(after["roleTemplates"]["executor"]["skills"], json!([]));
    let skipped = apply(&app, 3, action).await;
    assert_eq!(skipped["revision"], 3);
    assert!(skipped["backupId"].is_null());
    assert_eq!(
        call(&app, "rollback", json!({"expectedRevision":3}), 200).await["revision"],
        4
    );
    let restored = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(foo(&restored)["tier"], "role");
    assert_eq!(restored["roleTemplates"], before["roleTemplates"]);
    assert_eq!(restored["auditSnapshot"], before["auditSnapshot"]);
    s.database.close().await;
}

#[tokio::test]
async fn clone_role_overrides_cas_and_crash_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let dir = root.path().join(DIR);
    let a = call(&app, "overview", Value::Null, 200).await;
    assert!(
        person(&a)["effectiveSkills"]
            .as_array()
            .unwrap()
            .contains(&json!("foo"))
    );
    apply(
        &app,
        0,
        json!({"type":"set_config","assistantRoles":{"governed":"executor"}}),
    )
    .await;
    let sync = |skills: Value, mode: &str| json!({"type":"sync_role","role":"executor","skills":skills,"disabledAutoInjectSkills":[],"syncMode":mode});
    let first = sync(json!(["foo"]), "reset_to_template");
    let preview = call(&app, "preview", json!({"expectedRevision":1,"action":first}), 200).await;
    assert_eq!(preview["affectedAssistants"][0]["willCreateClone"], true);
    apply(&app, 1, first).await;
    let backup = read(dir.join("backups/last-apply.json"));
    write(dir.join(".pending-apply.json"), &backup);
    write(dir.join("state.json"), &backup["before"]);
    let recovered = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(recovered["revision"], 2);
    assert_eq!(person(&recovered)["enabled"], false);
    assert!(!dir.join(".pending-apply.json").exists());
    apply(&app,2,json!({"type":"update_assistants","operations":[{"assistantId":"governed","mode":"delta","addSkills":["bar"],"removeSkills":["foo"]}]})).await;
    apply(&app, 3, sync(json!(["foo", "baz"]), "preserve_overrides")).await;
    let a = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(person(&a)["templateDiff"], json!({"added":["bar"],"removed":["foo"]}));
    apply(&app, 4, sync(json!(["foo"]), "reset_to_template")).await;
    let a = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(person(&a)["templateDiff"], json!({"added":[],"removed":[]}));
    sqlx::query("UPDATE assistant_definitions SET default_skill_ids='[]' WHERE assistant_id='governed' AND user_id=?")
        .bind(USER)
        .execute(s.database.pool())
        .await
        .unwrap();
    assert_eq!(
        call(&app, "rollback", json!({"expectedRevision":5}), 409).await["code"],
        "SKILL_GOVERNANCE_UNDO_CONFLICT"
    );
    let undo = call(&app, "rollback", json!({"expectedRevision":5,"force":true}), 200).await;
    assert_eq!(undo["conflicts"], json!(["governed"]));
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT default_model_value FROM assistant_definitions WHERE user_id=? AND assistant_id='governed'"
        )
        .bind(USER)
        .fetch_one(s.database.pool())
        .await
        .unwrap(),
        "keep-model"
    );
    s.database.close().await;
}

#[tokio::test]
async fn concurrent_first_clone_and_batch_abort() {
    use aionui_assistant::service::governance::{SkillChange, SkillSet};
    let root = tempfile::tempdir().unwrap();
    let (_app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let service = aionui_app::build_assistant_state(&s).service;
    let change = SkillChange {
        before: SkillSet {
            mode: "auto".into(),
            ids: vec![],
            disabled: vec![],
        },
        after: SkillSet {
            mode: "fixed".into(),
            ids: vec!["foo".into()],
            disabled: vec![],
        },
    };
    let mut updates =
        std::collections::BTreeMap::from([("governed".into(), change.clone()), ("zzz-missing".into(), change)]);
    assert!(service.batch_apply_skill_sets_in_tx(USER, &updates).await.is_err());
    updates.remove("zzz-missing");
    let pool = s.database.pool();
    // Force a real SQLite UNIQUE violation on the INSERT ... SELECT.
    sqlx::query(
        "CREATE UNIQUE INDEX clone_collision ON assistant_definitions(assistant_id) WHERE assistant_id='governed'",
    )
    .execute(pool)
    .await
    .unwrap();
    assert!(matches!(
        service.batch_apply_skill_sets_in_tx(USER, &updates).await,
        Err(aionui_db::DbError::Conflict(_))
    ));
    sqlx::query("DROP INDEX clone_collision").execute(pool).await.unwrap();
    let (a, b) = tokio::join!(
        service.batch_apply_skill_sets_in_tx(USER, &updates),
        service.batch_apply_skill_sets_in_tx(USER, &updates)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM assistant_definitions WHERE user_id=? AND assistant_id='governed'"
        )
        .bind(USER)
        .fetch_one(s.database.pool())
        .await
        .unwrap(),
        1
    );
    s.database.close().await;
}

#[cfg(windows)]
#[tokio::test]
async fn cold_real_junctions_roundtrip_conflict_and_db_failure() {
    let root = tempfile::tempdir().unwrap();
    let p = root.path();
    let primary = p.join("primary");
    let extra = p.join("extra");
    let targets = ["codex", "claude", "agy", "cli"].map(|s| p.join(s));
    for path in targets.iter().chain([&primary, &extra]) {
        fs::create_dir_all(path).unwrap()
    }
    let manifest = p.join("manifest/dormant-unmounted.json");
    write(
        p.join("skill-governance/config.json"),
        &json!({"hub":{"primaryDir":primary,"extraDir":extra,"cliTargets":targets,"dormantManifestPath":manifest}}),
    );
    let (app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let src = primary.join("foo");
    for t in &targets {
        junction::create(&src, t.join("foo")).unwrap()
    }
    apply(&app, 0, json!({"type":"set_config","skillTiers":{"foo":"dormant"}})).await;
    let archive = json!({"expectedRevision":2,"action":"archive","skillName":"foo"});
    let check = call(
        &app,
        "cold-standby",
        json!({"expectedRevision":1,"action":"archive","skillName":"foo","dryRun":true}),
        200,
    )
    .await;
    assert!(check["blockers"].as_array().unwrap().contains(&json!("STILL_ATTACHED")));
    apply(
        &app,
        1,
        json!({"type":"update_assistants","operations":[{"assistantId":"governed","mode":"set","skills":[]}]}),
    )
    .await;
    // A whole-root junction is not an individual client target.
    let fake = p.join("linked-root");
    junction::create(&primary, &fake).unwrap();
    let config = p.join("skill-governance/config.json");
    let original = read(&config);
    let mut linked = original.clone();
    linked["hub"]["cliTargets"][0] = json!(fake);
    write(&config, &linked);
    let blocked = call(&app, "cold-standby", archive.clone(), 409).await;
    assert!(blocked.to_string().contains("UNSAFE_ROOT"));
    assert!(src.join("SKILL.md").is_file());
    write(&config, &original);
    fs::remove_dir(&fake).unwrap();
    let link = targets[0].join("foo");
    fs::remove_dir(&link).unwrap();
    fs::create_dir(&link).unwrap();
    let blocked = call(&app, "cold-standby", archive.clone(), 409).await;
    assert!(blocked.to_string().contains("CLIENT_CONFLICT"), "{blocked}");
    assert!(src.is_dir());
    fs::remove_dir(&link).unwrap();
    junction::create(&src, &link).unwrap();
    let pool = s.database.pool();
    sqlx::query("CREATE TRIGGER fail_cold BEFORE UPDATE ON skills BEGIN SELECT RAISE(ABORT,'injected'); END")
        .execute(pool)
        .await
        .unwrap();
    call(&app, "cold-standby", archive.clone(), 500).await;
    assert!(src.is_dir());
    assert!(!manifest.exists());
    for t in &targets {
        assert_eq!(
            fs::canonicalize(t.join("foo")).unwrap(),
            fs::canonicalize(&src).unwrap()
        )
    }
    sqlx::query("DROP TRIGGER fail_cold").execute(pool).await.unwrap();
    sqlx::query("UPDATE skills SET description=NULL WHERE id='foo'")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(call(&app, "cold-standby", archive, 200).await["revision"], 3);
    assert!(!src.exists() && extra.join("foo/SKILL.md").is_file());
    for t in &targets {
        assert!(fs::symlink_metadata(t.join("foo")).is_err())
    }
    assert_eq!(read(&manifest)["skills"]["foo"]["archivedBy"], USER);
    let archived = call(&app, "overview", Value::Null, 200).await;
    let item = &archived["dormantExtras"][0];
    assert!(item["archivedAt"].is_i64());
    assert_eq!(
        item,
        &json!({"skillName":"foo","description":"","archivedAt":item["archivedAt"],"extraPath":extra.join("foo")})
    );
    assert!(
        !call(&app, "overview", Value::Null, 200).await["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "foo")
    );
    // A builtin exposed while the custom skill is archived must not block restore.
    sqlx::query("INSERT INTO skills(id,name,path,source,enabled,created_at,updated_at) VALUES('builtin-foo','foo','builtin-foo','builtin',1,1,1)")
        .execute(pool).await.unwrap();
    assert_eq!(
        foo(&call(&app, "overview", Value::Null, 200).await)["source"],
        "builtin"
    );
    assert_eq!(
        call(
            &app,
            "cold-standby",
            json!({"expectedRevision":3,"action":"restore","skillName":"foo"}),
            200
        )
        .await["revision"],
        4
    );
    assert_eq!(read(&manifest)["skills"], json!({}));
    assert_eq!(foo(&call(&app, "overview", Value::Null, 200).await)["source"], "custom");
    for t in &targets {
        assert_eq!(
            fs::canonicalize(t.join("foo")).unwrap(),
            fs::canonicalize(&src).unwrap()
        )
    }
    assert!(
        call(&app, "overview", Value::Null, 200).await["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["name"] == "foo")
    );
    s.database.close().await;
}

#[tokio::test]
async fn successful_show_cat_only_attribute_and_deduplicate() {
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let pool = s.database.pool();
    let conv = "private-conv";
    sqlx::query("INSERT INTO conversations (id,user_id,name,type,extra,status,created_at,updated_at) VALUES(?,?,'test','acp',?,'pending',1,1)").bind(conv).bind(USER).bind(json!({"skills":["foo","missing"],"backend":"codex"}).to_string()).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO conversation_assistant_snapshots(conversation_id,assistant_definition_id,assistant_id,assistant_source,agent_id,default_model_mode,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at) VALUES(?,'seed','governed','builtin','codex','auto','auto','auto','auto',1,1)").bind(conv).execute(pool).await.unwrap();
    let token = s
        .runtime_token_service
        .issue_for_runtime(USER, conv, None)
        .unwrap()
        .token;
    for (path, status) in [
        ("", 200),
        ("/bar", 403),
        ("/missing", 404),
        ("/foo/file?path=../x", 400),
        ("/foo/file?path=absent", 400),
        ("/foo/file?path=.", 500),
        ("/foo", 200),
        ("/foo", 200),
        ("/foo/file?path=SKILL.md", 200),
    ] {
        let req = Request::builder()
            .uri(format!("/api/runtime/skills{path}"))
            .header("x-aionui-user-id", USER)
            .header("x-aionui-conversation-id", conv)
            .header("x-aionui-runtime-token", &token)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), status, "{path}");
    }
    let overview = call(&app, "overview", Value::Null, 200).await;
    let usage = &overview["skills"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "foo")
        .unwrap()["usage30d"];
    assert_eq!(usage["runtimeSessions"], 1);
    assert_eq!(usage["runtimeShowCount"], 2);
    assert_eq!(usage["runtimeCatCount"], 1);
    assert_eq!(usage["runtimeProtocolLoads"], 0);
    assert_eq!(usage["runtimeNativeCalls"], 0);
    assert_eq!(usage["observedActiveDays7d"], 1);
    let ledger = fs::read_dir(root.path().join(DIR).join("usage"))
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().is_some_and(|s| s == "json"))
        .unwrap();
    let data = read(ledger.path());
    let b = &data.as_object().unwrap().values().next().unwrap()["foo"];
    assert_eq!(b["byDriver"]["codex"], 3);
    assert_eq!(b["byAssistant"]["governed"], 3);
    assert!(!data.to_string().contains(conv));
    s.database.close().await;
}

#[cfg(windows)]
#[tokio::test]
async fn audit_rejects_relative_paths_and_linked_exchange_or_exports() {
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    let config = root.path().join("skill-governance/config.json");
    write(&config, &json!({"exchangeDir":"relative"}));
    call(&app, "suggestions/refresh", json!({}), 400).await;
    let sink = root.path().join("sink");
    fs::create_dir(&sink).unwrap();
    for (rev, linked) in [(0, "exchange"), (1, "exports")] {
        let exchange = root.path().join(linked);
        let link = if rev == 0 {
            exchange.clone()
        } else {
            fs::create_dir(&exchange).unwrap();
            exchange.join("exports")
        };
        junction::create(&sink, &link).unwrap();
        write(&config, &json!({"exchangeDir":exchange}));
        call(&app, "suggestions/refresh", json!({}), 400).await;
        apply(&app, rev, json!({"type":"set_config","observationDays":22+rev})).await;
        assert!(fs::read_dir(&sink).unwrap().next().is_none());
        fs::remove_dir(link).unwrap();
    }
    s.database.close().await;
}

#[tokio::test]
async fn audit_exchange_revalidates_coverage_age_and_core() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let (app, s) = fixture(&root).await;
    seed(&s, &root).await;
    let p = root.path();
    let exchange = p.join("exchange");
    write(p.join("skill-governance/config.json"), &json!({"exchangeDir":exchange}));
    apply(&app, 0, json!({"type":"set_config","observationDays":21})).await;
    let export = read(exchange.join("exports/system_default_user.json"));
    assert!(!export.to_string().contains("governed"));
    let path = exchange.join("daily-suggestions.json");
    let mut payload = json!({"windowDays":30,"memoryCoverage":{"complete":true,"gaps":[]},"users":{(USER):{"installId":export["installId"],"exportId":export["exportId"],"runtimeLedgerComplete":true,"skills":{"foo":{"status":"ok","memorySessions30d":0,"runtimeSessions30d":0}},"suggestions":[{"id":"one","skillName":"foo","action":"demote_to_dormant","reason":"unused_30d"}]}}});
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(m) => json!(
                m.iter()
                    .map(|(k, v)| (k, sorted(v)))
                    .collect::<std::collections::BTreeMap<_, _>>()
            ),
            Value::Array(a) => json!(a.iter().map(sorted).collect::<Vec<_>>()),
            _ => v.clone(),
        }
    }
    let report = |id: &str, age: i64, p: &Value| json!({"schemaVersion":1,"producer":"jky-governance-daily","runId":id,"generatedAt":(chrono::Utc::now()-chrono::Duration::days(age)).to_rfc3339(),"payload":p,"payloadSha256":format!("{:x}",Sha256::digest(sorted(p).to_string()))});
    let refresh = "suggestions/refresh";
    write(&path, &report("old", 31, &payload));
    call(&app, refresh, json!({}), 400).await;
    let mut other = payload.clone();
    other["users"][USER]["installId"] = json!("someone-else");
    write(&path, &report("wrong-install", 0, &other));
    call(&app, refresh, json!({}), 400).await;
    fs::write(&path, vec![b' '; 4 * 1024 * 1024 + 1]).unwrap();
    call(&app, refresh, json!({}), 400).await;
    let mut corrupt = report("bad", 0, &payload);
    corrupt["payloadSha256"] = json!("bad");
    write(&path, &corrupt);
    call(&app, refresh, json!({}), 400).await;
    payload["memoryCoverage"]["complete"] = json!(false);
    write(&path, &report("partial", 9, &payload));
    let snap = call(&app, refresh, json!({}), 200).await;
    assert_eq!(snap["auditSnapshot"]["stale"], true);
    assert_eq!(snap["auditSnapshot"]["suggestions"], json!([]));
    payload["memoryCoverage"]["complete"] = json!(true);
    let mut blocked = payload.clone();
    blocked["memoryCoverage"]["observed"] = json!({"listed":3623,"scanned":812});
    blocked["memoryCoverage"]["scannedSessions"] = json!(812);
    let user = &mut blocked["users"][USER];
    user["eligibility"] = json!({"eligible":false,"blockers":["source_blind"],"ledgerReadyAtMs":1800497401035i64});
    user["assets"] = json!({"summary":{"unionCount":76}});
    user["skills"]["foo"] = json!({"status":"ok","memorySessions30d":0,"runtimeSessions30d":0,
        "observedActiveDays7d":3,"memoryActiveDays30d":4,"memoryLastUsedAt":123});
    write(&path, &report("blocked", 1, &blocked));
    let blocked_response = call(&app, refresh, json!({}), 200).await;
    let v = call(&app, "overview", Value::Null, 200).await;
    let snap = &v["auditSnapshot"];
    assert_eq!(snap, &blocked_response["auditSnapshot"]);
    assert_eq!(snap["suggestions"], json!([]));
    assert_eq!(snap["coverage"]["observed"]["listed"], 3623);
    assert_eq!(snap["coverage"]["scannedSessions"], 812);
    assert_eq!(snap["eligibility"]["eligible"], false);
    assert_eq!(snap["assets"]["summary"]["unionCount"], 76);
    assert_eq!(foo(&v)["usage30d"]["observedActiveDays7d"], 3);
    assert_eq!(foo(&v)["usage30d"]["memoryActiveDays30d"], 4);
    assert_eq!(foo(&v)["usage30d"]["memoryLastUsedAt"], 123);
    let mut masked = payload.clone();
    masked["users"][USER]["skills"]["foo"]["memoryActiveDayMask30d"] = json!((1 << 29) | 1);
    write(&path, &report("masked", 1, &masked));
    let masked_response = call(&app, refresh, json!({}), 200).await;
    let v = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(v["auditSnapshot"], masked_response["auditSnapshot"]);
    assert_eq!(v["auditSnapshot"]["suggestions"], json!([]));
    assert_eq!(foo(&v)["usage30d"]["memoryActiveDays30d"], 1);
    assert_eq!(foo(&v)["usage30d"]["observedActiveDays"], 1);
    assert_eq!(foo(&v)["usage30d"]["observedActiveDays7d"], 1);
    write(&path, &report("valid", 0, &payload));
    assert_eq!(
        call(&app, refresh, json!({}), 200).await["auditSnapshot"]["suggestions"][0]["id"],
        "one"
    );
    assert_eq!(call(&app, refresh, json!({}), 200).await["status"], "already_latest");
    let snap_path = p.join(DIR).join("audit-snapshot.json");
    let fresh = read(&snap_path);
    assert_eq!(
        foo(&call(&app, "overview", Value::Null, 200).await)["usage30d"]["status"],
        "ok"
    );
    let mut expired = fresh.clone();
    expired["generatedAt"] = report("old", 31, &payload)["generatedAt"].clone();
    write(&snap_path, &expired);
    let old = call(&app, "overview", Value::Null, 200).await;
    assert_eq!(old["auditSnapshot"]["suggestions"], json!([]));
    assert_eq!(foo(&old)["usage30d"]["status"], "insufficient_data");
    write(&snap_path, &fresh);
    let current = chrono::Utc::now().timestamp_millis();
    sqlx::query("UPDATE skills SET created_at=? WHERE name='foo'")
        .bind(current)
        .execute(s.database.pool())
        .await
        .unwrap();
    assert_eq!(
        call(&app, "overview", Value::Null, 200).await["auditSnapshot"]["suggestions"],
        json!([])
    );
    sqlx::query("UPDATE skills SET created_at=1 WHERE name='foo'")
        .execute(s.database.pool())
        .await
        .unwrap();
    let change = json!({"type":"apply_suggestions","suggestionIds":["one"]});
    assert_eq!(apply(&app, 1, change).await["updatedAssistantIds"], json!(["governed"]));
    let changed = call(&app, "overview", Value::Null, 200).await;
    assert!(
        !person(&changed)["effectiveSkills"]
            .as_array()
            .unwrap()
            .contains(&json!("foo"))
    );
    call(&app, "rollback", json!({"expectedRevision":2}), 200).await;
    apply(&app, 3, json!({"type":"set_config","skillTiers":{"foo":"core"}})).await;
    assert_eq!(
        apply(&app, 4, json!({"type":"apply_suggestions","suggestionIds":["one"]})).await["skippedSuggestions"],
        json!(["one"])
    );
    s.database.close().await;
}
