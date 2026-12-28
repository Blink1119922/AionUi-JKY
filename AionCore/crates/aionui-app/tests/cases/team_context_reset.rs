use super::*;
use aionui_db::{ITeamRepository, SqliteTeamRepository, models::TeamRow};

const TEAM: &str = "reset-team";
const LEAD: &str = "reset-lead";
const WORKER: &str = "reset-worker";

async fn seed_team(app: &App, workspace: &Path) {
    SqliteTeamRepository::new(app.services.database.pool().clone())
        .create_team(&TeamRow {
            id: TEAM.into(),
            user_id: LOCAL_USER.into(),
            name: "Reset acceptance team".into(),
            workspace: workspace.to_string_lossy().into_owned(),
            workspace_mode: "shared".into(),
            agents: json!([
                {"slot_id":"lead","name":"Lead","role":"lead","conversation_id":LEAD,"backend":"antigravity","model":"picked-model"},
                {"slot_id":"worker","name":"Worker","role":"teammate","conversation_id":WORKER,"backend":"antigravity","model":"picked-model"}
            ]).to_string(),
            lead_agent_id: Some("lead".into()),
            session_mode: Some("plan".into()),
            agents_version: "initial".into(),
            created_at: 1,
            updated_at: 1,
            project_id: None,
            folder_id: None,
        })
        .await
        .unwrap();
    for (id, slot, role) in [(LEAD, "lead", "lead"), (WORKER, "worker", "teammate")] {
        app.seed(
            LOCAL_USER,
            id,
            "antigravity",
            json!({
                "workspace": workspace, "backend": "antigravity", "current_model_id": "picked-model",
                "session_mode": "plan", "teamId": TEAM, "teamAgentSlotId": slot, "teamRole": role
            }),
        )
        .await;
    }
}

async fn add_unread(app: &App, slot: &str, id: &str, content: &str, created_at: i64) {
    sqlx::query(
        "INSERT INTO mailbox (id, team_id, to_agent_id, from_agent_id, type, content, read, created_at)
                 VALUES (?, ?, ?, 'fixture-sender', 'message', ?, 0, ?)",
    )
    .bind(id)
    .bind(TEAM)
    .bind(slot)
    .bind(content)
    .bind(created_at)
    .execute(app.services.database.pool())
    .await
    .unwrap();
}

async fn read_flag(app: &App, id: &str) -> bool {
    sqlx::query_scalar("SELECT read FROM mailbox WHERE id = ?")
        .bind(id)
        .fetch_one(app.services.database.pool())
        .await
        .unwrap()
}

async fn slot_snapshot(app: &App, slot: &str) -> Value {
    let team = assert_response(
        &app.router,
        request("GET", &format!("/api/teams/{TEAM}"), "", None),
        StatusCode::OK,
    )
    .await;
    team["data"]["assistants"]
        .as_array()
        .unwrap()
        .iter()
        .find(|seat| seat["slot_id"] == slot)
        .unwrap()
        .clone()
}

fn team_op(slot: &str, name: &str, body: &str) -> Request<Body> {
    request(
        "POST",
        &format!("/api/teams/{TEAM}/agents/{slot}/context/{name}"),
        body,
        None,
    )
}

#[tokio::test]
async fn local_team_context_writes_reject_non_loopback_and_mixed_credentials_before_json() {
    let app = App::new(IdentityMode::Local, false).await;
    let workspace = app.dir.path().join("team-workspace");
    app.file(&workspace, "handoff.md");
    seed_team(&app, &workspace).await;
    let jwt = app.services.jwt_service.sign(LOCAL_USER, "fixture").unwrap();
    for (slot, operation) in [
        ("worker", "reset"),
        ("lead", "self-reset"),
        ("worker", "handoff/retry"),
        ("worker", "handoff/skip"),
    ] {
        let mut remote = team_op(slot, operation, "invalid json");
        remote
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 17], 54321))));
        assert_eq!(
            assert_response(&app.router, remote, StatusCode::FORBIDDEN).await["code"],
            "helper_forbidden_on_owner_route"
        );
        for (name, value) in [
            ("authorization", format!("Bearer {jwt}")),
            ("cookie", format!("{}={jwt}", aionui_common::constants::COOKIE_NAME)),
        ] {
            let mut mixed = team_op(slot, operation, "invalid json");
            mixed
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))));
            mixed.headers_mut().insert(name, value.parse().unwrap());
            mixed
                .headers_mut()
                .insert("x-aionui-runtime-token", "runtime-placeholder".parse().unwrap());
            assert_eq!(
                assert_response(&app.router, mixed, StatusCode::FORBIDDEN).await["code"],
                "helper_forbidden_on_owner_route"
            );
        }
    }
    for id in [LEAD, WORKER] {
        assert_eq!(app.anchor(LOCAL_USER, id).await.session_id.as_deref(), Some(OLD_ID));
    }
}

async fn team_context(app: &App, slot: &str, name: &str, body: Value, status: StatusCode) -> Value {
    assert_response(&app.router, team_op(slot, name, &body.to_string()), status).await
}

async fn wait_for_mailbox_reads(app: &App, ids: &[&str]) {
    timeout(WAIT, async {
        loop {
            let mut all_read = true;
            for id in ids {
                all_read &= read_flag(app, id).await;
            }
            if all_read {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("queued mailbox messages were not consumed");
}

async fn stop_team(app: &App) {
    assert_response(
        &app.router,
        request("DELETE", &format!("/api/teams/{TEAM}/session"), "", None),
        StatusCode::OK,
    )
    .await;
    app.services.worker_task_manager.clear().await;
}

#[tokio::test]
async fn team_reset_confirms_short_line_without_embedding_it_in_the_prompt() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-workspace");
        let file = app.file(&workspace, "handoff.md");
        let line = "交接-42";
        std::fs::write(&file, format!("# Handoff\n{line}\n")).unwrap();
        seed_team(&app, &workspace).await;
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Confirmation(line.into()));
        let result = team_context(&app, "lead", "self-reset", json!({"handoff_path":file}), StatusCode::OK).await;
        {
            let prompts = app.script.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 1);
            assert!(prompts[0].1.contains("HANDOFF_CONFIRMATION:"));
            assert!(!prompts[0].1.contains(line));
        }
        assert_eq!(result["data"]["handoff_state"], "version_read");
        stop_team(&app).await;
    })
    .await
    .expect("team handoff confirmation");
}

#[tokio::test]
async fn team_reset_handoff_keeps_cold_mailbox_behind_the_first_turn_in_both_transports() {
    timeout(APP_TEST_TIMEOUT, async {
        for (legacy, slot, conversation, operation) in [
            (false, "lead", LEAD, "self-reset"),
            (true, "worker", WORKER, "reset"),
        ] {
            let app = App::new(IdentityMode::Local, legacy).await;
            let workspace = app.dir.path().join("team-workspace");
            let file = app.file(&workspace, "handoff.md");
            seed_team(&app, &workspace).await;
            if legacy {
                assert_response(&app.router, request("POST", &format!("/api/teams/{TEAM}/session"), "", None), StatusCode::OK).await;
                assert_eq!(slot_snapshot(&app, slot).await["context_reset"]["availability"], "dormant");
            } else {
                let lead = slot_snapshot(&app, slot).await;
                assert_eq!(lead["context_reset"]["availability"], "leader_not_targetable");
                assert_eq!(lead["leader_context_reset"], json!({"supported":true,"availability":"session_stopped"}));
                assert_eq!(team_context(&app, slot, "reset", json!({}), StatusCode::UNPROCESSABLE_ENTITY).await["code"],
                    "TEAM_CONTEXT_RESET_LEADER_NOT_TARGETABLE");
            }
            add_unread(&app, slot, "old-mail", "older preserved business message", 10).await;
            let (entered, building) = oneshot::channel();
            let (release, wait_for_release) = oneshot::channel();
            *app.script.team_build_pause.lock().unwrap() = Some(TeamBuildPause {
                conversation_id: conversation.into(), entered, release: wait_for_release,
            });
            let (turn_entered, turn_started) = oneshot::channel();
            let (finish, wait_for_finish) = oneshot::channel();
            app.script.replies.lock().unwrap().push_back(Reply::Pause(None, turn_entered, wait_for_finish));
            let body = json!({"handoff_path":file,"idempotency_key":"initial-reset"});
            let router = app.router.clone();
            let reset = tokio::spawn(async move {
                assert_response(&router, team_op(slot, operation, &body.to_string()), StatusCode::OK).await
            });
            timeout(WAIT, building).await.unwrap().unwrap();
            assert_eq!(app.anchor(LOCAL_USER, conversation).await.session_id, None);
            assert!(app.script.prompts.lock().unwrap().is_empty());
            if legacy {
                assert_response(&app.router, request("POST", &format!("/api/teams/{TEAM}/agents/{slot}/messages"),
                    r#"{"content":"newer directed business message"}"#, None), StatusCode::OK).await;
            } else {
                add_unread(&app, slot, "new-mail", "newer preserved business message", 20).await;
            }
            release.send(()).unwrap();
            timeout(WAIT, turn_started).await.unwrap().unwrap();
            let prompts = app.script.prompts.lock().unwrap().clone();
            assert_eq!(prompts.len(), 1, "only the handoff can acquire the slot");
            assert!(prompts[0].1.contains("Context handoff."));
            assert!(!prompts[0].1.contains("business message"));
            assert!(!read_flag(&app, "old-mail").await);
            finish.send(()).unwrap();
            let receipt = reset.await.unwrap()["data"].clone();
            assert_eq!(receipt["binding_state"], "backend_bound");
            assert_eq!(receipt["handoff_state"], "pending_probe_confirmation");
            assert_eq!(receipt["preserved_unread_count"], 2);
            let new_id = receipt["new_backend_session_id"].as_str().unwrap();
            assert_ne!(new_id, OLD_ID);
            assert_eq!(app.anchor(LOCAL_USER, conversation).await.session_id.as_deref(), Some(new_id));
            assert!(app.script.builds.lock().unwrap().contains(&(None, Some("plan".into()))));
            assert_eq!(slot_snapshot(&app, slot).await["context_reset_state"], receipt_without_legacy_fields(&receipt));
            assert!(!read_flag(&app, "old-mail").await);
            assert_eq!(app.script.prompts.lock().unwrap().len(), 1);
            let new_mail_id = if legacy {
                sqlx::query_scalar::<_, String>("SELECT id FROM mailbox WHERE team_id = ? AND to_agent_id = ? AND content = 'newer directed business message'")
                    .bind(TEAM).bind(slot).fetch_one(app.services.database.pool()).await.unwrap()
            } else {
                "new-mail".to_owned()
            };
            assert!(!read_flag(&app, &new_mail_id).await);
            if legacy {
                let skipped = team_context(&app, slot, "handoff/skip", json!({"idempotency_key":"skip"}), StatusCode::OK).await;
                assert_eq!(skipped["data"]["handoff_state"], "skipped");
                assert_eq!(skipped["data"]["new_backend_session_id"], new_id);
            } else {
                app.script.replies.lock().unwrap().push_back(Reply::Read(file.clone()));
                let retry = json!({"idempotency_key":"retry"});
                let read = team_context(&app, slot, "handoff/retry", retry.clone(), StatusCode::OK).await;
                assert_eq!(read["data"]["handoff_state"], "version_read");
                assert_eq!(read["data"]["new_backend_session_id"], new_id);
                assert_eq!(team_context(&app, slot, "handoff/retry", retry, StatusCode::OK).await["data"], read["data"]);
            }
            wait_for_mailbox_reads(&app, &["old-mail", &new_mail_id]).await;
            let prompts = app.script.prompts.lock().unwrap().clone();
            let delivered = prompts.iter().filter(|(id, prompt)| id == new_id && prompt.contains("business message"))
                .map(|(_, prompt)| prompt).collect::<Vec<_>>();
            if legacy {
                assert_eq!(delivered.len(), 2);
                assert!(delivered[0].contains("newer directed business message"));
                assert!(delivered[1].contains("older preserved business message"));
            } else {
                let prompt = delivered[0];
                assert!(prompt.find("older preserved business message").unwrap() < prompt.find("newer preserved business message").unwrap());
            }
            stop_team(&app).await;
        }
    }).await.expect("team context reset acceptance");
}

fn receipt_without_legacy_fields(receipt: &Value) -> Value {
    let mut receipt = receipt.as_object().unwrap().clone();
    receipt.remove("reset_status");
    Value::Object(receipt)
}

#[tokio::test]
async fn team_reset_failed_attach_is_recoverable_from_owner_runtime_repair_without_a_second_clear() {
    timeout(APP_TEST_TIMEOUT, async {
        for (slot, id, operation, repair_suffix) in [
            ("worker", WORKER, "reset", "agents/worker/attach"),
            ("lead", LEAD, "self-reset", "session"),
        ] {
            let app = App::new(IdentityMode::Local, false).await;
            let workspace = app.dir.path().join("team-workspace");
            let file = app.file(&workspace, "handoff.md");
            seed_team(&app, &workspace).await;
            if slot == "worker" {
                assert_response(
                    &app.router,
                    request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
                    StatusCode::OK,
                )
                .await;
            }
            add_unread(&app, slot, "old-mail", "preserved after attach failure", 10).await;
            app.script.fail_next_build.store(true, Ordering::Relaxed);
            team_context(
                &app,
                slot,
                operation,
                json!({"handoff_path":file,"idempotency_key":"owner-reset"}),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .await;
            let failed = slot_snapshot(&app, slot).await["context_reset_state"].clone();
            assert_eq!(failed["binding_state"], "anchor_cleared_awaiting_first_turn");
            assert_eq!(failed["handoff_state"], "failed_awaiting_retry");
            assert_eq!(failed["failure_reason"], "Could not attach the new context.");
            assert!(!read_flag(&app, "old-mail").await);
            let cleared = app.anchor(LOCAL_USER, id).await;
            assert!(cleared.session_id.is_none());
            assert_eq!(
                AcpAnchorControl::decode(&cleared.session_config).unwrap().anchor_epoch,
                1
            );

            let repair_path = format!("/api/teams/{TEAM}/{repair_suffix}");
            let loopback = SocketAddr::from(([127, 0, 0, 1], 54321));
            let non_loopback = SocketAddr::from(([192, 0, 2, 17], 54321));
            for (peer, helper) in [(non_loopback, false), (loopback, true)] {
                let mut denied = request("POST", &repair_path, "", None);
                denied.extensions_mut().insert(ConnectInfo(peer));
                if helper {
                    denied
                        .headers_mut()
                        .insert("x-aionui-runtime-token", "runtime-placeholder".parse().unwrap());
                }
                let reply = assert_response(&app.router, denied, StatusCode::FORBIDDEN).await;
                assert_eq!(reply["code"], "helper_forbidden_on_owner_route");
                assert_eq!(slot_snapshot(&app, slot).await["context_reset_state"], failed);
                let still_cleared = app.anchor(LOCAL_USER, id).await;
                assert_eq!(still_cleared.session_id, cleared.session_id);
                assert_eq!(still_cleared.session_config, cleared.session_config);
                assert!(!read_flag(&app, "old-mail").await);
                assert!(app.script.prompts.lock().unwrap().is_empty());
            }

            app.script.replies.lock().unwrap().push_back(Reply::Read(file));
            let mut owner = request("POST", &repair_path, "", None);
            owner.extensions_mut().insert(ConnectInfo(loopback));
            assert_response(&app.router, owner, StatusCode::OK).await;
            let recovered = slot_snapshot(&app, slot).await["context_reset_state"].clone();
            assert_eq!(recovered["request_id"], "owner-reset");
            assert_eq!(recovered["handoff_state"], "version_read");
            assert!(recovered["failure_reason"].is_null());
            let attached = app.anchor(LOCAL_USER, id).await;
            assert_eq!(
                attached.session_id.as_deref(),
                recovered["new_backend_session_id"].as_str()
            );
            assert_eq!(
                AcpAnchorControl::decode(&attached.session_config).unwrap().anchor_epoch,
                1
            );
            wait_for_mailbox_reads(&app, &["old-mail"]).await;
            stop_team(&app).await;
        }
    })
    .await
    .expect("team runtime repair continued the owner reset");
}

fn tool_request(conversation: &str, token: &str, tool: &str, arguments: Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/runtime/team-tools/call")
        .header("content-type", "application/json")
        .header("x-aionui-user-id", LOCAL_USER)
        .header("x-aionui-conversation-id", conversation)
        .header("x-aionui-runtime-token", token)
        .body(Body::from(json!({"tool":tool,"arguments":arguments}).to_string()))
        .unwrap()
}

#[tokio::test]
async fn team_reset_live_leader_tool_uses_its_workspace_and_returns_the_same_receipt() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, true).await;
        let workspace = app.dir.path().join("team-workspace");
        let file = app.file(&workspace, "handoff.md");
        let restricted = workspace.join("lead-scope");
        std::fs::create_dir(&restricted).unwrap();
        seed_team(&app, &workspace).await;
        sqlx::query("UPDATE conversations SET extra = json_set(extra, '$.workspace', ?) WHERE id = ?")
            .bind(restricted.to_str().unwrap())
            .bind(LEAD)
            .execute(app.services.database.pool())
            .await
            .unwrap();
        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;
        let active_leader = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, LEAD, Some(TEAM))
            .unwrap();
        let leader_target = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &active_leader.token,
                "team_clear_agent_context",
                json!({"slot_id":"lead"}),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert_eq!(
            leader_target["error"]["details"]["code"],
            "TEAM_CONTEXT_RESET_LEADER_NOT_TARGETABLE"
        );
        let denied = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &active_leader.token,
                "team_clear_agent_context",
                json!({"slot_id":"worker","handoff_path":file}),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert_eq!(denied["error"]["details"]["code"], "handoff_path_outside_allowed_roots");
        assert_eq!(app.anchor(LOCAL_USER, WORKER).await.session_id.as_deref(), Some(OLD_ID));
        let owner = team_context(
            &app,
            "worker",
            "reset",
            json!({"handoff_path":file,"idempotency_key":"owner-file"}),
            StatusCode::OK,
        )
        .await;
        let denied_retry = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &active_leader.token,
                "team_retry_agent_handoff",
                json!({"slot_id":"worker"}),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert_eq!(
            denied_retry["error"]["details"]["code"],
            "handoff_path_outside_allowed_roots"
        );
        assert_eq!(
            slot_snapshot(&app, "worker").await["context_reset_state"]["handoff_state"],
            "pending_probe_confirmation"
        );
        assert_eq!(
            app.anchor(LOCAL_USER, WORKER).await.session_id.as_deref(),
            owner["data"]["new_backend_session_id"].as_str()
        );
        team_context(&app, "worker", "handoff/skip", json!({}), StatusCode::OK).await;
        let inside = app.file(&restricted, "handoff.md");
        let args = json!({"slot_id":"worker","handoff_path":inside,"idempotency_key":"leader-reset"});
        let result = assert_response(
            &app.router,
            tool_request(LEAD, &active_leader.token, "team_clear_agent_context", args.clone()),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(result["handoff_state"], "pending_probe_confirmation");
        let desktop = team_context(
            &app,
            "worker",
            "reset",
            json!({
                "handoff_path":inside,"idempotency_key":"leader-reset"
            }),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        for (key, expected) in desktop.as_object().unwrap() {
            assert_eq!(&result[key], expected, "{key}");
        }
        let worker = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, WORKER, Some(TEAM))
            .unwrap();
        assert_response(
            &app.router,
            tool_request(
                WORKER,
                &worker.token,
                "team_retry_agent_handoff",
                json!({"slot_id":"worker"}),
            ),
            StatusCode::FORBIDDEN,
        )
        .await;
        app.script.replies.lock().unwrap().push_back(Reply::Read(inside));
        let read = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &active_leader.token,
                "team_retry_agent_handoff",
                json!({"slot_id":"worker","idempotency_key":"leader-retry"}),
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(read["data"]["handoff_state"], "version_read");
        assert_eq!(read["data"]["new_backend_session_id"], result["new_backend_session_id"]);
        stop_team(&app).await;
    })
    .await
    .expect("live team lead identity and handoff projection");
}

#[tokio::test]
async fn team_reset_same_key_rechecks_the_active_leaders_workspace_before_recovery() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-workspace");
        let file = app.file(&workspace, "handoff.md");
        let restricted = workspace.join("lead-scope");
        std::fs::create_dir(&restricted).unwrap();
        seed_team(&app, &workspace).await;
        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;
        add_unread(&app, "worker", "old-mail", "preserved across scope rejection", 10).await;
        app.script.fail_next_build.store(true, Ordering::Relaxed);
        team_context(
            &app,
            "worker",
            "reset",
            json!({"handoff_path":file,"idempotency_key":"owner-reset"}),
            StatusCode::INTERNAL_SERVER_ERROR,
        )
        .await;
        let failed = slot_snapshot(&app, "worker").await["context_reset_state"].clone();
        assert_eq!(failed["request_id"], "owner-reset");
        assert_eq!(failed["binding_state"], "anchor_cleared_awaiting_first_turn");
        assert_eq!(failed["handoff_state"], "failed_awaiting_retry");
        let cleared = app.anchor(LOCAL_USER, WORKER).await;
        let before_recovery = AcpAnchorControl::decode(&cleared.session_config).unwrap();
        assert_eq!(before_recovery.anchor_epoch, 1);

        sqlx::query("UPDATE conversations SET extra = json_set(extra, '$.workspace', ?) WHERE id = ?")
            .bind(restricted.to_str().unwrap())
            .bind(LEAD)
            .execute(app.services.database.pool())
            .await
            .unwrap();
        let leader = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, LEAD, Some(TEAM))
            .unwrap();
        let denied = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &leader.token,
                "team_clear_agent_context",
                json!({"slot_id":"worker","idempotency_key":"owner-reset"}),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert_eq!(denied["error"]["details"]["code"], "handoff_path_outside_allowed_roots");
        assert_eq!(slot_snapshot(&app, "worker").await["context_reset_state"], failed);
        let still_cleared = app.anchor(LOCAL_USER, WORKER).await;
        assert!(still_cleared.session_id.is_none());
        assert_eq!(still_cleared.session_config, cleared.session_config);
        assert!(!read_flag(&app, "old-mail").await);
        assert!(app.script.prompts.lock().unwrap().is_empty());
        let competing = team_context(
            &app,
            "worker",
            "reset",
            json!({"idempotency_key":"competing-reset"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(competing["code"], "TEAM_MEMBER_BUSY");

        app.script.replies.lock().unwrap().push_back(Reply::Read(file));
        let resumed = team_context(
            &app,
            "worker",
            "reset",
            json!({"idempotency_key":"owner-reset"}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(resumed["data"]["request_id"], "owner-reset");
        assert_eq!(resumed["data"]["handoff_state"], "version_read");
        let attached = app.anchor(LOCAL_USER, WORKER).await;
        assert_eq!(
            attached.session_id.as_deref(),
            resumed["data"]["new_backend_session_id"].as_str()
        );
        let control = AcpAnchorControl::decode(&attached.session_config).unwrap();
        assert_eq!(control.anchor_epoch, before_recovery.anchor_epoch);
        assert!(control.active_attach_attempt > before_recovery.active_attach_attempt);
        wait_for_mailbox_reads(&app, &["old-mail"]).await;
        stop_team(&app).await;
    })
    .await
    .expect("same-key recovery must recheck the caller workspace");
}

#[tokio::test]
async fn team_reset_rejects_retired_recovery_keys_in_a_new_round() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-workspace");
        let file = app.file(&workspace, "handoff.md");
        seed_team(&app, &workspace).await;
        let first = team_context(
            &app,
            "worker",
            "reset",
            json!({
                "handoff_path":file,"idempotency_key":"first"
            }),
            StatusCode::OK,
        )
        .await;
        team_context(
            &app,
            "worker",
            "handoff/skip",
            json!({"idempotency_key":"old-skip"}),
            StatusCode::OK,
        )
        .await;
        let second = team_context(
            &app,
            "worker",
            "reset",
            json!({
                "handoff_path":file,"idempotency_key":"second"
            }),
            StatusCode::OK,
        )
        .await;
        assert_eq!(first["data"]["boot_generation"], second["data"]["boot_generation"]);
        assert!(second["data"]["state_version"].as_u64().unwrap() > first["data"]["state_version"].as_u64().unwrap());
        let returned = team_context(
            &app,
            "worker",
            "handoff/skip",
            json!({"idempotency_key":"old-skip"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(returned["code"], "TEAM_CONTEXT_HANDOFF_NOT_PENDING");
        assert_eq!(
            slot_snapshot(&app, "worker").await["context_reset_state"]["handoff_state"],
            "pending_probe_confirmation"
        );
        stop_team(&app).await;
        assert!(slot_snapshot(&app, "worker").await["context_reset_state"].is_null());
        let settled_session = team_context(
            &app,
            "worker",
            "reset",
            json!({"handoff_path":file,"idempotency_key":"second"}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(settled_session["data"]["handoff_state"], "none");
        assert_eq!(
            settled_session["data"]["new_backend_session_id"],
            second["data"]["new_backend_session_id"]
        );
    })
    .await
    .expect("retired team handoff keys");
}

#[tokio::test]
async fn team_reset_handoff_guards_file_and_can_replace_it_on_the_same_bound_session() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-workspace");
        let file = app.file(&workspace, "handoff.md");
        let outside = app.file(app.dir.path(), "outside.md");
        let sensitive = app.file(&workspace, ".env.private");
        let linked = app.file(&workspace, "shared.md");
        std::fs::hard_link(&linked, workspace.join("hard-link.md")).unwrap();
        seed_team(&app, &workspace).await;
        for (path, code) in [
            (outside, "handoff_path_outside_allowed_roots"),
            (sensitive, "handoff_sensitive_path"),
            (linked, "handoff_multiple_links"),
        ] {
            assert_eq!(
                team_context(
                    &app,
                    "worker",
                    "reset",
                    json!({"handoff_path":path}),
                    StatusCode::UNPROCESSABLE_ENTITY
                )
                .await["code"],
                code
            );
            assert_eq!(app.anchor(LOCAL_USER, WORKER).await.session_id.as_deref(), Some(OLD_ID));
        }
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Change(file.clone()));
        let reset = json!({"handoff_path":file,"idempotency_key":"round-one"});
        let failed = team_context(&app, "worker", "reset", reset.clone(), StatusCode::OK).await["data"].clone();
        assert_eq!(failed["handoff_state"], "failed_awaiting_retry");
        assert!(!failed["failure_reason"].as_str().unwrap().is_empty());
        let new_id = failed["new_backend_session_id"].as_str().unwrap();
        assert_eq!(
            team_context(&app, "worker", "reset", reset, StatusCode::OK).await["data"],
            failed
        );
        let replacement = app.file(&workspace, "replacement.md");
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Deny(replacement.clone()));
        let denied = team_context(
            &app,
            "worker",
            "handoff/retry",
            json!({"handoff_path":replacement,"idempotency_key":"denied"}),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(denied["handoff_state"], "failed_awaiting_retry");
        assert!(!denied["failure_reason"].as_str().unwrap().is_empty());
        assert_eq!(denied["new_backend_session_id"], new_id);
        app.script.replies.lock().unwrap().push_back(Reply::Disconnect);
        let interrupted = team_context(
            &app,
            "worker",
            "handoff/retry",
            json!({"idempotency_key":"interrupted"}),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(interrupted["handoff_state"], "failed_awaiting_retry");
        assert_eq!(
            interrupted["failure_reason"],
            "The agent disconnected during the handoff."
        );
        assert_eq!(interrupted["new_backend_session_id"], new_id);
        app.script.replies.lock().unwrap().push_back(Reply::Read(replacement));
        let recovered = team_context(
            &app,
            "worker",
            "handoff/retry",
            json!({"idempotency_key":"read"}),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(recovered["handoff_state"], "version_read");
        assert_eq!(recovered["new_backend_session_id"], new_id);
        assert!(recovered["state_version"].as_u64().unwrap() > failed["state_version"].as_u64().unwrap());
        let bound = app.anchor(LOCAL_USER, WORKER).await;
        assert_eq!(bound.session_id.as_deref(), Some(new_id));
        assert_eq!(AcpAnchorControl::decode(&bound.session_config).unwrap().anchor_epoch, 1);
        stop_team(&app).await;
    })
    .await
    .expect("team context handoff same-ID recovery");
}

#[tokio::test]
async fn team_reset_same_key_resumes_after_the_http_client_disconnects_and_attach_fails() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-workspace");
        let file = app.file(&workspace, "handoff.md");
        seed_team(&app, &workspace).await;
        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;
        let (entered, building) = oneshot::channel();
        let (release, wait_for_release) = oneshot::channel();
        *app.script.team_build_pause.lock().unwrap() = Some(TeamBuildPause {
            conversation_id: WORKER.into(),
            entered,
            release: wait_for_release,
        });
        let reset = json!({"handoff_path":file,"idempotency_key":"detached-reset"});
        let router = app.router.clone();
        let body = reset.to_string();
        let pending = tokio::spawn(async move { router.oneshot(team_op("worker", "reset", &body)).await });
        timeout(WAIT, building).await.unwrap().unwrap();
        let cleared = app.anchor(LOCAL_USER, WORKER).await;
        assert_eq!(cleared.session_id, None);
        let control = AcpAnchorControl::decode(&cleared.session_config).unwrap();
        assert_eq!(control.anchor_epoch, 1);
        let in_flight = team_context(&app, "worker", "reset", reset.clone(), StatusCode::CONFLICT).await;
        assert_eq!(in_flight["code"], "IDEMPOTENCY_IN_FLIGHT_BUSY");
        pending.abort();
        app.script.fail_next_build.store(true, Ordering::Relaxed);
        release.send(()).unwrap();
        timeout(WAIT, async {
            loop {
                if slot_snapshot(&app, "worker").await["context_reset_state"]["handoff_state"]
                    == "failed_awaiting_retry"
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("detached reset did not reach its failure receipt");
        // Receipt is visible while the original driver's final notice is still
        // being written. Wait for its operation permit before retrying the key.
        let result = timeout(WAIT, async {
            app.script.replies.lock().unwrap().push_back(Reply::Read(file));
            loop {
                let response = app
                    .router
                    .clone()
                    .oneshot(team_op("worker", "reset", &reset.to_string()))
                    .await
                    .unwrap();
                let status = response.status();
                let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
                let value: Value = serde_json::from_slice(&body).unwrap();
                if status == StatusCode::CONFLICT && value["code"] == "IDEMPOTENCY_IN_FLIGHT_BUSY" {
                    tokio::task::yield_now().await;
                    continue;
                }
                assert_eq!(status, StatusCode::OK, "{value}");
                break value["data"].clone();
            }
        })
        .await
        .unwrap();
        assert_eq!(result["request_id"], "detached-reset");
        assert_eq!(result["handoff_state"], "version_read");
        let bound = app.anchor(LOCAL_USER, WORKER).await;
        assert_eq!(bound.session_id.as_deref(), result["new_backend_session_id"].as_str());
        let resumed = AcpAnchorControl::decode(&bound.session_config).unwrap();
        assert_eq!(resumed.anchor_epoch, control.anchor_epoch);
        assert!(resumed.active_attach_attempt > control.active_attach_attempt);
        stop_team(&app).await;
    })
    .await
    .expect("same-key continuation after transport disconnect");
}

#[tokio::test]
async fn team_reset_ack_failure_holds_the_old_anchor_until_the_mailbox_write_succeeds() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-workspace");
        app.file(&workspace, "handoff.md");
        seed_team(&app, &workspace).await;
        let pool = app.services.database.pool();
        sqlx::query(
            "CREATE TRIGGER test_reject_mailbox_ack BEFORE UPDATE OF read ON mailbox
                     WHEN OLD.team_id = 'reset-team' AND OLD.to_agent_id = 'worker'
                     BEGIN SELECT RAISE(ABORT, 'test mark-read failure'); END",
        )
        .execute(pool)
        .await
        .unwrap();
        assert_response(
            &app.router,
            request(
                "POST",
                &format!("/api/teams/{TEAM}/agents/worker/messages"),
                r#"{"content":"consume exactly once"}"#,
                None,
            ),
            StatusCode::OK,
        )
        .await;
        let id = sqlx::query_scalar::<_, String>(
            "SELECT id FROM mailbox WHERE team_id = ? AND content = 'consume exactly once'",
        )
        .bind(TEAM)
        .fetch_one(pool)
        .await
        .unwrap();
        timeout(WAIT, async {
            loop {
                let seen = app
                    .script
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, prompt)| prompt.contains("consume exactly once"));
                if seen
                    && app
                        .services
                        .worker_task_manager
                        .get_task(WORKER)
                        .is_some_and(|agent| agent.status() == Some(aionui_common::ConversationStatus::Finished))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!read_flag(&app, &id).await);
        let error = team_context(&app, "worker", "reset", json!({}), StatusCode::CONFLICT).await;
        assert_eq!(error["code"], "TEAM_MEMBER_BUSY");
        assert_eq!(app.anchor(LOCAL_USER, WORKER).await.session_id.as_deref(), Some(OLD_ID));
        sqlx::query("DROP TRIGGER test_reject_mailbox_ack")
            .execute(pool)
            .await
            .unwrap();
        wait_for_mailbox_reads(&app, &[&id]).await;
        assert_eq!(
            app.script
                .prompts
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, prompt)| prompt.contains("consume exactly once"))
                .count(),
            1
        );
        stop_team(&app).await;
    })
    .await
    .expect("old-turn ack failure and retry");
}

#[tokio::test]
async fn team_reset_legacy_rejects_unsupported_saved_config_and_keeps_the_persisted_anchor() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, true).await;
        let workspace = app.dir.path().join("team-workspace");
        app.file(&workspace, "handoff.md");
        seed_team(&app, &workspace).await;
        let anchor = app.anchor(LOCAL_USER, WORKER).await;
        let control = AcpAnchorControl::decode(&anchor.session_config).unwrap();
        let ticket = control.ticket(anchor.session_id);
        assert!(
            app.anchors
                .compare_and_swap_anchor_for_user(
                    LOCAL_USER,
                    WORKER,
                    &ticket,
                    AcpAnchorWrite::SaveRuntime(aionui_db::SaveRuntimeStateParams {
                        config_selection: Some(("thought_level", "high")),
                        ..Default::default()
                    })
                )
                .await
                .unwrap()
        );
        let before = app.anchor(LOCAL_USER, WORKER).await;
        let reply = team_context(&app, "worker", "reset", json!({}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(reply["code"], "legacy_fallback_unsupported_config");
        let after = app.anchor(LOCAL_USER, WORKER).await;
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.session_config, before.session_config);
        assert!(app.script.builds.lock().unwrap().is_empty());
    })
    .await
    .expect("Legacy pre-clear configuration guard");
}

#[tokio::test]
async fn team_reset_rejects_a_corrupt_assistant_rule_before_stopping_the_existing_agent() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-workspace");
        app.file(&workspace, "handoff.md");
        seed_team(&app, &workspace).await;
        let pool = app.services.database.pool();
        sqlx::query("INSERT INTO assistant_definitions
            (id, user_id, assistant_id, source, owner_type, name, agent_id, rule_resource_type,
             default_model_mode, default_permission_mode, default_skills_mode, default_mcps_mode, created_at, updated_at)
             VALUES ('team-rule-definition', ?, 'team-rules', 'user', 'user', 'Rules', 'antigravity', 'user_file',
                     'auto', 'auto', 'auto', 'auto', 1, 1)")
            .bind(LOCAL_USER).execute(pool).await.unwrap();
        app.services.conversation_repo.upsert_assistant_snapshot(LOCAL_USER, &UpsertConversationAssistantSnapshotParams {
            conversation_id: LEAD,
            assistant_definition_id: "team-rule-definition",
            assistant_id: "team-rules",
            assistant_source: "user",
            agent_id: "antigravity",
            rules_content: "original assistant rule",
            default_model_mode: "auto",
            resolved_model_id: None,
            default_permission_mode: "auto",
            resolved_permission_value: None,
            default_thought_level_mode: "auto",
            resolved_thought_level_value: None,
            default_skills_mode: "auto",
            resolved_skill_ids: "[]",
            resolved_disabled_builtin_skill_ids: "[]",
            default_mcps_mode: "auto",
            resolved_mcp_ids: "[]",
        }).await.unwrap();
        let rule = app.file(&app.services.data_dir.join("assistant-rules/users").join(LOCAL_USER), "team-rules.md");
        assert_response(&app.router, request("POST", &format!("/api/teams/{TEAM}/session"), "", None), StatusCode::OK).await;
        let current_runtime = app.services.worker_task_manager.get_task(LEAD).unwrap();
        let before = app.anchor(LOCAL_USER, LEAD).await;
        std::fs::write(rule, [0xff, 0xfe, 0x80]).unwrap();
        let reply = team_context(&app, "lead", "self-reset", json!({}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(reply["code"], "guard_failed_rules_unavailable");
        let after = app.anchor(LOCAL_USER, LEAD).await;
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.session_config, before.session_config);
        assert!(app.services.worker_task_manager.get_task(LEAD).unwrap().is_same_task(&current_runtime));
        stop_team(&app).await;
    }).await.expect("team reset pre-clear assistant rule guard");
}

#[tokio::test]
async fn team_dormant_silent_reset_clears_usage_preserves_unread_and_binds_fresh_on_lazy_wake() {
    timeout(APP_TEST_TIMEOUT, async {
        for start_session_first in [false, true] {
            let app = App::new(IdentityMode::Local, false).await;
            let workspace = app.dir.path().join("team-workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            seed_team(&app, &workspace).await;

            // Seed persisted usage in both `acp_session.session_config` and `conversations.extra.last_token_usage`.
            let anchor = app.anchor(LOCAL_USER, WORKER).await;
            let ticket = AcpAnchorControl::decode(&anchor.session_config)
                .unwrap()
                .ticket(anchor.session_id);
            assert!(
                app.anchors
                    .compare_and_swap_anchor_for_user(
                        LOCAL_USER,
                        WORKER,
                        &ticket,
                        AcpAnchorWrite::SaveRuntime(aionui_db::SaveRuntimeStateParams {
                            context_usage_json: Some(Some(r#"{"used":42000,"size":200000}"#)),
                            ..Default::default()
                        }),
                    )
                    .await
                    .unwrap()
            );
            sqlx::query(
                "UPDATE conversations SET extra = json_set(extra, '$.last_token_usage', json('{\"totalTokens\":42000}')) WHERE id = ?",
            )
            .bind(WORKER)
            .execute(app.services.database.pool())
            .await
            .unwrap();

            add_unread(&app, "worker", "dormant-old-mail", "preserved before silent clear", 10).await;

            if start_session_first {
                assert_response(
                    &app.router,
                    request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
                    StatusCode::OK,
                )
                .await;
                assert_eq!(slot_snapshot(&app, "worker").await["context_reset"]["availability"], "dormant");
            }

            let builds_before = app.script.builds.lock().unwrap().len();
            let reset_body = json!({"idempotency_key": "dormant-silent-k1"});
            let reply = team_context(&app, "worker", "reset", reset_body.clone(), StatusCode::OK)
                .await["data"]
                .clone();
            assert_eq!(reply["reset_status"], "completed");
            assert_eq!(reply["runtime_status"], "dormant");
            assert_eq!(reply["binding_state"], "anchor_cleared_awaiting_first_turn");
            assert!(reply["new_backend_session_id"].is_null());
            assert_eq!(reply["handoff_state"], "none");
            assert_eq!(reply["preserved_unread_count"], 1);

            // Silent clear MUST NOT spawn an idle worker subprocess or start a stopped team session.
            assert_eq!(app.script.builds.lock().unwrap().len(), builds_before);
            assert!(app.services.worker_task_manager.get_task(WORKER).is_none());
            if !start_session_first {
                assert_eq!(
                    slot_snapshot(&app, "worker").await["context_reset"]["availability"],
                    "session_stopped"
                );
            } else {
                assert_eq!(
                    slot_snapshot(&app, "worker").await["context_reset"]["availability"],
                    "dormant"
                );
            }

            // Both `acp_session.context_usage_json` and `conversations.extra.last_token_usage` are cleared.
            let cleared = app.anchor(LOCAL_USER, WORKER).await;
            assert!(cleared.session_id.is_none());
            let persisted = aionui_db::PersistedSessionState::decode(&cleared.session_config).unwrap();
            assert!(persisted.context_usage_json.is_none());
            let extra_raw: String = sqlx::query_scalar("SELECT extra FROM conversations WHERE id = ?")
                .bind(WORKER)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();
            let extra: Value = serde_json::from_str(&extra_raw).unwrap();
            assert!(extra.get("last_token_usage").is_none());

            // Unread mailbox row stays untouched.
            assert!(!read_flag(&app, "dormant-old-mail").await);

            // Idempotent same-key retry returns the same dormant receipt without extra build or epoch bump.
            let retry = team_context(&app, "worker", "reset", reset_body, StatusCode::OK).await["data"].clone();
            assert_eq!(retry["runtime_status"], "dormant");
            assert_eq!(retry["request_id"], "dormant-silent-k1");
            assert_eq!(app.script.builds.lock().unwrap().len(), builds_before);
            assert_eq!(
                AcpAnchorControl::decode(&app.anchor(LOCAL_USER, WORKER).await.session_config)
                    .unwrap()
                    .anchor_epoch,
                1
            );

            // Subsequent ordinary message triggers lazy wakeup -> binds Fresh session (active_reset_request_id does NOT block),
            // injects full role prompt, and drains both preserved unread and the new message.
            assert_response(
                &app.router,
                request(
                    "POST",
                    &format!("/api/teams/{TEAM}/agents/worker/messages"),
                    r#"{"content":"wake after silent dormant clear"}"#,
                    None,
                ),
                StatusCode::OK,
            )
            .await;

            let wake_mail_id: String = sqlx::query_scalar(
                "SELECT id FROM mailbox WHERE team_id = ? AND to_agent_id = 'worker' AND content = 'wake after silent dormant clear'",
            )
            .bind(TEAM)
            .fetch_one(app.services.database.pool())
            .await
            .unwrap();
            wait_for_mailbox_reads(&app, &["dormant-old-mail", &wake_mail_id]).await;

            let rebound = app.anchor(LOCAL_USER, WORKER).await;
            let new_sid = rebound.session_id.as_deref().expect("lazy wake must bind a fresh session");
            assert_ne!(new_sid, OLD_ID);
            assert!(new_sid.contains("epoch-1"), "unexpected bound session id: {new_sid}");
            assert!(
                app.script
                    .builds
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(resume, mode)| resume.is_none() && mode.as_deref() == Some("plan"))
            );
            let prompts = app.script.prompts.lock().unwrap().clone();
            let worker_prompts: Vec<&str> = prompts
                .iter()
                .filter(|(sid, _)| sid == new_sid)
                .map(|(_, text)| text.as_str())
                .collect();
            assert!(!worker_prompts.is_empty());
            assert!(
                worker_prompts.iter().any(|p| p.contains("Reset acceptance team")),
                "first wake after dormant clear must inject full team role prompt: {worker_prompts:?}"
            );
            assert!(
                worker_prompts
                    .iter()
                    .any(|p| p.contains("preserved before silent clear"))
            );
            assert!(
                worker_prompts
                    .iter()
                    .any(|p| p.contains("wake after silent dormant clear"))
            );

            // Slot snapshot now reflects backend_bound with the new session id.
            let snap = slot_snapshot(&app, "worker").await["context_reset_state"].clone();
            assert_eq!(snap["binding_state"], "backend_bound");
            assert_eq!(snap["new_backend_session_id"], new_sid);

            stop_team(&app).await;
        }
    })
    .await
    .expect("dormant silent reset followed by lazy fresh wake");
}

#[tokio::test]
async fn team_aionrs_teammate_archive_reset_works_without_acp_session_and_preserves_single_and_leader_guards() {
    timeout(APP_TEST_TIMEOUT, async {
        const AIONRS_WORKER: &str = "reset-aionrs-worker";
        const AIONRS_SINGLE: &str = "single-aionrs-conv";
        const AIONRS_LEAD_TEAM: &str = "aionrs-lead-team";
        const AIONRS_LEAD: &str = "aionrs-lead-conv";

        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-aionrs-workspace");
        let handoff = app.file(&workspace, "handoff.md");

        // Seed a team with an Antigravity leader + an AionRS teammate.
        SqliteTeamRepository::new(app.services.database.pool().clone())
            .create_team(&TeamRow {
                id: TEAM.into(),
                user_id: LOCAL_USER.into(),
                name: "AionRS reset team".into(),
                workspace: workspace.to_string_lossy().into_owned(),
                workspace_mode: "shared".into(),
                agents: json!([
                    {"slot_id":"lead","name":"Lead","role":"lead","conversation_id":LEAD,"backend":"antigravity","model":"picked-model"},
                    {"slot_id":"aionrs-worker","name":"AionWorker","role":"teammate","conversation_id":AIONRS_WORKER,"backend":"aionrs","model":"gpt-5"}
                ])
                .to_string(),
                lead_agent_id: Some("lead".into()),
                session_mode: Some("yolo".into()),
                agents_version: "initial".into(),
                created_at: 1,
                updated_at: 1,
                project_id: None,
                folder_id: None,
            })
            .await
            .unwrap();
        app.seed(
            LOCAL_USER,
            LEAD,
            "antigravity",
            json!({
                "workspace": workspace, "backend": "antigravity", "current_model_id": "picked-model",
                "session_mode": "yolo", "teamId": TEAM, "teamAgentSlotId": "lead", "teamRole": "lead"
            }),
        )
        .await;
        // AionRS teammate conversation: NO acp_session row, carries fork + usage fields to verify cleanup.
        app.seed(
            LOCAL_USER,
            AIONRS_WORKER,
            "aionrs",
            json!({
                "workspace": workspace,
                "backend": "aionrs",
                "session_mode": "yolo",
                "teamId": TEAM,
                "teamAgentSlotId": "aionrs-worker",
                "teamRole": "teammate",
                "fork": {
                    "parent_conversation_id": "parent-conv",
                    "parent_message_id": "parent-msg",
                    "parent_session_id": "parent-conv"
                },
                "last_token_usage": { "totalTokens": 12345 },
                "aionrs_context_usage": { "used": 12345, "size": 200000 }
            }),
        )
        .await;
        // Standalone AionRS conversation to verify single-chat reset stays rejected.
        app.seed(
            LOCAL_USER,
            AIONRS_SINGLE,
            "aionrs",
            json!({ "workspace": workspace, "backend": "aionrs" }),
        )
        .await;
        // Team with an AionRS leader to verify non-Antigravity leader self-reset stays rejected.
        SqliteTeamRepository::new(app.services.database.pool().clone())
            .create_team(&TeamRow {
                id: AIONRS_LEAD_TEAM.into(),
                user_id: LOCAL_USER.into(),
                name: "AionRS lead team".into(),
                workspace: workspace.to_string_lossy().into_owned(),
                workspace_mode: "shared".into(),
                agents: json!([
                    {"slot_id":"lead","name":"AionLead","role":"lead","conversation_id":AIONRS_LEAD,"backend":"aionrs","model":"gpt-5"}
                ])
                .to_string(),
                lead_agent_id: Some("lead".into()),
                session_mode: Some("yolo".into()),
                agents_version: "initial".into(),
                created_at: 1,
                updated_at: 1,
                project_id: None,
                folder_id: None,
            })
            .await
            .unwrap();
        app.seed(
            LOCAL_USER,
            AIONRS_LEAD,
            "aionrs",
            json!({
                "workspace": workspace, "backend": "aionrs",
                "teamId": AIONRS_LEAD_TEAM, "teamAgentSlotId": "lead", "teamRole": "lead"
            }),
        )
        .await;

        // 1. Guardrails: single-chat AionRS reset & AionRS leader self-reset stay unsupported.
        assert_eq!(
            context(&app, AIONRS_SINGLE, "reset", json!({}), StatusCode::UNPROCESSABLE_ENTITY).await["code"],
            "unsupported_agent_type"
        );
        let aionrs_lead_team = assert_response(
            &app.router,
            request("GET", &format!("/api/teams/{AIONRS_LEAD_TEAM}"), "", None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(aionrs_lead_team["data"]["assistants"][0]["leader_context_reset"]["supported"], false);
        assert_eq!(
            assert_response(
                &app.router,
                request(
                    "POST",
                    &format!("/api/teams/{AIONRS_LEAD_TEAM}/agents/lead/context/self-reset"),
                    "{}",
                    None,
                ),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await["code"],
            "TEAM_MEMBER_UNSUPPORTED"
        );

        // 2. Team AionRS teammate advertises supported capability and owns NO acp_session row.
        let before_snap = slot_snapshot(&app, "aionrs-worker").await;
        assert_eq!(
            before_snap["context_reset"],
            json!({"supported": true, "availability": "session_stopped"})
        );
        assert!(app.anchors.get_for_user(LOCAL_USER, AIONRS_WORKER).await.unwrap().is_none());

        // Seed both primary and legacy workspace aionrs session files on disk + unread mail.
        let primary_session_dir = app
            .services
            .data_dir
            .join("aionrs-sessions")
            .join("sessions")
            .join(AIONRS_WORKER);
        std::fs::create_dir_all(&primary_session_dir).unwrap();
        std::fs::write(
            primary_session_dir.join("state.json"),
            json!({ "id": AIONRS_WORKER, "messages": [{"role":"user","content":[]}], "context_state": { "compact_count": 2 } }).to_string(),
        )
        .unwrap();
        let legacy_session_dir = workspace.join(".aionrs").join("sessions").join(AIONRS_WORKER);
        std::fs::create_dir_all(&legacy_session_dir).unwrap();
        std::fs::write(legacy_session_dir.join("state.json"), r#"{"id":"legacy"}"#).unwrap();
        add_unread(&app, "aionrs-worker", "aionrs-old-mail", "preserved for aionrs", 10).await;

        // 3. Silent dormant reset without handoff: archives files, clears extra fields, never starts session, zero acp_session row.
        let dormant = team_context(
            &app,
            "aionrs-worker",
            "reset",
            json!({"idempotency_key": "aionrs-dormant-1"}),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(dormant["reset_status"], "completed");
        assert_eq!(dormant["runtime_status"], "dormant");
        assert_eq!(dormant["binding_state"], "anchor_cleared_awaiting_first_turn");
        assert_eq!(dormant["preserved_unread_count"], 1);
        assert!(app.script.builds.lock().unwrap().is_empty());
        assert!(!primary_session_dir.exists());
        assert!(!legacy_session_dir.exists());
        let expected_archive = app
            .services
            .data_dir
            .join("aionrs-sessions")
            .join(".reset-archive")
            .join(format!("{AIONRS_WORKER}.reset-aionrs-dormant-1"));
        assert!(expected_archive.join("primary/state.json").is_file());
        assert!(expected_archive.join("workspace-legacy-direct/state.json").is_file());
        assert!(app.anchors.get_for_user(LOCAL_USER, AIONRS_WORKER).await.unwrap().is_none());

        let extra_raw: String = sqlx::query_scalar("SELECT extra FROM conversations WHERE id = ?")
            .bind(AIONRS_WORKER)
            .fetch_one(app.services.database.pool())
            .await
            .unwrap();
        let extra: Value = serde_json::from_str(&extra_raw).unwrap();
        assert!(extra.get("fork").is_none());
        assert!(extra.get("last_token_usage").is_none());
        assert!(extra.get("aionrs_context_usage").is_none());
        assert_eq!(
            extra["aionrs_context_reset"]["anchor_control"]["idempotency_key"],
            "aionrs-dormant-1"
        );

        // Idempotent retry with same key returns same dormant receipt without spawning runtime.
        let retry = team_context(
            &app,
            "aionrs-worker",
            "reset",
            json!({"idempotency_key": "aionrs-dormant-1"}),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(retry["request_id"], "aionrs-dormant-1");
        assert_eq!(retry["runtime_status"], "dormant");
        assert!(app.script.builds.lock().unwrap().is_empty());

        // 4. Reset WITH handoff_path starts the engine and reads handoff BEFORE releasing unread mailbox.
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Read(handoff.clone()));
        let with_handoff = team_context(
            &app,
            "aionrs-worker",
            "reset",
            json!({"handoff_path": handoff, "idempotency_key": "aionrs-handoff-2"}),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(with_handoff["reset_status"], "completed");
        assert_eq!(with_handoff["runtime_status"], "ready");
        assert_eq!(with_handoff["binding_state"], "backend_bound");
        assert_eq!(with_handoff["handoff_state"], "version_read");
        assert_eq!(
            with_handoff["new_backend_session_id"],
            format!("aionrs:{AIONRS_WORKER}:e2")
        );
        assert!(app.anchors.get_for_user(LOCAL_USER, AIONRS_WORKER).await.unwrap().is_none());

        wait_for_mailbox_reads(&app, &["aionrs-old-mail"]).await;
        let prompts = app.script.prompts.lock().unwrap().clone();
        let aionrs_prompts: Vec<&str> = prompts
            .iter()
            .filter(|(sid, _)| sid == &format!("aionrs:{AIONRS_WORKER}:e2"))
            .map(|(_, text)| text.as_str())
            .collect();
        assert!(aionrs_prompts.len() >= 2, "expected handoff turn followed by preserved mailbox turn: {aionrs_prompts:?}");
        assert!(aionrs_prompts[0].contains("Context handoff."));
        assert!(!aionrs_prompts[0].contains("preserved for aionrs"));
        assert!(aionrs_prompts[1].contains("preserved for aionrs"));

        stop_team(&app).await;
    })
    .await
    .expect("team aionrs archive reset acceptance");
}

async fn wait_for_idle_worker(app: &App) {
    timeout(WAIT, async {
        loop {
            let unread: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'worker' AND read = 0",
            )
            .bind(TEAM)
            .fetch_one(app.services.database.pool())
            .await
            .unwrap();
            if unread == 0
                && app
                    .services
                    .worker_task_manager
                    .get_task(WORKER)
                    .is_some_and(|a| a.status() == Some(aionui_common::ConversationStatus::Finished))
                && slot_snapshot(app, "worker").await["context_reset"]["availability"] == "ready"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker did not reach the context reset safe point");
}

async fn report_missing_worker_handoff(app: &App, worker_token: &str) {
    assert_response(
        &app.router,
        tool_request(
            WORKER,
            worker_token,
            "team_send_message",
            json!({ "to": "lead", "message": "[handoff] .scratch/pending-handoff.md" }),
        ),
        StatusCode::OK,
    )
    .await;
}

#[tokio::test]
async fn team_module_completion_lock_enforces_intercept_matrix_survives_restart_and_unlocks_on_reset_or_reopen() {
    timeout(APP_TEST_TIMEOUT, async {
        const WORKER2: &str = "reset-worker-2";

        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-lock-workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        SqliteTeamRepository::new(app.services.database.pool().clone())
            .create_team(&TeamRow {
                id: TEAM.into(),
                user_id: LOCAL_USER.into(),
                name: "Lock acceptance team".into(),
                workspace: workspace.to_string_lossy().into_owned(),
                workspace_mode: "shared".into(),
                agents: json!([
                    {"slot_id":"lead","name":"Lead","role":"lead","conversation_id":LEAD,"backend":"antigravity","model":"picked-model"},
                    {"slot_id":"worker","name":"WorkerOne","role":"teammate","conversation_id":WORKER,"backend":"antigravity","model":"picked-model"},
                    {"slot_id":"worker2","name":"WorkerTwo","role":"teammate","conversation_id":WORKER2,"backend":"antigravity","model":"picked-model"}
                ])
                .to_string(),
                lead_agent_id: Some("lead".into()),
                session_mode: Some("plan".into()),
                agents_version: "initial".into(),
                created_at: 1,
                updated_at: 1,
                project_id: None,
                folder_id: None,
            })
            .await
            .unwrap();
        for (id, slot, role) in [
            (LEAD, "lead", "lead"),
            (WORKER, "worker", "teammate"),
            (WORKER2, "worker2", "teammate"),
        ] {
            app.seed(
                LOCAL_USER,
                id,
                "antigravity",
                json!({
                    "workspace": workspace, "backend": "antigravity", "current_model_id": "picked-model",
                    "session_mode": "plan", "teamId": TEAM, "teamAgentSlotId": slot, "teamRole": role
                }),
            )
            .await;
        }

        let mut events = app.services.event_bus.subscribe();
        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;

        let lead_token = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, LEAD, Some(TEAM))
            .unwrap()
            .token;

        // Create two tasks for worker + one downstream blocked task (pre-scheduled).
        let t1 = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_create",
                json!({ "subject": "Module 1 Main", "owner": "worker" }),
            ),
            StatusCode::OK,
        )
        .await["data"]["task"]["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let t1_sib = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_create",
                json!({ "subject": "Module 1 Sibling", "owner": "worker" }),
            ),
            StatusCode::OK,
        )
        .await["data"]["task"]["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let t2 = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_create",
                json!({ "subject": "Module 2 Downstream", "owner": "worker", "blocked_by": [t1] }),
            ),
            StatusCode::OK,
        )
        .await["data"]["task"]["task_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Mark both Module 1 tasks in_progress.
        for tid in [&t1, &t1_sib] {
            assert_response(
                &app.router,
                tool_request(
                    LEAD,
                    &lead_token,
                    "team_task_update",
                    json!({ "task_id": tid, "status": "in_progress" }),
                ),
                StatusCode::OK,
            )
            .await;
        }

        // Wait for initial task-creation notifications to settle so worker is attached & idle.
        wait_for_idle_worker(&app).await;

        // Completing sibling while t1 is still in_progress must NOT lock worker.
        let worker_token = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, WORKER, Some(TEAM))
            .unwrap()
            .token;
        assert_response(
            &app.router,
            tool_request(
                WORKER,
                &worker_token,
                "team_task_update",
                json!({ "task_id": t1_sib, "status": "completed" }),
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(slot_snapshot(&app, "worker").await["awaiting_context_reset"], false);

        let worker_mail_before_lock: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'worker'")
                .bind(TEAM)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();

        report_missing_worker_handoff(&app, &worker_token).await;

        // Completing last in_progress task (t1) locks worker BEFORE processing downstream t2 unblock.
        assert_response(
            &app.router,
            tool_request(
                WORKER,
                &worker_token,
                "team_task_update",
                json!({ "task_id": t1, "status": "completed" }),
            ),
            StatusCode::OK,
        )
        .await;

        let locked_snap = slot_snapshot(&app, "worker").await;
        assert_eq!(locked_snap["awaiting_context_reset"], true);
        assert_eq!(locked_snap["completed_module_task_id"], t1);
        assert_eq!(locked_snap["completed_module_subject"], "Module 1 Main");
        assert_eq!(locked_snap["context_reset_epoch"], 0);
        assert_eq!(locked_snap["compaction_count"], 0);
        assert_eq!(locked_snap["context_warning"], "none");

        // Verify team.agentGovernanceChanged WS event was broadcast.
        let mut saw_lock_event = false;
        while let Ok(evt) = events.try_recv() {
            if evt.name == "team.agentGovernanceChanged"
                && evt.data["slot_id"] == "worker"
                && evt.data["awaiting_context_reset"] == true
            {
                assert_eq!(evt.data["team_id"], TEAM);
                assert_eq!(evt.data["completed_module_task_id"], t1);
                assert_eq!(evt.data["completed_module_subject"], "Module 1 Main");
                assert_eq!(evt.data["context_reset_epoch"], 0);
                saw_lock_event = true;
            }
        }
        assert!(saw_lock_event, "expected team.agentGovernanceChanged lock event");

        // Downstream t2 must NOT have written to worker's mailbox; Lead must have received system notice.
        let worker_mail_after_lock: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'worker'")
                .bind(TEAM)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();
        assert_eq!(
            worker_mail_after_lock, worker_mail_before_lock,
            "locked worker must not receive downstream unblock mailbox message"
        );
        let lead_notices: Vec<String> = sqlx::query_scalar(
            "SELECT content FROM mailbox WHERE team_id = ? AND to_agent_id = 'lead' AND from_agent_id = 'team_system'",
        )
        .bind(TEAM)
        .fetch_all(app.services.database.pool())
        .await
        .unwrap();
        assert!(
            lead_notices
                .iter()
                .any(|c| c.contains("【模块结单锁】") && c.contains(&t2) && c.contains("WorkerOne")),
            "lead must receive deferred unblock notice for {t2}: {lead_notices:?}"
        );

        // Restart the team session to verify lock + deferred_wake_task_ids persist in SQLite DB.
        stop_team(&app).await;
        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;
        let restarted_snap = timeout(WAIT, async {
            loop {
                let snapshot = slot_snapshot(&app, "worker").await;
                if snapshot["auto_reset_blocked_reason"] == "unreadable_file" {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("boot sweep did not record the missing handoff");
        assert_eq!(restarted_snap["auto_reset_blocked_reason"], "unreadable_file");
        assert_eq!(restarted_snap["awaiting_context_reset"], true);
        assert_eq!(restarted_snap["completed_module_task_id"], t1);

        let lead_token = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, LEAD, Some(TEAM))
            .unwrap()
            .token;

        // Whole-broadcast rejection: to="*" must reject WITHOUT sending to unlocked worker2 OR locked worker.
        let worker2_mail_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'worker2'")
                .bind(TEAM)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();
        let broadcast_reject = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_send_message",
                json!({ "to": "*", "message": "Start Phase 2 everyone" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            broadcast_reject["error"]["details"]["code"],
            "TEAM_MODULE_COMPLETION_LOCKED"
        );
        assert!(broadcast_reject["error"]["message"].as_str().unwrap().contains("WorkerOne"));
        assert!(broadcast_reject["error"]["message"].as_str().unwrap().contains("worker"));
        let worker2_mail_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'worker2'")
                .bind(TEAM)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();
        assert_eq!(
            worker2_mail_after, worker2_mail_before,
            "whole-broadcast reject must deliver zero messages to unlocked teammates"
        );

        // Single send_message & interrupt_agent without [fix] are rejected.
        let dm_reject = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_send_message",
                json!({ "to": "worker", "message": "Next module" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(dm_reject["error"]["details"]["code"], "TEAM_MODULE_COMPLETION_LOCKED");

        let interrupt_reject = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_interrupt_agent",
                json!({ "slot_id": "worker", "message": "Switch task now" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            interrupt_reject["error"]["details"]["code"],
            "TEAM_MODULE_COMPLETION_LOCKED"
        );

        // [fix] single-turn pass succeeds AND keeps lock active.
        assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_send_message",
                json!({ "to": "worker", "message": "[fix] tiny polish" }),
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(slot_snapshot(&app, "worker").await["awaiting_context_reset"], true);
        let dm_still_rejected = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_send_message",
                json!({ "to": "worker", "message": "Non-fix follow-up" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            dm_still_rejected["error"]["details"]["code"],
            "TEAM_MODULE_COMPLETION_LOCKED"
        );

        // Human UI direct send_message_to_agent is unconditionally exempt and does NOT unlock.
        assert_response(
            &app.router,
            request(
                "POST",
                &format!("/api/teams/{TEAM}/agents/worker/messages"),
                r#"{"content":"Human check-in before reset"}"#,
                None,
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(slot_snapshot(&app, "worker").await["awaiting_context_reset"], true);

        // Wait for worker to finish the [fix] + human messages so it is idle and warm for regular reset.
        wait_for_idle_worker(&app).await;

        // Regular context reset unlocks worker, bumps context_reset_epoch to 1, emits WS event,
        // and automatically dispatches deferred wake for downstream task t2 on the NEW session!
        let reset_resp = team_context(
            &app,
            "worker",
            "reset",
            json!({ "idempotency_key": "lock-unlock-reset-1" }),
            StatusCode::OK,
        )
        .await["data"]
            .clone();
        assert_eq!(reset_resp["runtime_status"], "ready");
        let new_session_id = reset_resp["new_backend_session_id"].as_str().unwrap().to_owned();

        let unlocked_snap = slot_snapshot(&app, "worker").await;
        assert_eq!(unlocked_snap["awaiting_context_reset"], false);
        assert!(unlocked_snap.get("completed_module_task_id").is_none());
        assert_eq!(unlocked_snap["context_reset_epoch"], 1);
        assert_eq!(unlocked_snap["compaction_count"], 0);
        assert_eq!(unlocked_snap["context_warning"], "none");

        let mut saw_unlock_event = false;
        while let Ok(evt) = events.try_recv() {
            if evt.name == "team.agentGovernanceChanged"
                && evt.data["slot_id"] == "worker"
                && evt.data["awaiting_context_reset"] == false
                && evt.data["context_reset_epoch"] == 1
            {
                assert!(evt.data["completed_module_task_id"].is_null());
                saw_unlock_event = true;
            }
        }
        assert!(saw_unlock_event, "expected team.agentGovernanceChanged unlock event");

        // Deferred wake for t2 must be delivered to the NEW fresh context session!
        timeout(WAIT, async {
            loop {
                let delivered = app
                    .script
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(sid, prompt)| sid == &new_session_id && prompt.contains("Module 2 Downstream"));
                if delivered {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deferred downstream task t2 was not delivered to fresh context after reset");

        // Create a downstream task t3 blocked by t2, plus a task whose old subject
        // starts with `[fix]` so we can verify B1/B2/B3 guarantees after t2 completes.
        let t3 = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_create",
                json!({
                    "subject": "Module 3 Downstream",
                    "owner": "worker",
                    "blocked_by": [t2]
                }),
            ),
            StatusCode::OK,
        )
        .await["data"]["task"]["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let stale_fix_task = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_create",
                json!({
                    "subject": "[fix] Old Fix Subject",
                    "description": "[fix] old description",
                    "owner": "worker",
                    "blocked_by": [t2]
                }),
            ),
            StatusCode::OK,
        )
        .await["data"]["task"]["task_id"]
            .as_str()
            .unwrap()
            .to_owned();

        wait_for_idle_worker(&app).await;
        let worker_token = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, WORKER, Some(TEAM))
            .unwrap()
            .token;
        report_missing_worker_handoff(&app, &worker_token).await;

        // Complete t2 to re-lock worker (defers t3 and stale_fix_task wakes).
        assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_update",
                json!({ "task_id": t2, "status": "completed" }),
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(slot_snapshot(&app, "worker").await["awaiting_context_reset"], true);
        assert_eq!(slot_snapshot(&app, "worker").await["context_reset_epoch"], 1);

        // B2: ordinary messages / broadcasts starting with `shutdown_` MUST NOT bypass the lock.
        let shutdown_prefix_dm = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_send_message",
                json!({ "to": "worker", "message": "shutdown_notice: start module 3 now" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            shutdown_prefix_dm["error"]["details"]["code"],
            "TEAM_MODULE_COMPLETION_LOCKED"
        );
        let shutdown_prefix_broadcast = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_send_message",
                json!({ "to": "*", "message": "shutdown_checklist: everyone pick up next module" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            shutdown_prefix_broadcast["error"]["details"]["code"],
            "TEAM_MODULE_COMPLETION_LOCKED"
        );

        // B1: stale `[fix]` text in an existing task's subject/description must NOT authorize
        // a current `team_task_update` without `[fix]` in the request payload.
        let stale_fix_rejected = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_update",
                json!({ "task_id": stale_fix_task, "status": "in_progress" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            stale_fix_rejected["error"]["details"]["code"],
            "TEAM_MODULE_COMPLETION_LOCKED"
        );

        // B1: a `[fix]`-prefixed `team_task_update` moving a task to `in_progress` passes ONCE,
        // keeps `awaiting_context_reset == true`, and must NOT disable the lock for subsequent
        // non-`[fix]` dispatches!
        assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_update",
                json!({
                    "task_id": stale_fix_task,
                    "status": "in_progress",
                    "description": "[fix] tiny typo adjustment"
                }),
            ),
            StatusCode::OK,
        )
        .await;
        assert_eq!(slot_snapshot(&app, "worker").await["awaiting_context_reset"], true);
        let post_fix_normal_dm = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_send_message",
                json!({ "to": "worker", "message": "Start unrelated module without fix prefix" }),
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(
            post_fix_normal_dm["error"]["details"]["code"],
            "TEAM_MODULE_COMPLETION_LOCKED"
        );
        // B1: Completing the `[fix]` patch task while already locked must preserve the
        // original `completed_module_task_id` (`t2`) so Lead can still reopen `t2`.
        assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_update",
                json!({ "task_id": stale_fix_task, "status": "completed" }),
            ),
            StatusCode::OK,
        )
        .await;
        let still_locked_on_t2 = slot_snapshot(&app, "worker").await;
        assert_eq!(still_locked_on_t2["awaiting_context_reset"], true);
        assert_eq!(
            still_locked_on_t2["completed_module_task_id"], t2,
            "completing a [fix] patch task must not overwrite original completed_module_task_id"
        );

        // B3: Lead reopening completed module task t2 to `in_progress` unlocks without epoch bump
        // AND flushes deferred downstream wake for t3 ("Module 3 Downstream").
        assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_update",
                json!({ "task_id": t2, "status": "in_progress" }),
            ),
            StatusCode::OK,
        )
        .await;
        let reopened_snap = slot_snapshot(&app, "worker").await;
        assert_eq!(reopened_snap["awaiting_context_reset"], false);
        assert_eq!(
            reopened_snap["context_reset_epoch"], 1,
            "reopening completed task must not increment context_reset_epoch"
        );
        let _ = t3;
        timeout(WAIT, async {
            loop {
                let delivered = app
                    .script
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(sid, prompt)| sid == &new_session_id && prompt.contains("Module 3 Downstream"));
                if delivered {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deferred downstream task t3 was not delivered when Lead reopened t2");

        stop_team(&app).await;
    })
    .await
    .expect("module completion lock full lifecycle acceptance");
}

#[tokio::test]
async fn team_module_completion_lock_unlocks_on_silent_dormant_reset_and_failed_attach_without_double_epoch() {
    timeout(APP_TEST_TIMEOUT, async {
        // Part A: Silent dormant reset unlocks, bumps epoch, and wakes deferred downstream task on fresh lazy runtime.
        {
            let app = App::new(IdentityMode::Local, false).await;
            let workspace = app.dir.path().join("team-dormant-lock");
            std::fs::create_dir_all(&workspace).unwrap();
            seed_team(&app, &workspace).await;
            assert_response(
                &app.router,
                request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
                StatusCode::OK,
            )
            .await;
            assert_eq!(slot_snapshot(&app, "worker").await["context_reset"]["availability"], "dormant");

            let lead_token = app
                .services
                .runtime_token_service
                .issue_for_runtime(LOCAL_USER, LEAD, Some(TEAM))
                .unwrap()
                .token;

            // Create t1 (unassigned first, then assign & complete without waking dormant worker? Create blocked t1 -> complete t1).
            // Simpler: create t1 owned by lead? No, lock requires owner=worker. Create t1 with blocked_by? No, create t1 (wakes? wait: seed t1 directly or use task_create with blocked_by).
            // Insert t1 (owner=worker, in_progress) and t2 (owner=worker, blocked_by=[t1]) directly in DB so worker stays dormant!
            let now = aionui_common::now_ms();
            sqlx::query(
                "INSERT INTO team_tasks (id, team_id, subject, description, status, owner, blocked_by, blocks, created_at, updated_at)
                 VALUES ('dormant-t1', ?, 'Dormant Module 1', NULL, 'in_progress', 'worker', '[]', '[\"dormant-t2\"]', ?, ?),
                        ('dormant-t2', ?, 'Dormant Module 2', NULL, 'pending', 'worker', '[\"dormant-t1\"]', '[]', ?, ?)",
            )
            .bind(TEAM)
            .bind(now)
            .bind(now)
            .bind(TEAM)
            .bind(now)
            .bind(now)
            .execute(app.services.database.pool())
            .await
            .unwrap();

            // Lead marks dormant-t1 completed: locks dormant worker and defers dormant-t2 (worker stays dormant!).
            assert_response(
                &app.router,
                tool_request(
                    LEAD,
                    &lead_token,
                    "team_task_update",
                    json!({ "task_id": "dormant-t1", "status": "completed" }),
                ),
                StatusCode::OK,
            )
            .await;
            assert_eq!(slot_snapshot(&app, "worker").await["awaiting_context_reset"], true);
            assert!(app.services.worker_task_manager.get_task(WORKER).is_none());

            // Silent dormant reset unlocks worker, bumps epoch to 1, and dispatches deferred dormant-t2 on fresh lazy session!
            let dormant_reset = team_context(
                &app,
                "worker",
                "reset",
                json!({ "idempotency_key": "dormant-unlock-1" }),
                StatusCode::OK,
            )
            .await["data"]
                .clone();
            assert_eq!(dormant_reset["runtime_status"], "dormant");

            let after_snap = slot_snapshot(&app, "worker").await;
            assert_eq!(after_snap["awaiting_context_reset"], false);
            assert_eq!(after_snap["context_reset_epoch"], 1);
            assert_eq!(
                after_snap["context_reset_state"]["runtime_status"], "dormant",
                "team GET snapshot must retain runtime_status='dormant' after silent clear"
            );

            timeout(WAIT, async {
                loop {
                    let delivered = app
                        .script
                        .prompts
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|(sid, prompt)| sid.contains("epoch-1") && prompt.contains("Dormant Module 2"));
                    if delivered {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("silent dormant reset did not dispatch deferred downstream task to fresh lazy context");

            stop_team(&app).await;
        }

        // Part B: Regular reset with ATTACH_FAILED still unlocks immediately after anchor clear,
        // and same-key retry does NOT double-increment context_reset_epoch.
        {
            let app = App::new(IdentityMode::Local, false).await;
            let workspace = app.dir.path().join("team-attach-fail-lock");
            let file = app.file(&workspace, "handoff.md");
            seed_team(&app, &workspace).await;
            assert_response(
                &app.router,
                request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
                StatusCode::OK,
            )
            .await;

            let lead_token = app
                .services
                .runtime_token_service
                .issue_for_runtime(LOCAL_USER, LEAD, Some(TEAM))
                .unwrap()
                .token;
            let now = aionui_common::now_ms();
            sqlx::query(
                "INSERT INTO team_tasks (id, team_id, subject, description, status, owner, blocked_by, blocks, created_at, updated_at)
                 VALUES ('fail-t1', ?, 'Fail Attach Module', NULL, 'in_progress', 'worker', '[]', '[]', ?, ?)",
            )
            .bind(TEAM)
            .bind(now)
            .bind(now)
            .execute(app.services.database.pool())
            .await
            .unwrap();
            assert_response(
                &app.router,
                tool_request(
                    LEAD,
                    &lead_token,
                    "team_task_update",
                    json!({ "task_id": "fail-t1", "status": "completed" }),
                ),
                StatusCode::OK,
            )
            .await;
            assert_eq!(slot_snapshot(&app, "worker").await["awaiting_context_reset"], true);

            app.script.fail_next_build.store(true, Ordering::Relaxed);
            team_context(
                &app,
                "worker",
                "reset",
                json!({ "handoff_path": file, "idempotency_key": "attach-fail-unlock" }),
                StatusCode::INTERNAL_SERVER_ERROR,
            )
            .await;

            // Even though hot attach failed (ATTACH_FAILED), the old anchor was cleared so lock is released!
            let snap_after_fail = slot_snapshot(&app, "worker").await;
            assert_eq!(snap_after_fail["awaiting_context_reset"], false);
            assert_eq!(snap_after_fail["context_reset_epoch"], 1);

            // Idempotent same-key recovery retry must NOT double-increment context_reset_epoch.
            app.script.replies.lock().unwrap().push_back(Reply::Read(file));
            team_context(
                &app,
                "worker",
                "reset",
                json!({ "idempotency_key": "attach-fail-unlock" }),
                StatusCode::OK,
            )
            .await;
            let snap_after_retry = slot_snapshot(&app, "worker").await;
            assert_eq!(snap_after_retry["awaiting_context_reset"], false);
            assert_eq!(snap_after_retry["context_reset_epoch"], 1);

            stop_team(&app).await;
        }
    })
    .await
    .expect("silent dormant reset and attach-failed unlock acceptance");
}

#[tokio::test]
async fn team_compaction_yellow_light_lifecycle_slash_command_lead_and_reset_e2e() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-compaction-yellow");
        std::fs::create_dir_all(&workspace).unwrap();
        seed_team(&app, &workspace).await;
        let mut events = app.services.event_bus.subscribe();

        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;

        let push_reply = |conv_id: &'static str, reply: Reply| {
            app.script
                .replies_by_conv
                .lock()
                .unwrap()
                .entry(conv_id.to_owned())
                .or_default()
                .push_back(reply);
        };

        let send_and_capture = |slot: &'static str, conv_id: &'static str, content: &'static str| {
            let router = app.router.clone();
            let script = app.script.clone();
            let pool = app.services.database.pool().clone();
            let task_manager = app.services.worker_task_manager.clone();
            async move {
                let start_idx = script.prompts.lock().unwrap().len();
                assert_response(
                    &router,
                    request(
                        "POST",
                        &format!("/api/teams/{TEAM}/agents/{slot}/messages"),
                        &json!({ "content": content }).to_string(),
                        None,
                    ),
                    StatusCode::OK,
                )
                .await;
                timeout(WAIT, async {
                    loop {
                        let found = {
                            let prompts = script.prompts.lock().unwrap();
                            prompts
                                .iter()
                                .skip(start_idx)
                                .find(|(_, text)| text.contains(content))
                                .map(|(_, text)| text.clone())
                        };
                        if let Some(prompt) = found {
                            let unread: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = ? AND read = 0",
                            )
                            .bind(TEAM)
                            .bind(slot)
                            .fetch_one(&pool)
                            .await
                            .unwrap();
                            if unread == 0
                                && task_manager
                                    .get_task(conv_id)
                                    .is_some_and(|a| a.status() == Some(aionui_common::ConversationStatus::Finished))
                            {
                                break prompt;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for slot={slot} turn containing {content:?}"))
            }
        };

        let wait_compaction_count = |slot: &'static str, expected: u64| {
            let router = app.router.clone();
            async move {
                let mut last_slot = Value::Null;
                let waited = timeout(WAIT, async {
                    loop {
                        let resp = assert_response(
                            &router,
                            request("GET", &format!("/api/teams/{TEAM}"), "", None),
                            StatusCode::OK,
                        )
                        .await;
                        if let Some(found) = resp["data"]["assistants"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .find(|a| a["slot_id"] == slot)
                        {
                            last_slot = found.clone();
                            if found["compaction_count"].as_u64().unwrap_or(0) == expected {
                                break;
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                if waited.is_err() {
                    panic!("timed out waiting for slot={slot} compaction_count={expected}; last_slot={last_slot}");
                }
            }
        };

        // Turn 1: worker compacts once (0 -> 1). No yellow reminder yet.
        push_reply(WORKER, Reply::CompactThenText(1));
        let prompt_1 = send_and_capture("worker", WORKER, "module 1 step A").await;
        wait_compaction_count("worker", 1).await;
        let worker_snap_1 = slot_snapshot(&app, "worker").await;
        assert_eq!(worker_snap_1["compaction_count"], 1);
        assert_eq!(worker_snap_1["context_warning"], "none");
        assert!(!prompt_1.contains("【上下文黄灯收尾提醒】"));

        // No junk compaction frames leaked into the conversation chat messages table.
        let msg_types: Vec<String> = sqlx::query_scalar("SELECT type FROM messages WHERE conversation_id = ?")
            .bind(WORKER)
            .fetch_all(app.services.database.pool())
            .await
            .unwrap();
        assert!(
            !msg_types.iter().any(|t| t.contains("compact")),
            "ContextCompacted must never persist as a chat message frame: {msg_types:?}"
        );

        // Turn 2: worker compacts a 2nd time (1 -> 2). Prompt was built while count == 1, so still no yellow reminder.
        push_reply(WORKER, Reply::CompactThenText(1));
        let prompt_2 = send_and_capture("worker", WORKER, "module 1 step B").await;
        wait_compaction_count("worker", 2).await;
        let worker_snap_2 = slot_snapshot(&app, "worker").await;
        assert_eq!(worker_snap_2["compaction_count"], 2);
        assert_eq!(worker_snap_2["context_warning"], "yellow");
        assert!(!prompt_2.contains("【上下文黄灯收尾提醒】"));

        let mut saw_yellow_ws = false;
        while let Ok(evt) = events.try_recv() {
            if evt.name == "team.agentGovernanceChanged"
                && evt.data["slot_id"] == "worker"
                && evt.data["compaction_count"] == 2
                && evt.data["context_warning"] == "yellow"
            {
                saw_yellow_ws = true;
            }
        }
        assert!(saw_yellow_ws, "expected team.agentGovernanceChanged yellow WS event");

        // Turn 3: recognized `/compact` slash command MUST NOT be polluted with yellow reminder
        // and MUST NOT consume yellow_reminded_epoch; it still increments compaction_count (2 -> 3)
        // with zero red-light blocking.
        push_reply(WORKER, Reply::CompactThenText(1));
        let prompt_3 = send_and_capture("worker", WORKER, "/compact").await;
        wait_compaction_count("worker", 3).await;
        assert_eq!(
            prompt_3, "/compact",
            "slash command batch must stay bare without yellow reminder"
        );

        // Turn 4: next non-command teammate wake injects yellow-light reminder ONCE and does NOT block dispatch!
        push_reply(WORKER, Reply::Text);
        let prompt_4 = send_and_capture("worker", WORKER, "module 1 wrap up").await;
        assert!(
            prompt_4.contains("【上下文黄灯收尾提醒】你当前上下文已累计触发 3 次自动压缩（达到黄灯水位 2 次）"),
            "expected yellow reminder on first non-command wake after reaching threshold, got:\n{prompt_4}"
        );

        // Restart team session and send Turn 5: yellow_reminded_epoch persists across restarts, so NO duplicate reminder.
        stop_team(&app).await;
        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(slot_snapshot(&app, "worker").await["compaction_count"], 3);
        push_reply(WORKER, Reply::Text);
        let prompt_5 = send_and_capture("worker", WORKER, "module 1 post-restart continuation").await;
        assert!(
            !prompt_5.contains("【上下文黄灯收尾提醒】"),
            "yellow reminder must not repeat in the same context_reset_epoch after restart"
        );

        // Wait for any idle_notification triggered on lead before testing lead's own compaction turns.
        timeout(WAIT, async {
            loop {
                let unread: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'lead' AND read = 0",
                )
                .bind(TEAM)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();
                if unread == 0
                    && app
                        .services
                        .worker_task_manager
                        .get_task(LEAD)
                        .is_some_and(|a| a.status() == Some(aionui_common::ConversationStatus::Finished))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for lead idle before lead compaction test");

        // Lead compaction counting: Lead records compaction_count and broadcasts yellow warning,
        // but NEVER receives the teammate yellow-light reminder prompt.
        push_reply(LEAD, Reply::CompactThenText(2));
        let _lead_prompt_1 = send_and_capture("lead", LEAD, "lead orchestration turn 1").await;
        wait_compaction_count("lead", 2).await;
        let lead_snap = slot_snapshot(&app, "lead").await;
        assert_eq!(lead_snap["compaction_count"], 2);
        assert_eq!(lead_snap["context_warning"], "yellow");

        push_reply(LEAD, Reply::Text);
        let lead_prompt_2 = send_and_capture("lead", LEAD, "lead orchestration turn 2").await;
        assert!(
            !lead_prompt_2.contains("【上下文黄灯收尾提醒】"),
            "Lead must never receive teammate yellow-light reminder prompt"
        );

        // Reset worker context: compaction_count zeroes out, context_reset_epoch increments to 1,
        // and yellow reminder re-arms for the new module cycle.
        team_context(
            &app,
            "worker",
            "reset",
            json!({ "idempotency_key": "compaction-reset-rearm-1" }),
            StatusCode::OK,
        )
        .await;
        let reset_snap = slot_snapshot(&app, "worker").await;
        assert_eq!(reset_snap["compaction_count"], 0);
        assert_eq!(reset_snap["context_warning"], "none");
        assert_eq!(reset_snap["context_reset_epoch"], 1);

        // New epoch: 2 compactions -> triggers yellow reminder ONCE again, then suppresses repeats.
        push_reply(WORKER, Reply::CompactThenText(2));
        let prompt_8 = send_and_capture("worker", WORKER, "module 2 heavy turn").await;
        wait_compaction_count("worker", 2).await;
        assert!(!prompt_8.contains("【上下文黄灯收尾提醒】"));

        push_reply(WORKER, Reply::Text);
        let prompt_9 = send_and_capture("worker", WORKER, "module 2 wrap up").await;
        assert!(
            prompt_9.contains("【上下文黄灯收尾提醒】你当前上下文已累计触发 2 次自动压缩（达到黄灯水位 2 次）"),
            "expected yellow reminder to re-arm after context reset, got:\n{prompt_9}"
        );

        push_reply(WORKER, Reply::Text);
        let prompt_10 = send_and_capture("worker", WORKER, "module 2 follow-up").await;
        assert!(!prompt_10.contains("【上下文黄灯收尾提醒】"));

        stop_team(&app).await;
    })
    .await
    .expect("team compaction yellow-light lifecycle and reset acceptance");
}

#[tokio::test]
async fn team_aionrs_microcompact_exclusion_agy_portable_transcript_and_direct_compact_e2e() {
    timeout(APP_TEST_TIMEOUT, async {
        const AIONRS_WORKER: &str = "compact-aionrs-worker";
        const AGY_WORKER: &str = "compact-agy-worker";
        const AGY_SID: &str = "agy-portable-e2e-session-01";

        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-4backend-compact");
        std::fs::create_dir_all(&workspace).unwrap();

        // Prepare a portable AGY installation root with `antigravity-cli/brain/<sid>/.system_generated/logs/transcript.jsonl`.
        let agy_root = app.dir.path().join("portable-agy");
        let agy_bin = agy_root.join("bin").join("agy-local.exe");
        std::fs::create_dir_all(agy_bin.parent().unwrap()).unwrap();
        std::fs::write(&agy_bin, b"").unwrap();
        let agy_transcript = agy_root
            .join("config")
            .join("profile")
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(AGY_SID)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(agy_transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &agy_transcript,
            [
                r#"{"type":"USER_INPUT","source":"SYSTEM","text":"<COMPACTED_HISTORY>chunk 1</COMPACTED_HISTORY>"}"#,
                r#"{"type":"PLANNER_RESPONSE","text":"<COMPACTED_HISTORY>ignore planner</COMPACTED_HISTORY>"}"#,
                r#"{"type":"TOOL_RESULT","text":"<COMPACTED_HISTORY>ignore tool result</COMPACTED_HISTORY>"}"#,
                r#"{"type":"MESSAGE","source":"MODEL","text":"<COMPACTED_HISTORY>ignore model</COMPACTED_HISTORY>"}"#,
                r#"{"type":"CONTEXT_INJECTION","content":{"parts":[{"text":"<COMPACTED_HISTORY>chunk 2</COMPACTED_HISTORY>"}]}}"#,
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();

        sqlx::query("UPDATE agent_metadata SET enabled = 1, command_override = ? WHERE backend = 'antigravity'")
            .bind(agy_bin.to_string_lossy().as_ref())
            .execute(app.services.database.pool())
            .await
            .unwrap();

        SqliteTeamRepository::new(app.services.database.pool().clone())
            .create_team(&TeamRow {
                id: TEAM.into(),
                user_id: LOCAL_USER.into(),
                name: "Four-backend compaction team".into(),
                workspace: workspace.to_string_lossy().into_owned(),
                workspace_mode: "shared".into(),
                agents: json!([
                    {"slot_id":"lead","name":"Lead","role":"lead","conversation_id":LEAD,"backend":"antigravity","model":"picked-model"},
                    {"slot_id":"aionrs-worker","name":"AionWorker","role":"teammate","conversation_id":AIONRS_WORKER,"backend":"aionrs","model":"gpt-5"},
                    {"slot_id":"agy-worker","name":"AgyWorker","role":"teammate","conversation_id":AGY_WORKER,"backend":"antigravity","model":"picked-model"}
                ])
                .to_string(),
                lead_agent_id: Some("lead".into()),
                session_mode: Some("yolo".into()),
                agents_version: "initial".into(),
                created_at: 1,
                updated_at: 1,
                project_id: None,
                folder_id: None,
            })
            .await
            .unwrap();

        app.seed(
            LOCAL_USER,
            LEAD,
            "antigravity",
            json!({
                "workspace": workspace, "backend": "antigravity", "current_model_id": "picked-model",
                "session_mode": "yolo", "teamId": TEAM, "teamAgentSlotId": "lead", "teamRole": "lead"
            }),
        )
        .await;

        // AionRS teammate: persisted compact_count=2 with microcompact_count=9 (must sync 2, NOT 11; 0 acp_session rows).
        app.seed(
            LOCAL_USER,
            AIONRS_WORKER,
            "aionrs",
            json!({
                "workspace": workspace,
                "backend": "aionrs",
                "session_mode": "yolo",
                "teamId": TEAM,
                "teamAgentSlotId": "aionrs-worker",
                "teamRole": "teammate",
                "aionrs_context_usage": {
                    "used": 45000,
                    "size": 200000,
                    "_meta": {
                        "source": "provider_exact",
                        "estimated": false,
                        "compact_count": 2,
                        "microcompact_count": 9
                    }
                }
            }),
        )
        .await;

        // AGY teammate bound to AGY_SID matching our portable transcript fixture.
        app.seed(
            LOCAL_USER,
            AGY_WORKER,
            "antigravity",
            json!({
                "workspace": workspace, "backend": "antigravity", "current_model_id": "picked-model",
                "session_mode": "yolo", "teamId": TEAM, "teamAgentSlotId": "agy-worker", "teamRole": "teammate"
            }),
        )
        .await;
        app.anchors
            .update_session_id_for_user(LOCAL_USER, AGY_WORKER, AGY_SID)
            .await
            .unwrap();

        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;

        // 1. Wake AionRS teammate: pre-wake sync reads compact_count=2 (excluding microcompact_count=9)
        //    and injects the one-time yellow reminder without creating any acp_session row.
        app.script.replies.lock().unwrap().push_back(Reply::Text);
        assert_response(
            &app.router,
            request(
                "POST",
                &format!("/api/teams/{TEAM}/agents/aionrs-worker/messages"),
                r#"{"content":"finish aionrs module"}"#,
                None,
            ),
            StatusCode::OK,
        )
        .await;
        timeout(WAIT, async {
            loop {
                if app
                    .script
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, p)| p.contains("finish aionrs module"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("aionrs teammate wake timed out");

        let aionrs_prompt = app
            .script
            .prompts
            .lock()
            .unwrap()
            .iter()
            .find(|(_, p)| p.contains("finish aionrs module"))
            .unwrap()
            .1
            .clone();
        assert!(
            aionrs_prompt.contains("【上下文黄灯收尾提醒】你当前上下文已累计触发 2 次自动压缩（达到黄灯水位 2 次）"),
            "AionRS teammate should sync compact_count=2 (excluding microcompact_count=9) before wake:\n{aionrs_prompt}"
        );
        let aionrs_snap = slot_snapshot(&app, "aionrs-worker").await;
        assert_eq!(aionrs_snap["compaction_count"], 2);
        assert_eq!(aionrs_snap["context_warning"], "yellow");
        assert!(
            app.anchors.get_for_user(LOCAL_USER, AIONRS_WORKER).await.unwrap().is_none(),
            "AionRS compaction sync must NEVER create an acp_session row"
        );

        // 2. Wake AGY teammate: pre-wake scanner reads portable `antigravity-cli/brain/<sid>` transcript,
        //    counts 2 real blocks (ignoring PLANNER_RESPONSE/TOOL_RESULT/MODEL), syncs count=2, and injects reminder.
        app.script.replies.lock().unwrap().push_back(Reply::Text);
        assert_response(
            &app.router,
            request(
                "POST",
                &format!("/api/teams/{TEAM}/agents/agy-worker/messages"),
                r#"{"content":"finish agy module"}"#,
                None,
            ),
            StatusCode::OK,
        )
        .await;
        timeout(WAIT, async {
            loop {
                if app
                    .script
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(_, p)| p.contains("finish agy module"))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("agy teammate wake timed out");

        let agy_prompt = app
            .script
            .prompts
            .lock()
            .unwrap()
            .iter()
            .find(|(_, p)| p.contains("finish agy module"))
            .unwrap()
            .1
            .clone();
        assert!(
            agy_prompt.contains("【上下文黄灯收尾提醒】你当前上下文已累计触发 2 次自动压缩（达到黄灯水位 2 次）"),
            "AGY teammate should sync portable transcript count=2 before wake:\n{agy_prompt}"
        );
        let agy_snap = slot_snapshot(&app, "agy-worker").await;
        assert_eq!(agy_snap["compaction_count"], 2);
        assert_eq!(agy_snap["context_warning"], "yellow");

        // 3. Manual `/compact` on lead (0 -> 1) followed by an out-of-turn spontaneous
        //    `SessionEvent::ContextCompacted` observed by `BackgroundStreamWatcher` ->
        //    `OnConversationCompactionObserved` hook (1 -> 2, yellow) without a team wake.
        // Wait for both workers AND lead to finish their turns and idle notifications first.
        timeout(WAIT, async {
            loop {
                let unread: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND read = 0",
                )
                .bind(TEAM)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();
                let all_idle = [AIONRS_WORKER, AGY_WORKER, LEAD].iter().all(|cid| {
                    app.services.conversation_service.runtime_state().active_turn_id_for(cid).is_none()
                        && app
                            .services
                            .worker_task_manager
                            .get_task(cid)
                            .is_some_and(|a| a.status() == Some(aionui_common::ConversationStatus::Finished))
                });
                if unread == 0 && all_idle {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for team quiescence before lead manual /compact");
        app.script
            .replies_by_conv
            .lock()
            .unwrap()
            .entry(LEAD.to_owned())
            .or_default()
            .push_back(Reply::CompactThenText(1));
        let prompts_before_lead_compact = app.script.prompts.lock().unwrap().len();
        assert_response(
            &app.router,
            request(
                "POST",
                &format!("/api/teams/{TEAM}/agents/lead/messages"),
                r#"{"content":"/compact"}"#,
                None,
            ),
            StatusCode::OK,
        )
        .await;
        timeout(WAIT, async {
            loop {
                let saw_compact = app
                    .script
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .skip(prompts_before_lead_compact)
                    .any(|(_, p)| p == "/compact");
                let unread: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'lead' AND read = 0",
                )
                .bind(TEAM)
                .fetch_one(app.services.database.pool())
                .await
                .unwrap();
                if saw_compact
                    && unread == 0
                    && slot_snapshot(&app, "lead").await["compaction_count"] == 1
                    && app.services.conversation_service.runtime_state().active_turn_id_for(LEAD).is_none()
                    && app
                        .services
                        .worker_task_manager
                        .get_task(LEAD)
                        .is_some_and(|a| a.status() == Some(aionui_common::ConversationStatus::Finished))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("lead manual /compact must update team compaction_count to 1");

        // Now lead is idle with an active BackgroundStreamWatcher. Emit an out-of-turn
        // `SessionEvent::ContextCompacted` frame directly from the backend stream.
        let lead_sender = app
            .script
            .senders_by_conv
            .lock()
            .unwrap()
            .get(LEAD)
            .cloned()
            .expect("lead scripted sender must be registered");
        lead_sender
            .send(SessionEnvelope {
                session_id: LEAD.to_owned(),
                turn_gen: 1,
                event: SessionEvent::ContextCompacted {
                    trigger: Some("manual".into()),
                    pre_tokens: Some(120_000),
                    post_tokens: Some(18_000),
                },
            })
            .unwrap();
        timeout(WAIT, async {
            loop {
                let snap = slot_snapshot(&app, "lead").await;
                if snap["compaction_count"] == 2 && snap["context_warning"] == "yellow" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("out-of-turn BackgroundStreamWatcher ContextCompacted must update team compaction_count to 2");

        stop_team(&app).await;
    })
    .await
    .expect("AionRS microcompact exclusion, AGY portable transcript, and direct compact acceptance");
}

#[tokio::test]
async fn team_module_completion_without_handoff_auto_resets_and_delivers_deferred_downstream_wake() {
    timeout(APP_TEST_TIMEOUT, async {
        const DOWNSTREAM_SUBJECT: &str = "Automatic downstream module";

        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("team-automatic-reset");
        std::fs::create_dir_all(&workspace).unwrap();
        seed_team(&app, &workspace).await;
        assert_response(
            &app.router,
            request("POST", &format!("/api/teams/{TEAM}/session"), "", None),
            StatusCode::OK,
        )
        .await;

        let lead_token = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, LEAD, Some(TEAM))
            .unwrap()
            .token;
        let (entered, turn_started) = oneshot::channel();
        let (finish, wait_for_finish) = oneshot::channel();
        app.script
            .replies_by_conv
            .lock()
            .unwrap()
            .entry(WORKER.to_owned())
            .or_default()
            .push_back(Reply::Pause(None, entered, wait_for_finish));

        let t1 = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_create",
                json!({ "subject": "Automatic source module", "owner": "worker" }),
            ),
            StatusCode::OK,
        )
        .await["data"]["task"]["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        timeout(WAIT, turn_started).await.unwrap().unwrap();
        let old_session_id = app.anchor(LOCAL_USER, WORKER).await.session_id.unwrap();
        assert_eq!(old_session_id, OLD_ID);
        assert!(
            app.script
                .prompts
                .lock()
                .unwrap()
                .iter()
                .any(|(sid, prompt)| sid == &old_session_id && prompt.contains("Automatic source module"))
        );
        assert_eq!(
            assert_response(
                &app.router,
                tool_request(
                    LEAD,
                    &lead_token,
                    "team_task_update",
                    json!({ "task_id": t1, "status": "in_progress" }),
                ),
                StatusCode::OK,
            )
            .await["data"]["task"]["status"],
            "in_progress"
        );
        let downstream = assert_response(
            &app.router,
            tool_request(
                LEAD,
                &lead_token,
                "team_task_create",
                json!({ "subject": DOWNSTREAM_SUBJECT, "owner": "worker", "blocked_by": [t1] }),
            ),
            StatusCode::OK,
        )
        .await["data"]["task"]
            .clone();
        assert_eq!(downstream["status"], "pending");
        assert_eq!(downstream["owner"], "worker");
        assert_eq!(downstream["blocked_by"], json!([t1]));
        let downstream_task_id = downstream["task_id"].as_str().unwrap();
        let assignment = format!("Task assigned to you (#{downstream_task_id})");

        let worker_token = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, WORKER, Some(TEAM))
            .unwrap()
            .token;
        assert_response(
            &app.router,
            tool_request(
                WORKER,
                &worker_token,
                "team_task_update",
                json!({ "task_id": t1, "status": "completed" }),
            ),
            StatusCode::OK,
        )
        .await;

        let locked = slot_snapshot(&app, "worker").await;
        assert_eq!(locked["awaiting_context_reset"], true);
        assert_eq!(locked["completed_module_task_id"], t1);
        assert_eq!(locked["context_reset_epoch"], 0);
        assert_eq!(
            app.anchor(LOCAL_USER, WORKER).await.session_id.as_deref(),
            Some(old_session_id.as_str())
        );
        let premature_wakes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mailbox WHERE team_id = ? AND to_agent_id = 'worker' AND instr(content, ?) > 0",
        )
        .bind(TEAM)
        .bind(&assignment)
        .fetch_one(app.services.database.pool())
        .await
        .unwrap();
        assert_eq!(premature_wakes, 0);
        finish.send(()).unwrap();

        let settled = timeout(WAIT, async {
            loop {
                let snapshot = slot_snapshot(&app, "worker").await;
                if snapshot["context_reset_epoch"] == 1 {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker did not automatically reset after the completion turn");
        assert_eq!(settled["awaiting_context_reset"], false);
        assert_eq!(settled["context_reset_epoch"], 1);
        assert!(settled["auto_reset_blocked_reason"].is_null());

        let (new_session_id, prompt) = timeout(WAIT, async {
            loop {
                let delivery = app
                    .script
                    .prompts
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(_, prompt)| prompt.contains(&assignment))
                    .cloned();
                if let Some(delivery) = delivery {
                    break delivery;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deferred downstream task was not sent");
        assert_ne!(new_session_id, old_session_id);
        assert!(prompt.contains(DOWNSTREAM_SUBJECT));
        assert!(prompt.contains("# You are a Team Member"));
        assert!(prompt.contains("## Team Governance"));
        wait_for_idle_worker(&app).await;
        assert_eq!(
            app.anchor(LOCAL_USER, WORKER).await.session_id.as_deref(),
            Some(new_session_id.as_str())
        );

        stop_team(&app).await;
    })
    .await
    .expect("automatic module reset and deferred downstream wake acceptance");
}

const GLOBAL_IDLE: &str = "/api/settings/leader-idle-reset-policy";
const TEAM_IDLE: &str = "/api/teams/reset-team/leader-idle-reset-policy";

async fn idle_app() -> App {
    let app = App::new(IdentityMode::Local, false).await;
    let workspace = app.dir.path().join("team-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    seed_team(&app, &workspace).await;
    app
}

async fn put_idle(app: &App, path: &str, body: Value) {
    let reply = assert_response(
        &app.router,
        request("PUT", path, &body.to_string(), None),
        StatusCode::OK,
    )
    .await;
    assert_eq!(reply, json!({"success":true,"data":body}));
    assert_eq!(
        assert_response(&app.router, request("GET", path, "", None), StatusCode::OK).await,
        reply
    );
}

async fn enable_idle(app: &App) {
    put_idle(
        app,
        GLOBAL_IDLE,
        json!({"enabled":true,"idle_hours":1,"require_no_active_tasks":true}),
    )
    .await;
    sqlx::query("INSERT INTO messages (id,conversation_id,type,content,hidden,created_at) VALUES ('cron-history',?,'text','{}',1,100)")
        .bind(LEAD).execute(app.services.database.pool()).await.unwrap();
}

#[tokio::test]
async fn leader_idle_settings_strict_owner_and_generic_preferences_isolation() {
    let app = idle_app().await;
    for (path, expected) in [
        (
            GLOBAL_IDLE,
            json!({"enabled":false,"idle_hours":12,"require_no_active_tasks":true}),
        ),
        (TEAM_IDLE, json!({"mode":"inherit"})),
    ] {
        assert_eq!(
            assert_response(&app.router, request("GET", path, "", None), StatusCode::OK).await["data"],
            expected
        );
    }
    for (path, bad) in [
        (
            GLOBAL_IDLE,
            json!({"enabled":true,"idle_hours":0,"require_no_active_tasks":true}),
        ),
        (
            GLOBAL_IDLE,
            json!({"enabled":true,"idle_hours":721,"require_no_active_tasks":true}),
        ),
        (
            GLOBAL_IDLE,
            json!({"enabled":true,"idle_hours":12,"require_no_active_tasks":true,"unknown":1}),
        ),
        (TEAM_IDLE, json!({"mode":"custom","idle_hours":12})),
        (TEAM_IDLE, json!({"mode":"disabled","idle_hours":12})),
        (TEAM_IDLE, json!({"mode":"invalid"})),
        (
            TEAM_IDLE,
            json!({"mode":"custom","idle_hours":721,"require_no_active_tasks":false}),
        ),
        ("/api/settings/client", json!({"server.leader_idle_reset.global":null})),
    ] {
        let res = app
            .router
            .clone()
            .oneshot(request("PUT", path, &bad.to_string(), None))
            .await
            .unwrap();
        assert!(
            matches!(res.status(), StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY),
            "{bad}: {}",
            res.status()
        );
    }
    enable_idle(&app).await;
    put_idle(
        &app,
        TEAM_IDLE,
        json!({"mode":"custom","idle_hours":720,"require_no_active_tasks":false}),
    )
    .await;
    let prefs = assert_response(
        &app.router,
        request("GET", "/api/settings/client", "", None),
        StatusCode::OK,
    )
    .await;
    assert!(!prefs.to_string().contains("server.leader_idle_reset"));
    let filtered = assert_response(
        &app.router,
        request(
            "GET",
            "/api/settings/client?keys=server.leader_idle_reset.global",
            "",
            None,
        ),
        StatusCode::OK,
    )
    .await;
    assert!(!filtered.to_string().contains("server.leader_idle_reset"));
    put_idle(&app, TEAM_IDLE, json!({"mode":"disabled"})).await;
    app.team.sweep_idle_leaders(100_000_000).await.unwrap();
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    put_idle(&app, TEAM_IDLE, json!({"mode":"inherit"})).await;
    put_idle(&app, TEAM_IDLE, json!({"mode":"disabled"})).await;
    app.team.remove_team(LOCAL_USER, TEAM).await.unwrap();
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM client_preferences WHERE user_id=? AND key LIKE 'server.leader_idle_reset.%'",
    )
    .bind(LOCAL_USER)
    .fetch_all(app.services.database.pool())
    .await
    .unwrap();
    assert_eq!(keys, ["server.leader_idle_reset.global"]);
}

#[tokio::test]
async fn leader_idle_sweep_respects_hidden_time_unread_tasks_and_archive_then_manual_clears_receipt() {
    let app = idle_app().await;
    let pool = app.services.database.pool();
    enable_idle(&app).await;
    let now = 3_600_100;
    app.team.sweep_idle_leaders(now - 1).await.unwrap();
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    add_unread(&app, "worker", "block", "pending", 10).await;
    app.team.sweep_idle_leaders(now).await.unwrap();
    assert!(!read_flag(&app, "block").await);
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    sqlx::query("UPDATE mailbox SET read=1").execute(pool).await.unwrap();
    sqlx::query("INSERT INTO team_tasks (id,team_id,subject,status,blocked_by,blocks,created_at,updated_at) VALUES ('task',?,'busy','in_progress','[]','[]',1,5)").bind(TEAM).execute(pool).await.unwrap();
    for status in ["in_progress", "pending"] {
        sqlx::query("UPDATE team_tasks SET status=?")
            .bind(status)
            .execute(pool)
            .await
            .unwrap();
        app.team.sweep_idle_leaders(now).await.unwrap();
        assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    }
    put_idle(
        &app,
        TEAM_IDLE,
        json!({"mode":"custom","idle_hours":1,"require_no_active_tasks":false}),
    )
    .await;
    sqlx::query("UPDATE teams SET archived_at=1")
        .execute(pool)
        .await
        .unwrap();
    app.team.sweep_idle_leaders(now).await.unwrap();
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    sqlx::query("UPDATE teams SET archived_at=NULL")
        .execute(pool)
        .await
        .unwrap();
    let mut events = app.services.event_bus.subscribe();
    app.team.sweep_idle_leaders(now).await.unwrap();
    let receipt = json!({"reason":"idle_timeout","idle_hours":1,"reset_at_ms":now});
    assert!(app.anchor(LOCAL_USER, LEAD).await.session_id.is_none());
    let mut changed = false;
    while let Ok(evt) = events.try_recv() {
        if evt.name == "team.agentGovernanceChanged" && evt.data["slot_id"] == "lead" {
            assert_eq!(evt.data["last_auto_idle_reset"], receipt);
            changed = true;
        }
    }
    assert!(changed);
    let notices: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE conversation_id=? AND content LIKE '%idle_timeout%'")
            .bind(LEAD)
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(notices, 1);
    let reconnected = app.rebuilt_router().await;
    let team = assert_response(
        &reconnected,
        request("GET", "/api/teams/reset-team", "", None),
        StatusCode::OK,
    )
    .await;
    assert_eq!(team["data"]["assistants"][0]["last_auto_idle_reset"], receipt);
    team_context(
        &app,
        "lead",
        "self-reset",
        json!({"idempotency_key":"owner-followup"}),
        StatusCode::OK,
    )
    .await;
    assert!(slot_snapshot(&app, "lead").await.get("last_auto_idle_reset").is_none());
    assert!(app.script.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn leader_idle_sweep_preserves_pause_after_cancelled_turn() {
    let app = idle_app().await;
    enable_idle(&app).await;
    let (entered, started) = oneshot::channel();
    let (release, finish) = oneshot::channel();
    app.script
        .replies_by_conv
        .lock()
        .unwrap()
        .entry(LEAD.into())
        .or_default()
        .push_back(Reply::Pause(None, entered, finish));
    let sent = assert_response(
        &app.router,
        request(
            "POST",
            &format!("/api/teams/{TEAM}/agents/lead/messages"),
            r#"{"content":"pause before idle sweep"}"#,
            None,
        ),
        StatusCode::OK,
    )
    .await;
    timeout(WAIT, started).await.unwrap().unwrap();
    let run = sent["data"]["run"]["team_run_id"].as_str().unwrap();
    app.team
        .pause_slot_work(LOCAL_USER, TEAM, run, "lead", None)
        .await
        .unwrap();
    release.send(()).unwrap();
    wait_for_mailbox_reads(&app, &[sent["data"]["message_id"].as_str().unwrap()]).await;
    let state = async || {
        app.team
            .get_run_state(LOCAL_USER, TEAM)
            .await
            .unwrap()
            .slot_work
            .into_iter()
            .find(|s| s.slot_id == "lead")
            .unwrap()
            .state
    };
    assert_eq!(state().await, aionui_api_types::TeamSlotWorkState::Paused);
    assert!(app.anchor(LOCAL_USER, LEAD).await.session_id.is_some());
    app.team
        .sweep_idle_leaders(aionui_common::now_ms() + 3_700_000)
        .await
        .unwrap();
    assert!(app.anchor(LOCAL_USER, LEAD).await.session_id.is_none());
    assert_eq!(state().await, aionui_api_types::TeamSlotWorkState::Paused);
    stop_team(&app).await;
}

#[tokio::test]
async fn leader_idle_live_unmount_silent_then_normal_wake() {
    let app = idle_app().await;
    app.team.ensure_session(LOCAL_USER, TEAM).await.unwrap();
    enable_idle(&app).await;
    let before = app.script.builds.lock().unwrap().len();
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    assert!(app.services.worker_task_manager.get_task(LEAD).is_some());
    app.team.sweep_idle_leaders(aionui_common::now_ms()).await.unwrap();
    assert!(app.services.worker_task_manager.get_task(LEAD).is_some());
    app.team
        .sweep_idle_leaders(aionui_common::now_ms() + 3_700_000)
        .await
        .unwrap();
    assert!(app.services.worker_task_manager.get_task(LEAD).is_none());
    assert!(app.anchor(LOCAL_USER, LEAD).await.session_id.is_none());
    assert_eq!(app.script.builds.lock().unwrap().len(), before);
    assert!(app.script.prompts.lock().unwrap().is_empty());
    send_idle_wake(&app).await;
    stop_team(&app).await;
}

fn lead_seat(app: &App) -> aionui_ai_agent::team_seat::TeamSeatIdentity {
    let auth = &app.services.runtime_token_service;
    let registry = auth.team_seats();
    let seat = registry.current(LOCAL_USER, LEAD).expect("live lead seat");
    assert_eq!(seat.slot_id, "lead");
    assert_eq!(seat.team_id, TEAM);
    let builds = app.script.team_builds.lock().unwrap();
    let build = builds.get(LEAD).unwrap();
    let claims = auth
        .validate_for_runtime(build.token.as_deref(), LOCAL_USER, LEAD, RuntimeTokenScope::TeamCall)
        .unwrap();
    assert_eq!(claims.team_seat.as_ref(), Some(&seat));
    let mcp = registry
        .runtime_mcp_config(&seat, build.mcp.as_ref().expect("team MCP config"), false)
        .expect("live MCP credential");
    assert!(!mcp.token.is_empty() && mcp.port != 0);
    seat
}

async fn wait_for_lead_prompt(app: &App, marker: &str) -> String {
    timeout(WAIT, async {
        loop {
            let delivery = app
                .script
                .prompts
                .lock()
                .unwrap()
                .iter()
                .find(|(_, prompt)| prompt.contains(marker))
                .cloned();
            if let Some((sid, prompt)) = delivery {
                assert!(prompt.contains("# You are the Team Leader") && prompt.contains("## Team Governance"));
                return sid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("lead prompt missing")
}

#[tokio::test]
async fn leader_idle_teammate_wake_after_unmount_or_receipt_rollback() {
    for rollback in [false, true] {
        let app = idle_app().await;
        app.team.attach_agent_runtime(LOCAL_USER, TEAM, "worker").await.unwrap();
        app.team.ensure_session(LOCAL_USER, TEAM).await.unwrap();
        assert!(app.services.worker_task_manager.get_task(WORKER).is_some());
        let old = lead_seat(&app);
        enable_idle(&app).await;
        if rollback {
            sqlx::query(
                "CREATE TRIGGER reject_idle BEFORE UPDATE OF agents ON teams
                WHEN NEW.agents LIKE '%last_auto_idle_reset%' BEGIN SELECT RAISE(ABORT,'receipt unavailable'); END",
            )
            .execute(app.services.database.pool())
            .await
            .unwrap();
        }
        app.team
            .sweep_idle_leaders(aionui_common::now_ms() + 3_700_000)
            .await
            .unwrap();
        assert!(app.services.worker_task_manager.get_task(LEAD).is_none());
        assert!(!app.services.runtime_token_service.team_seats().is_current(&old));
        assert_eq!(
            app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(),
            rollback.then_some(OLD_ID)
        );
        assert_eq!(
            slot_snapshot(&app, "lead").await.get("last_auto_idle_reset").is_none(),
            rollback
        );
        let token = app
            .services
            .runtime_token_service
            .issue_for_runtime(LOCAL_USER, WORKER, Some(TEAM))
            .unwrap()
            .token;
        assert_response(
            &app.router,
            tool_request(
                WORKER,
                &token,
                "team_send_message",
                json!({"to":"lead","message":"wake via worker"}),
            ),
            StatusCode::OK,
        )
        .await;
        let sid = wait_for_lead_prompt(&app, "wake via worker").await;
        assert_eq!(sid == OLD_ID, rollback);
        assert_ne!(lead_seat(&app), old);
        // The backend records the prompt before the scheduler settles the batch.
        timeout(WAIT, async {
            loop {
                let snapshot = slot_snapshot(&app, "lead").await;
                let status = &snapshot["leader_context_reset"]["availability"];
                if status != "busy" {
                    assert_eq!(status, "ready");
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("lead did not settle after the mailbox turn");
        stop_team(&app).await;
    }
}

#[tokio::test]
async fn leader_idle_ui_warmup_before_post() {
    let app = idle_app().await;
    enable_idle(&app).await;
    assert_response(
        &app.router,
        request("POST", "/api/teams/reset-team/session", "", None),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        slot_snapshot(&app, "lead").await["last_auto_idle_reset"]["reason"],
        "idle_timeout"
    );
    assert_eq!(app.script.builds.lock().unwrap()[0].0, None);
    send_idle_wake(&app).await;
    assert_ne!(wait_for_lead_prompt(&app, "wake after idle").await, OLD_ID);
    stop_team(&app).await;
}

#[tokio::test]
async fn leader_idle_directed_message_only_resets_target_lead() {
    for target in ["lead", "worker"] {
        let app = idle_app().await;
        enable_idle(&app).await;
        assert_response(
            &app.router,
            request(
                "POST",
                &format!("/api/teams/reset-team/agents/{target}/messages"),
                r#"{"content":"direct wake"}"#,
                None,
            ),
            StatusCode::OK,
        )
        .await;
        if target == "lead" {
            assert_ne!(wait_for_lead_prompt(&app, "direct wake").await, OLD_ID);
            assert_eq!(
                slot_snapshot(&app, "lead").await["last_auto_idle_reset"]["reason"],
                "idle_timeout"
            );
        } else {
            wait_for_idle_worker(&app).await;
            assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
        }
        stop_team(&app).await;
    }
}

async fn send_idle_wake(app: &App) {
    assert_response(
        &app.router,
        request(
            "POST",
            "/api/teams/reset-team/messages",
            r#"{"content":"wake after idle"}"#,
            None,
        ),
        StatusCode::OK,
    )
    .await;
    timeout(WAIT, async {
        while app.script.prompts.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        slot_snapshot(app, "lead").await["last_auto_idle_reset"]["reason"],
        "idle_timeout"
    );
    assert_ne!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
}

#[tokio::test]
async fn leader_idle_team_post_and_cron_lazy_check_only_lead() {
    let app = idle_app().await;
    enable_idle(&app).await;
    assert!(
        app.team
            .before_existing_cron(LOCAL_USER, WORKER, aionui_common::now_ms())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    let turn = app
        .team
        .before_existing_cron(LOCAL_USER, LEAD, aionui_common::now_ms())
        .await
        .unwrap()
        .unwrap();
    assert!(turn.role_prompt.as_ref().unwrap().contains("# You are the Team Leader"));
    assert_eq!(app.script.builds.lock().unwrap()[0].0, None);
    assert_ne!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    assert!(app.script.prompts.lock().unwrap().is_empty());
    drop(turn);
    stop_team(&app).await;
    let second = idle_app().await;
    enable_idle(&second).await;
    send_idle_wake(&second).await;
    stop_team(&second).await;
}

fn lead_job() -> aionui_cron::types::CronJob {
    use aionui_cron::types::{CreatedBy, CronJob, CronSchedule, ExecutionMode};
    CronJob {
        id: "lead-cron".into(),
        user_id: LOCAL_USER.into(),
        name: "Lead check".into(),
        enabled: true,
        schedule: CronSchedule::Every {
            every_ms: 60000,
            description: None,
        },
        message: "cron lead dispatch".into(),
        execution_mode: ExecutionMode::Existing,
        agent_config: None,
        conversation_id: LEAD.into(),
        conversation_title: None,
        agent_type: "antigravity".into(),
        created_by: CreatedBy::User,
        skill_content: None,
        description: None,
        created_at: 1,
        updated_at: 2,
        next_run_at: None,
        last_run_at: None,
        last_status: None,
        last_error: None,
        run_count: 0,
        retry_count: 0,
        max_retries: 3,
        queue_enabled: false,
    }
}

#[tokio::test]
async fn leader_idle_existing_cron_reattaches_live_and_previously_unloaded_lead() {
    use aionui_cron::executor::ExecutionResult;
    for swept in [false, true] {
        let app = idle_app().await;
        app.team.ensure_session(LOCAL_USER, TEAM).await.unwrap();
        let old = lead_seat(&app);
        enable_idle(&app).await;
        if swept {
            app.team
                .sweep_idle_leaders(aionui_common::now_ms() + 3_700_000)
                .await
                .unwrap();
            assert!(app.services.worker_task_manager.get_task(LEAD).is_none());
            assert!(app.anchor(LOCAL_USER, LEAD).await.session_id.is_none());
            put_idle(&app, TEAM_IDLE, json!({"mode":"disabled"})).await;
        }
        let executor = app
            .services
            .cron_executor(Some(app.team.clone()), || aionui_common::now_ms() + 3_700_000);
        let job = lead_job();
        let (entered, started) = oneshot::channel();
        let (finish, release) = oneshot::channel();
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Pause(None, entered, release));
        let run = executor.execute(&job);
        tokio::pin!(run);
        tokio::select! {
            result = &mut run => panic!("cron returned before dispatch: {result:?}"),
            started = timeout(WAIT, started) => started.unwrap().unwrap(),
        }
        let seat = lead_seat(&app);
        assert_ne!(seat, old);
        assert_eq!(app.script.builds.lock().unwrap().last().unwrap().0, None);
        let sid = wait_for_lead_prompt(&app, "cron lead dispatch").await;
        assert_ne!(sid, OLD_ID);
        assert_eq!(
            slot_snapshot(&app, "lead").await["last_auto_idle_reset"]["reason"],
            "idle_timeout"
        );
        app.team
            .sweep_idle_leaders(aionui_common::now_ms() + 7_500_000)
            .await
            .unwrap();
        assert_eq!(lead_seat(&app), seat);
        assert!(matches!(executor.execute(&job).await, ExecutionResult::Retrying { .. }));
        finish.send(()).unwrap();
        let success = ExecutionResult::Success {
            delivery: None,
            conversation_id: LEAD.into(),
        };
        assert_eq!(timeout(WAIT, run).await.unwrap(), success);
        assert_eq!(
            app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(),
            Some(sid.as_str())
        );
        let hidden: Vec<bool> = sqlx::query_scalar(
            "SELECT hidden FROM messages WHERE conversation_id=? AND position='right' AND content LIKE '%cron lead dispatch%'",
        )
        .bind(LEAD)
        .fetch_all(app.services.database.pool())
        .await
        .unwrap();
        assert_eq!(hidden, [true]);
        let next = app
            .services
            .cron_executor(Some(app.team.clone()), aionui_common::now_ms);
        assert_eq!(timeout(WAIT, next.execute(&job)).await.unwrap(), success);
        assert_eq!(lead_seat(&app), seat);
        {
            let prompts = app.script.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 2);
            assert_eq!(prompts[1].0, sid);
            assert!(!prompts[1].1.contains("# You are the Team Leader"));
        }
        stop_team(&app).await;
    }
}

#[tokio::test]
async fn leader_idle_existing_cron_does_not_dispatch_archived_lead_as_standalone() {
    let app = idle_app().await;
    enable_idle(&app).await;
    sqlx::query("UPDATE teams SET archived_at=1 WHERE id=?")
        .bind(TEAM)
        .execute(app.services.database.pool())
        .await
        .unwrap();
    let executor = app
        .services
        .cron_executor(Some(app.team.clone()), aionui_common::now_ms);
    let result = executor.execute(&lead_job()).await;
    assert!(
        matches!(result, aionui_cron::executor::ExecutionResult::Error { ref message } if message.contains("runtime is not ready")),
        "{result:?}"
    );
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    assert!(app.script.builds.lock().unwrap().is_empty());
    assert!(app.script.prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn leader_idle_existing_cron_fails_closed_on_attach_failure() {
    let app = idle_app().await;
    enable_idle(&app).await;
    app.script.fail_next_build.store(true, Ordering::Relaxed);
    let executor = app
        .services
        .cron_executor(Some(app.team.clone()), aionui_common::now_ms);
    let result = timeout(WAIT, executor.execute(&lead_job())).await.unwrap();
    assert!(
        matches!(result, aionui_cron::executor::ExecutionResult::Error { .. }),
        "{result:?}"
    );
    assert!(app.script.prompts.lock().unwrap().is_empty());
    assert!(
        app.services
            .runtime_token_service
            .team_seats()
            .current(LOCAL_USER, LEAD)
            .is_none()
    );
}

#[tokio::test]
async fn leader_idle_conversation_claim_and_receipt_failure_preserve_old_anchor() {
    let app = idle_app().await;
    enable_idle(&app).await;
    let pool = app.services.database.pool();
    let runtime = app.services.conversation_service.runtime_state();
    let claim = runtime.try_claim_turn(WORKER, "busy-direct-cron").unwrap();
    app.team.sweep_idle_leaders(3_600_100).await.unwrap();
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    drop(claim);
    sqlx::query(
        "CREATE TRIGGER reject_idle BEFORE UPDATE OF agents ON teams
        WHEN NEW.agents LIKE '%last_auto_idle_reset%' BEGIN SELECT RAISE(ABORT,'receipt unavailable'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    app.team.sweep_idle_leaders(3_600_100).await.unwrap();
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    assert!(slot_snapshot(&app, "lead").await.get("last_auto_idle_reset").is_none());
    sqlx::query("DROP TRIGGER reject_idle").execute(pool).await.unwrap();
    app.team.sweep_idle_leaders(3_600_100).await.unwrap();
    assert!(app.anchor(LOCAL_USER, LEAD).await.session_id.is_none());
}

#[tokio::test]
async fn leader_idle_missing_invalid_and_future_evidence_never_clear() {
    let app = idle_app().await;
    put_idle(
        &app,
        TEAM_IDLE,
        json!({"mode":"custom","idle_hours":1,"require_no_active_tasks":false}),
    )
    .await;
    let pool = app.services.database.pool();
    app.team.sweep_idle_leaders(3_600_100).await.unwrap();
    assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    add_unread(&app, "lead", "old", "already read", 10).await;
    sqlx::query("UPDATE mailbox SET read=1").execute(pool).await.unwrap();
    for timestamp in [0, -1, 9_999_999] {
        sqlx::query("INSERT OR REPLACE INTO messages (id,conversation_id,type,content,hidden,created_at) VALUES ('bad',?,'text','{}',1,?)")
            .bind(WORKER).bind(timestamp).execute(pool).await.unwrap();
        app.team.sweep_idle_leaders(3_600_100).await.unwrap();
        assert_eq!(app.anchor(LOCAL_USER, LEAD).await.session_id.as_deref(), Some(OLD_ID));
    }
}

#[tokio::test]
async fn manual_reset_resumes_paused_queue_after_turn_exit() {
    let app = App::new(IdentityMode::Local, false).await;
    let workspace = app.dir.path().join("paused-queue");
    std::fs::create_dir_all(&workspace).unwrap();
    seed_team(&app, &workspace).await;
    let (entered, started) = oneshot::channel();
    let (release, finish) = oneshot::channel();
    app.script
        .replies_by_conv
        .lock()
        .unwrap()
        .entry(WORKER.into())
        .or_default()
        .push_back(Reply::Pause(None, entered, finish));
    let send = async |content: &str| {
        assert_response(
            &app.router,
            request(
                "POST",
                &format!("/api/teams/{TEAM}/agents/worker/messages"),
                &json!({"content":content}).to_string(),
                None,
            ),
            StatusCode::OK,
        )
        .await["data"]
            .clone()
    };
    let first = send("first claimed").await;
    timeout(WAIT, started).await.unwrap().unwrap();
    let next = send("queued for fresh context").await;
    let run = first["run"]["team_run_id"].as_str().unwrap();
    assert_response(
        &app.router,
        request(
            "POST",
            &format!("/api/teams/{TEAM}/runs/{run}/agents/worker/pause"),
            "{}",
            None,
        ),
        StatusCode::OK,
    )
    .await;
    release.send(()).unwrap();
    wait_for_mailbox_reads(&app, &[first["message_id"].as_str().unwrap()]).await;
    let retained = next["message_id"].as_str().unwrap();
    assert!(!read_flag(&app, retained).await);
    let receipt = team_context(&app, "worker", "reset", json!({}), StatusCode::OK).await;
    assert_eq!(receipt["data"]["binding_state"], "backend_bound");
    wait_for_mailbox_reads(&app, &[retained]).await;
    assert_eq!(
        app.script
            .prompts
            .lock()
            .unwrap()
            .iter()
            .filter(|(sid, p)| sid != OLD_ID && p.contains("queued for fresh context"))
            .count(),
        1
    );
    stop_team(&app).await;
}
