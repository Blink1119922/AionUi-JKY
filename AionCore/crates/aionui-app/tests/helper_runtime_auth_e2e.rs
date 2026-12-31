//! AionPro-mode auth for the in-conversation helper CLI (`aioncore config`).
//!
//! Regression for the 401 that broke `/cron` inside agent conversations: the
//! helper cannot carry a JWT, so it authenticates through the runtime-token
//! channel with a conversation-helper-scoped token minted by the backend.

mod common;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use aionui_ai_agent::{RuntimeTokenScope, TEAM_RUNTIME_TOKEN_SESSION_GENERATION};
use aionui_db::{ITeamRepository, SqliteTeamRepository};

const CONVERSATION_ID: &str = "conv-helper-auth";

#[tokio::test]
async fn public_conversation_writes_reject_team_control_fields() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    sqlx::query(
        "INSERT INTO conversations (id, user_id, name, type, extra, status, created_at, updated_at)
         VALUES (?, ?, 'Protected fields', 'acp', '{}', 'pending', 1, 1)",
    )
    .bind(CONVERSATION_ID)
    .bind(&user_id)
    .execute(services.database.pool())
    .await
    .unwrap();
    let issue = services
        .runtime_token_service
        .issue_for_runtime(&user_id, CONVERSATION_ID, None)
        .unwrap();
    let conversation_path = format!("/api/conversations/{CONVERSATION_ID}");
    for field in [
        "teamId",
        "slot_id",
        "role",
        "team_mcp_stdio_config",
        "driver_switch",
        "assistant_rules_meta",
    ] {
        let mut extra = serde_json::Map::new();
        extra.insert(field.into(), Value::Null);
        for (method, path) in [("POST", "/api/conversations"), ("PATCH", conversation_path.as_str())] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header("content-type", "application/json")
                        .header("x-aionui-user-id", &user_id)
                        .header("x-aionui-conversation-id", CONVERSATION_ID)
                        .header("x-aionui-runtime-token", &issue.token)
                        .body(Body::from(
                            serde_json::json!({"type": "acp", "extra": extra}).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method} {field}");
            assert!(body_json(response).await.to_string().contains(field));
        }
    }
    services.database.close().await;
}

async fn build_aionpro_app(root: &tempfile::TempDir) -> (axum::Router, aionui_app::AppServices, String) {
    let db = aionui_db::init_database_memory().await.unwrap();
    let config = aionui_app::AppConfig {
        data_dir: root.path().to_path_buf(),
        work_dir: root.path().to_path_buf(),
        identity_mode: aionui_app::IdentityMode::AionPro,
        bootstrap_secret: Some("bootstrap-secret".to_string()),
        ..Default::default()
    };
    let services = aionui_app::AppServices::from_config(db, &config).await.unwrap();
    let router = aionui_app::create_router(&services).await.expect("build router");

    let provision_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/auth/internal/external-users/helper-pro-user")
                .header("content-type", "application/json")
                .header("x-aioncore-bootstrap-secret", "bootstrap-secret")
                .body(Body::from(r#"{"user_type":"aionpro","username":"Helper Pro User"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(provision_response.status(), StatusCode::OK);
    let body = to_bytes(provision_response.into_body(), usize::MAX).await.unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    let user_id = json["data"]["user_id"].as_str().unwrap().to_owned();

    (router, services, user_id)
}

fn helper_get(path: &str, user_id: &str, conversation_id: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method("GET")
        .uri(path)
        .header("content-type", "application/json")
        .header("x-aionui-user-id", user_id)
        .header("x-aionui-conversation-id", conversation_id);
    if let Some(token) = token {
        builder = builder.header("x-aionui-runtime-token", token);
    }
    builder.body(Body::empty()).unwrap()
}

async fn body_json(resp: axum::response::Response) -> Value {
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn offline_background_task_cli_hot_reloads_on_the_existing_router() {
    let root = tempfile::tempdir().unwrap();
    let registry_dir = root.path().join("background-tasks");
    std::fs::create_dir_all(&registry_dir).unwrap();
    std::fs::write(
        registry_dir.join("registry.seed.json"),
        r#"{"schemaVersion":1,"revision":1,"updatedAt":"2026-01-01T00:00:00Z","sources":{},"tasks":[]}"#,
    )
    .unwrap();
    let (app, services, user) = build_aionpro_app(&root).await;
    let jwt = services.jwt_service.sign(&user, "fixture").unwrap();
    async fn status(app: &axum::Router, jwt: &str) -> Value {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/background-tasks/status")
                    .header("authorization", format!("Bearer {jwt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        body_json(response).await["data"].clone()
    }
    let cli = |argv: &[&str]| {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_aioncore"))
            .args(["config", "background-tasks"])
            .args(argv)
            .arg("--data-dir")
            .arg(root.path())
            .env_remove("AIONUI_CONVERSATION_ID")
            .env_remove("AIONUI_RUNTIME_TOKEN")
            .env_remove("AIONUI_USER_ID")
            .env_remove("AIONUI_BASE_URL")
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["data"].clone()
    };
    assert_eq!(status(&app, &jwt).await["counts"]["total"], 0);
    let path = root.path().join("receipt.json");
    std::fs::write(&path, b"ok").unwrap();
    let mut spec = serde_json::json!({"id":"offline","name":"receipt","probes":[{"kind":"file_freshness","path":path,"maxAgeMinutes":5}]});
    let raw = spec.to_string();
    assert_eq!(cli(&["validate", "--spec", &raw])["valid"], true);
    cli(&["add", "--spec", &raw]);
    assert_eq!(cli(&["list"])["tasks"][0]["id"], "offline");
    assert_eq!(status(&app, &jwt).await["tasks"][0]["level"], "GREEN");
    spec["name"] = serde_json::json!("renamed");
    let file = root.path().join("spec.json");
    std::fs::write(&file, spec.to_string()).unwrap();
    cli(&["update", "offline", "--spec", file.to_str().unwrap()]);
    assert_eq!(cli(&["get", "offline"])["name"], "renamed");
    assert_eq!(status(&app, &jwt).await["tasks"][0]["name"], "renamed");
    cli(&["remove", "offline"]);
    assert_eq!(status(&app, &jwt).await["counts"]["total"], 0);
    services.database.close().await;
}

#[tokio::test]
async fn helper_token_channel_passes_auth_and_reaches_cron_domain() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    let issue = services.runtime_token_service.issue(
        user_id.as_str(),
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );

    let resp = app
        .oneshot(helper_get(
            "/api/internal/conversation-cron/list",
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();

    // Auth + CSRF accepted the token channel; the request reached the cron
    // domain, whose active-turn precondition rejects it (this e2e runs no
    // agent turn). The 0724-1 regression failed earlier, with a 401.
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let json = body_json(resp).await;
    assert!(
        json["error"].as_str().unwrap().contains("active conversation turn"),
        "expected cron-domain active-turn rejection, got: {json}"
    );

    services.database.close().await;
}

#[tokio::test]
async fn helper_token_channel_reads_owned_conversation() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    sqlx::query(
        "INSERT INTO conversations (id, user_id, name, type, extra, status, created_at, updated_at)
         VALUES (?, ?, 'Helper Conversation', 'acp', '{}', 'pending', 1, 1)",
    )
    .bind(CONVERSATION_ID)
    .bind(&user_id)
    .execute(services.database.pool())
    .await
    .unwrap();
    let issue = services.runtime_token_service.issue(
        user_id.as_str(),
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );

    let resp = app
        .oneshot(helper_get(
            &format!("/api/conversations/{CONVERSATION_ID}"),
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let json = body_json(resp).await;
    assert_eq!(json["data"]["id"], CONVERSATION_ID);

    services.database.close().await;
}

#[tokio::test]
async fn conversation_turns_are_owner_scoped_and_span_batches() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user) = build_aionpro_app(&root).await;
    let pool = services.database.pool();
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_messages_stale_runtime')",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    );
    for (id, owner) in [
        (CONVERSATION_ID, user.as_str()),
        ("target", &user),
        ("private", "system_default_user"),
    ] {
        sqlx::query(
            "INSERT INTO conversations(id,user_id,name,type,extra,status,created_at,updated_at)
            VALUES(?,?,'Example','acp','{}','running',1,1)",
        )
        .bind(id)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
    }
    // The 1000th visible text row is a question. Its reply has the same
    // timestamp and is read on the next page. Insert the tie out of order.
    sqlx::query(
        r#"WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n < 999)
        INSERT INTO messages(id,conversation_id,type,content,position,created_at)
        SELECT printf('m%04d',n),'target','text','{"content":"earlier"}','right',1 FROM seq"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO messages(id,conversation_id,msg_id,type,content,position,hidden,created_at) VALUES
        ('z','target',NULL,'text','{"content":"  aNSwer  here "}','left',0,2),
        ('a','target','source','text','{"content":"Question"}','right',0,2),
        ('b','target',NULL,'text','{"content":"secret"}','right',1,2),
        ('c','target',NULL,'tool_call','{"content":"tool"}','left',0,2),
        ('d','target',NULL,'text','{"content":"status"}','center',0,2),
        ('e','target',NULL,'text','{','left',0,2)"#,
    )
    .execute(pool)
    .await
    .unwrap();

    let jwt = services.jwt_service.sign(&user, "Helper Pro User").unwrap();
    let get = |path: &str| {
        app.clone().oneshot(
            Request::builder()
                .uri(path)
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
    };
    let path = "/api/conversations/target/turns";
    let response = get(&format!("{path}?q=%20Answer%20")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await["data"],
        serde_json::json!({
            "total":1000,"items":[{"index":1000,"message_id":"a","msg_id":"source","created_at":2,
            "question":"Question","answer":"aNSwer here"}]
        })
    );
    let all = body_json(get(path).await.unwrap()).await;
    assert_eq!(all["data"]["items"].as_array().unwrap().len(), 1000);
    assert!(all["data"]["items"][0].get("msg_id").is_none());
    assert_eq!(
        all["data"],
        body_json(get(&format!("{path}?q=%20")).await.unwrap()).await["data"]
    );
    for id in ["missing", "private"] {
        assert_eq!(
            get(&format!("/api/conversations/{id}/turns")).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
    let unauthenticated = Request::builder().uri(path).body(Body::empty()).unwrap();
    assert_eq!(
        app.clone().oneshot(unauthenticated).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    let issue = services.runtime_token_service.issue(
        &user,
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );
    let denied = app
        .oneshot(helper_get(path, &user, CONVERSATION_ID, Some(&issue.token)))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(denied).await["code"], "helper_forbidden_cross_conversation");
    services.database.close().await;
}

#[tokio::test]
async fn helper_without_token_is_rejected_in_aionpro_mode() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;

    let resp = app
        .oneshot(helper_get(
            "/api/internal/conversation-cron/list",
            &user_id,
            CONVERSATION_ID,
            None,
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let json = body_json(resp).await;
    assert_eq!(json["code"], "UNAUTHORIZED");

    services.database.close().await;
}

#[tokio::test]
async fn helper_token_bound_to_other_user_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    let issue = services.runtime_token_service.issue(
        user_id.as_str(),
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );

    let resp = app
        .oneshot(helper_get(
            "/api/internal/conversation-cron/list",
            "forged-user",
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let json = body_json(resp).await;
    assert_eq!(json["error"], "Invalid runtime token");

    services.database.close().await;
}

#[tokio::test]
async fn helper_token_bound_to_other_conversation_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    let issue = services.runtime_token_service.issue(
        user_id.as_str(),
        "another-conversation",
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );

    let resp = app
        .oneshot(helper_get(
            "/api/internal/conversation-cron/list",
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let json = body_json(resp).await;
    assert_eq!(json["error"], "Invalid runtime token");

    services.database.close().await;
}

#[tokio::test]
async fn team_scoped_token_cannot_use_helper_channel() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    let issue = services.runtime_token_service.issue(
        user_id.as_str(),
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
    );

    let resp = app
        .oneshot(helper_get(
            "/api/internal/conversation-cron/list",
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let json = body_json(resp).await;
    assert_eq!(json["error"], "Invalid runtime token");

    services.database.close().await;
}

#[tokio::test]
async fn helper_write_request_is_exempt_from_csrf() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    let issue = services.runtime_token_service.issue(
        user_id.as_str(),
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );

    // Invalid payload on purpose: the request must get PAST auth + CSRF and be
    // judged by the handler itself (a 4xx that is NOT CSRF/401 proves the
    // channel works for state-changing calls without a CSRF cookie).
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/internal/conversation-cron/create")
                .header("content-type", "application/json")
                .header("x-aionui-user-id", &user_id)
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .header("x-aionui-runtime-token", &issue.token)
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(resp.status(), StatusCode::FORBIDDEN);

    services.database.close().await;
}

#[tokio::test]
async fn helper_is_forbidden_on_every_registered_owner_route_before_body_parsing() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    let issue = services.runtime_token_service.issue(
        &user_id,
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );
    let jwt = services.jwt_service.sign(&user_id, "Helper Pro User").unwrap();

    for (token, expected) in [
        (None, StatusCode::UNAUTHORIZED),
        (Some(&issue.token), StatusCode::FORBIDDEN),
    ] {
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/runtime/cross-team-notices")
            .header("authorization", format!("Bearer {jwt}"))
            .header("x-aionui-user-id", &user_id)
            .header("x-aionui-conversation-id", CONVERSATION_ID);
        if let Some(token) = token {
            req = req.header("x-aionui-runtime-token", token);
        }
        let response = app.clone().oneshot(req.body(Body::from("{}")).unwrap()).await.unwrap();
        assert_eq!(response.status(), expected);
    }
    assert_eq!(aionui_auth::OWNER_ROUTES.len(), 51);
    let team_owner_reads = [
        ("GET", "/api/cross-team-inbox"),
        ("GET", "/api/skill-governance/overview"),
        ("GET", "/api/settings/leader-idle-reset-policy"),
        ("GET", "/api/teams/{id}/leader-idle-reset-policy"),
        ("GET", "/api/teams/driver-options"),
        ("GET", "/api/teams/{id}/assistant-rules/status"),
    ];
    for (method, template) in aionui_auth::OWNER_ROUTES.into_iter().chain(team_owner_reads) {
        let path = template
            .replace("{notice_id}", "missing-notice")
            .replace("{id}", "missing-resource")
            .replace("{slot_id}", "missing-slot")
            .replace("{action}", "run_now")
            .replace("{conversation_id}", "missing-conversation")
            .replace("{option_id}", "missing-option")
            .replace("{team_run_id}", "missing-run")
            .replace("{provider}", "codex")
            .replace("{account_key}", "missing-account");
        let request = || {
            Request::builder()
                .method(method)
                .uri(&path)
                .header("content-type", "application/json")
        };
        for owner_header in [
            None,
            Some(("authorization", format!("Bearer {jwt}"))),
            Some(("cookie", format!("{}={jwt}", aionui_common::constants::COOKIE_NAME))),
        ] {
            let mut helper = request()
                .header("x-aionui-user-id", &user_id)
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .header("x-aionui-runtime-token", &issue.token);
            if let Some((name, value)) = owner_header {
                helper = helper.header(name, value);
            }
            let response = app.clone().oneshot(helper.body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
            assert_eq!(
                body_json(response).await["code"],
                "helper_forbidden_on_owner_route",
                "{method} {path}"
            );
        }

        let owner_response = app
            .clone()
            .oneshot(
                request()
                    .header("authorization", format!("Bearer {jwt}"))
                    .header("cookie", "aionui-csrf-token=owner-test")
                    .header("x-csrf-token", "owner-test")
                    .body(Body::from("{"))
                    .unwrap(),
            )
            .await
            .unwrap();
        if path == "/api/cross-team-inbox" {
            assert_eq!(owner_response.status(), StatusCode::SERVICE_UNAVAILABLE);
            continue;
        }
        if path == "/api/skill-governance/overview" {
            assert_eq!(owner_response.status(), StatusCode::OK);
            assert_eq!(body_json(owner_response).await["data"]["revision"], 0);
            continue;
        }
        if path.starts_with("/api/skill-governance/") {
            // The owner reached JSON extraction. A missing route must never pass as a witness.
            assert_eq!(owner_response.status(), StatusCode::BAD_REQUEST, "{path}");
            let no_csrf = app
                .clone()
                .oneshot(
                    request()
                        .header("authorization", format!("Bearer {jwt}"))
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
            assert_eq!(body_json(no_csrf).await["code"], "CSRF_INVALID");
            continue;
        }
        if method == "GET" && path == "/api/settings/leader-idle-reset-policy" {
            assert_eq!(owner_response.status(), StatusCode::OK);
            assert_eq!(
                body_json(owner_response).await,
                serde_json::json!({"success":true, "data":{"enabled":false,"idle_hours":12,"require_no_active_tasks":true}})
            );
            continue;
        }
        if path == "/api/teams/driver-options" {
            assert_eq!(owner_response.status(), StatusCode::OK);
            let body = body_json(owner_response).await;
            let drivers = body["data"]["drivers"].as_array().unwrap();
            assert_eq!(drivers.len(), 4);
            for (driver, id) in drivers.iter().zip(["codex", "antigravity", "claude", "aionrs"]) {
                assert_eq!(driver["driverId"], id);
                assert_eq!(driver["backend"], id);
                assert_eq!(driver["teamSupported"], true);
                assert_eq!(driver["inPlaceSwitchSupported"], id != "aionrs");
                assert_eq!(driver["defaultModelMode"], "auto");
                assert!(driver["defaultModelValue"].is_null());
            }
            continue;
        }
        // No target fixture or body is needed to distinguish the owner guard
        // from the actual handler's validation and ownership checks.
        assert!(
            matches!(
                owner_response.status(),
                StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
            ),
            "{method} {path}: {}",
            owner_response.status()
        );
    }
    services.database.close().await;
}

#[tokio::test]
async fn quota_get_rejects_helper_headers_before_authentication_in_both_identity_modes() {
    let aionpro_root = tempfile::tempdir().unwrap();
    let (aionpro, aionpro_services, user) = build_aionpro_app(&aionpro_root).await;
    let local_root = tempfile::tempdir().unwrap();
    let config = aionui_app::AppConfig {
        data_dir: local_root.path().to_owned(),
        work_dir: local_root.path().to_owned(),
        identity_mode: aionui_app::IdentityMode::Local,
        local: true,
        ..Default::default()
    };
    let db = aionui_db::init_database_memory().await.unwrap();
    let local_services = aionui_app::AppServices::from_config(db, &config).await.unwrap();
    let local = aionui_app::create_router(&local_services).await.unwrap();
    let issue = aionpro_services.runtime_token_service.issue(
        &user,
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );
    for app in [aionpro, local] {
        for path in [
            "/api/background-tasks",
            "/api/background-tasks/",
            "/api/background-tasks/summary",
            "/api/background-tasks/status",
            "/api/background-tasks/tasks/fixture",
        ] {
            for method in ["GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
                let req = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("x-aionui-runtime-token", "fixture")
                    .body(Body::empty())
                    .unwrap();
                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{method} {path}");
            }
        }
        for request in [
            helper_get("/api/quota", &user, CONVERSATION_ID, Some(&issue.token)),
            Request::builder()
                .uri("/api/quota")
                .header("x-aionui-runtime-token", "")
                .body(Body::empty())
                .unwrap(),
        ] {
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert_eq!(body_json(response).await["code"], "helper_forbidden_on_owner_route");
        }
    }
    local_services.database.close().await;
    aionpro_services.database.close().await;
}

#[tokio::test]
async fn helper_retains_create_session_messages_rename_and_team_summary_in_aionpro_mode() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user_id) = build_aionpro_app(&root).await;
    let workspace = tempfile::tempdir().unwrap();
    sqlx::query(
        "INSERT INTO conversations (id, user_id, name, type, extra, status, created_at, updated_at)
         VALUES (?, ?, 'AionPro Helper Caller', 'acp', ?, 'finished', 1, 1)",
    )
    .bind(CONVERSATION_ID)
    .bind(&user_id)
    .bind(
        serde_json::json!({
            "workspace": workspace.path(),
            "backend": "claude",
        })
        .to_string(),
    )
    .execute(services.database.pool())
    .await
    .unwrap();
    let issue = services
        .runtime_token_service
        .issue_for_runtime(&user_id, CONVERSATION_ID, None)
        .unwrap();

    // 1. Retained helper `conversation create` runtime route.
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runtime/conversations/create")
                .header("content-type", "application/json")
                .header("x-aionui-user-id", &user_id)
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .header("x-aionui-runtime-token", &issue.token)
                .body(Body::from(r#"{"name":"AionPro Helper Target"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        matches!(create_resp.status(), StatusCode::OK | StatusCode::CREATED),
        "expected 200/201 on /api/runtime/conversations/create, got {}",
        create_resp.status()
    );
    let created_json = body_json(create_resp).await;
    assert_eq!(created_json["success"], true);
    let target_id = created_json["data"]["id"].as_str().unwrap().to_owned();

    // 2. Retained `session-messages` runtime target listing and send route admission.
    let targets_resp = app
        .clone()
        .oneshot(helper_get(
            "/api/runtime/session-messages/targets",
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();
    assert_eq!(targets_resp.status(), StatusCode::OK);
    let targets_json = body_json(targets_resp).await;
    assert_eq!(targets_json["success"], true);
    assert!(
        targets_json["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["id"] == target_id)
    );
    let send_self_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runtime/session-messages/send")
                .header("content-type", "application/json")
                .header("x-aionui-user-id", &user_id)
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .header("x-aionui-runtime-token", &issue.token)
                .body(Body::from(
                    serde_json::json!({"to": CONVERSATION_ID, "message": "self check"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    // Passes runtime auth + CSRF + helper route policy and reaches SessionMessageService (`target_is_self`).
    assert_eq!(send_self_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body_json(send_self_resp).await["error"]["code"], "target_is_self");

    // 3. Retained `config conversation rename` (`PATCH / GET /api/conversations/{id}` ONLY on bound conversation).
    let rename_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/conversations/{CONVERSATION_ID}"))
                .header("content-type", "application/json")
                .header("x-aionui-user-id", &user_id)
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .header("x-aionui-runtime-token", &issue.token)
                .body(Body::from(r#"{"name":"AionPro Helper Renamed"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rename_resp.status(), StatusCode::OK);
    assert_eq!(body_json(rename_resp).await["data"]["name"], "AionPro Helper Renamed");

    let read_self_resp = app
        .clone()
        .oneshot(helper_get(
            &format!("/api/conversations/{CONVERSATION_ID}"),
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();
    assert_eq!(read_self_resp.status(), StatusCode::OK);

    // Cross-conversation `GET` and `PATCH` on sibling solo conversation `target_id` MUST return 403.
    let cross_get_resp = app
        .clone()
        .oneshot(helper_get(
            &format!("/api/conversations/{target_id}"),
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();
    assert_eq!(cross_get_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(cross_get_resp).await["code"],
        "helper_forbidden_cross_conversation"
    );

    let cross_patch_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/conversations/{target_id}"))
                .header("content-type", "application/json")
                .header("x-aionui-user-id", &user_id)
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .header("x-aionui-runtime-token", &issue.token)
                .body(Body::from(r#"{"name":"Hijacked Sibling"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_patch_resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(cross_patch_resp).await["code"],
        "helper_forbidden_cross_conversation"
    );

    let jwt = services.jwt_service.sign(&user_id, "Helper Pro User").unwrap();
    let owner_check_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/conversations/{target_id}"))
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(owner_check_resp.status(), StatusCode::OK);
    assert_eq!(
        body_json(owner_check_resp).await["data"]["name"],
        "AionPro Helper Target"
    );

    // 4. Retained `diagnose teams summary` read paths (`GET /api/teams` and `GET /api/teams/{id}/run-state`).
    SqliteTeamRepository::new(services.database.pool().clone())
        .create_team(&aionui_db::models::TeamRow {
            id: "team-pro-summary".to_owned(),
            user_id: user_id.clone(),
            name: "Pro Summary Team".to_owned(),
            workspace: String::new(),
            workspace_mode: "shared".to_owned(),
            agents: "[]".to_owned(),
            lead_agent_id: Some("slot-lead".to_owned()),
            session_mode: None,
            agents_version: "1.0.1".to_owned(),
            created_at: 1,
            updated_at: 1,
            project_id: None,
            folder_id: None,
        })
        .await
        .unwrap();
    let teams_resp = app
        .clone()
        .oneshot(helper_get("/api/teams", &user_id, CONVERSATION_ID, Some(&issue.token)))
        .await
        .unwrap();
    assert_eq!(teams_resp.status(), StatusCode::OK);
    let teams_json = body_json(teams_resp).await;
    assert_eq!(teams_json["success"], true);
    assert_eq!(teams_json["data"][0]["id"], "team-pro-summary");
    assert!(!teams_json.to_string().contains(&issue.token));

    let run_state_resp = app
        .oneshot(helper_get(
            "/api/teams/team-pro-summary/run-state",
            &user_id,
            CONVERSATION_ID,
            Some(&issue.token),
        ))
        .await
        .unwrap();
    assert_eq!(run_state_resp.status(), StatusCode::OK);
    let run_state_json = body_json(run_state_resp).await;
    assert_eq!(run_state_json["success"], true);
    assert!(run_state_json["data"]["slot_work"].is_array());
    let run_state_raw = run_state_json.to_string();
    assert!(!run_state_raw.contains(&issue.token));
    assert!(!run_state_raw.contains("token"));

    services.database.close().await;
}

async fn owner_team_request(
    app: &axum::Router,
    jwt: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {jwt}"))
                .header("cookie", "aionui-csrf-token=team-test")
                .header("x-csrf-token", "team-test")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body).into())),
    )
}

#[tokio::test]
async fn team_deputy_write_requires_owner_and_validates_the_roster() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let (app, services, owner) = build_aionpro_app(&root).await;
    let jwt = services.jwt_service.sign(&owner, "Team owner").unwrap();
    let repo = SqliteTeamRepository::new(services.database.pool().clone());
    repo.create_team(&aionui_db::models::TeamRow {
        id: "deputy-test".into(),
        user_id: owner.clone(),
        name: "Deputy test".into(),
        workspace: root.path().to_string_lossy().into_owned(),
        workspace_mode: "shared".into(),
        agents: json!([
            {"slot_id":"lead","name":"Lead","role":"lead","conversation_id":"c-lead","backend":"aionrs"},
            {"slot_id":"one","name":"One","role":"teammate","conversation_id":"c-one","backend":"aionrs"},
            {"slot_id":"two","name":"Two","role":"teammate","conversation_id":"c-two","backend":"aionrs"},
            {"slot_id":"locked","name":"Locked","role":"teammate","conversation_id":"c-locked","backend":"aionrs",
            "context_governance":{"awaiting_context_reset":true}}
        ])
        .to_string(),
        lead_agent_id: Some("lead".into()),
        session_mode: None,
        agents_version: "1.0.1".into(),
        created_at: 1,
        updated_at: 1,
        project_id: None,
        folder_id: None,
    })
    .await
    .unwrap();

    let path = "/api/teams/deputy-test/deputy";
    let no_auth = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(path)
                .header("content-type", "application/json")
                .header("cookie", "aionui-csrf-token=team-test")
                .header("x-csrf-token", "team-test")
                .body(Body::from(r#"{"slot_id":"one"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);
    let no_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(path)
                .header("content-type", "application/json")
                .header("cookie", format!("{}={jwt}", aionui_common::constants::COOKIE_NAME))
                .body(Body::from(r#"{"slot_id":"one"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);

    let other_user = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/api/auth/internal/external-users/deputy-test-other-user")
                .header("content-type", "application/json")
                .header("x-aioncore-bootstrap-secret", "bootstrap-secret")
                .body(Body::from(r#"{"user_type":"aionpro","username":"Other user"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(other_user.status(), StatusCode::OK);
    let other = body_json(other_user).await;
    let other_jwt = services
        .jwt_service
        .sign(other["data"]["user_id"].as_str().unwrap(), "Other user")
        .unwrap();
    let (status, _) = owner_team_request(&app, &other_jwt, "PUT", path, json!({"slot_id":"one"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for (slot, expected_status, expected_code) in [
        ("lead", StatusCode::UNPROCESSABLE_ENTITY, "TEAM_DEPUTY_TARGET_INVALID"),
        (
            "missing",
            StatusCode::UNPROCESSABLE_ENTITY,
            "TEAM_DEPUTY_TARGET_INVALID",
        ),
        ("locked", StatusCode::CONFLICT, "TEAM_DEPUTY_TARGET_AWAITING_RESET"),
    ] {
        let (status, body) = owner_team_request(&app, &jwt, "PUT", path, json!({"slot_id":slot})).await;
        assert_eq!(status, expected_status, "{body}");
        assert_eq!(body["code"], expected_code);
    }
    for invalid in [json!({}), json!({"slot_id":5}), json!({"slot_id":null,"deputy":true})] {
        let (status, body) = owner_team_request(&app, &jwt, "PUT", path, invalid).await;
        assert!(status.is_client_error(), "{status} {body}");
    }
    let (status, _) = owner_team_request(&app, &jwt, "PUT", "/api/teams/missing/deputy", json!({"slot_id":null})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, body) = owner_team_request(&app, &jwt, "PUT", path, json!({"slot_id":"one"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "conversation not found: c-one");
    let incomplete = repo.get_team(&owner, "deputy-test").await.unwrap().unwrap();
    assert!(
        !incomplete.agents.contains("deputy"),
        "a failed roster response must leave the assignment unchanged"
    );

    for (id, slot, role) in [
        ("c-lead", "lead", "lead"),
        ("c-one", "one", "teammate"),
        ("c-two", "two", "teammate"),
        ("c-locked", "locked", "teammate"),
    ] {
        sqlx::query(
            "INSERT INTO conversations (id, user_id, name, type, extra, status, created_at, updated_at)
             VALUES (?, ?, ?, 'aionrs', ?, 'pending', 1, 1)",
        )
        .bind(id)
        .bind(&owner)
        .bind(slot)
        .bind(json!({"teamId":"deputy-test","slot_id":slot,"role":role}).to_string())
        .execute(services.database.pool())
        .await
        .unwrap();
    }

    for slot in [Some("one"), Some("one"), Some("two"), None] {
        let (status, body) = owner_team_request(&app, &jwt, "PUT", path, json!({"slot_id":slot})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let deputies: Vec<_> = body["data"]["assistants"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|agent| agent["deputy"] == true)
            .map(|agent| {
                assert_eq!(agent["role"], "teammate");
                agent["slot_id"].as_str().unwrap()
            })
            .collect();
        assert_eq!(deputies, slot.into_iter().collect::<Vec<_>>());
    }
    let saved = repo.get_team(&owner, "deputy-test").await.unwrap().unwrap();
    assert!(!saved.agents.contains("deputy"));
    services.database.close().await;
}

#[tokio::test]
async fn team_owner_selects_two_drivers_refreshes_frozen_rules_and_keeps_history_and_role_defaults() {
    use serde_json::json;
    let root = tempfile::tempdir().unwrap();
    let (app, services, user) = build_aionpro_app(&root).await;
    let jwt = services.jwt_service.sign(&user, "Team owner").unwrap();
    let api = async |method: &str, path: &str, body: Value| {
        let (status, body) = owner_team_request(&app, &jwt, method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        body["data"].clone()
    };
    let role = "/api/assistants/custom-team-profile";
    api("POST","/api/assistants",json!({"id":"custom-team-profile","name":"Profile","agent_id":"aionrs","defaults":{"model":{"mode":"fixed","value":"role-main"}}})).await;
    let profile = format!("{role}/driver-profiles");
    for (driver, model) in [("codex", "gpt-fixed"), ("antigravity", "gemini-fixed")] {
        api(
            "PUT",
            &format!("{profile}/{driver}"),
            json!({"ruleContent":"A","defaultModelMode":"fixed","defaultModelValue":model}),
        )
        .await;
    }
    let before = api("GET", role, Value::Null).await;
    let options = api(
        "GET",
        "/api/teams/driver-options?assistant_id=custom-team-profile",
        Value::Null,
    )
    .await;
    assert!(
        options["drivers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["driverId"] == "codex" && d["hasCustomRule"] == true && d["defaultModelValue"] == "gpt-fixed")
    );
    let team=api("POST","/api/teams",json!({"name":"Test team","workspace":root.path(),"agents":[
        {"role":"lead","name":"Leader","backend":"codex","assistant_id":"custom-team-profile"},
        {"role":"teammate","name":"Member","backend":"antigravity","assistant_id":"custom-team-profile","model":"gemini-explicit"}
    ]})).await;
    let agents = team["assistants"].as_array().unwrap();
    let base = format!("/api/teams/{}", team["id"].as_str().unwrap());
    let lead = agents[0]["slot_id"].as_str().unwrap();
    for (agent, backend, model, ty) in [
        (&agents[0], "codex", "gpt-fixed", "acp"),
        (&agents[1], "antigravity", "gemini-explicit", "antigravity"),
    ] {
        assert_eq!(agent["backend"], backend);
        assert_eq!(agent["model"], model);
        let id = agent["conversation_id"].as_str().unwrap();
        let row = services.conversation_repo.get(&user, id).await.unwrap().unwrap();
        assert_eq!(row.r#type, ty);
        assert_eq!(
            serde_json::from_str::<Value>(&row.extra).unwrap()["preset_context"],
            "A"
        );
        assert_eq!(
            services
                .conversation_repo
                .get_assistant_snapshot(&user, id)
                .await
                .unwrap()
                .unwrap()
                .resolved_model_id
                .as_deref(),
            Some(model)
        );
        sqlx::query("UPDATE acp_session SET session_id='preserved-native' WHERE conversation_id=?")
            .bind(id)
            .execute(services.database.pool())
            .await
            .unwrap();
    }
    let after = api("GET", role, Value::Null).await;
    assert_eq!(before["engine"], after["engine"]);
    assert_eq!(before["defaults"], after["defaults"]);
    assert_eq!(before["preferences"], after["preferences"]);
    let apply = format!("{base}/assistant-rules/apply");
    let status = format!("{base}/assistant-rules/status");
    assert_eq!(
        api("POST", &apply, json!({})).await["summary"],
        json!({"applied":0,"unchanged":2,"skipped":0})
    );
    for driver in ["codex", "antigravity"] {
        api("PUT", &format!("{profile}/{driver}"), json!({"ruleContent":"B"})).await;
    }
    assert!(
        api("GET", &status, Value::Null).await["slots"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["stale"] == true && s["pendingDelivery"] == false)
    );
    let result = api("POST", &apply, json!({})).await;
    assert_eq!(result["summary"], json!({"applied":2,"unchanged":0,"skipped":0}));
    for row in result["results"].as_array().unwrap() {
        assert_eq!(row["delivery"], "next_turn");
        assert_eq!(row["source"], "driver_specific");
    }
    assert!(
        api("GET", &status, Value::Null).await["slots"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["stale"] == false && s["pendingDelivery"] == true)
    );
    let id = agents[0]["conversation_id"].as_str().unwrap();
    let anchor: String = sqlx::query_scalar("SELECT session_id FROM acp_session WHERE conversation_id=?")
        .bind(id)
        .fetch_one(services.database.pool())
        .await
        .unwrap();
    assert_eq!(anchor, "preserved-native");
    api("PUT", &format!("{profile}/codex"), json!({"ruleContent":"C"})).await;
    let (_, fingerprint, _) = services
        .conversation_service
        .prepare_team_context_reset(&user, id)
        .await
        .unwrap();
    let frozen = services
        .conversation_repo
        .get_assistant_snapshot(&user, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frozen.rules_content, "C");
    api("PUT", &format!("{profile}/codex"), json!({"ruleContent":"D"})).await;
    let changed = services
        .conversation_service
        .verify_team_context_reset_rules(&user, id, &fingerprint)
        .await
        .unwrap_err();
    assert!(matches!(
        changed,
        aionui_conversation::ConversationError::ContextReset(
            aionui_api_types::ContextResetDiagnostic::GuardFailedRulesChanged
        )
    ));
    let (code, body) = owner_team_request(
        &app,
        &jwt,
        "POST",
        &format!("{base}/agents/{lead}/driver"),
        json!({"backend":"aionrs"}),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "TEAM_DRIVER_UNSUPPORTED");
    let (code, _) = owner_team_request(
        &app,
        &jwt,
        "POST",
        &format!("{base}/agents/{lead}/driver"),
        json!({"backend":"claude","handoffPath":root.path().parent().unwrap().join("outside.md")}),
    )
    .await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
    // Rebuild application services over the DB left by a process that stopped
    // between rebind and runtime attach. The first routed request sees the old slot.
    let old_team = SqliteTeamRepository::new(services.database.pool().clone())
        .get_team(&user, team["id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    let old_agents: Value = serde_json::from_str(&old_team.agents).unwrap();
    let mut replacement = old_agents[0].clone();
    replacement["backend"] = json!("antigravity");
    replacement["model"] = json!("gemini-fixed");
    use aionui_conversation::service::TeamDriverRebindOutcome;
    sqlx::query("CREATE TRIGGER fail_target_binding BEFORE UPDATE OF type ON conversations WHEN NEW.type = 'antigravity' BEGIN SELECT RAISE(ABORT, 'simulated binding failure'); END")
        .execute(services.database.pool()).await.unwrap();
    let failed = services
        .conversation_service
        .rebind_team_driver(&user, id, "failed-database-binding", replacement.clone(), "yolo")
        .await
        .unwrap();
    assert!(matches!(failed, TeamDriverRebindOutcome::RolledBack));
    let original: (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT c.type, json_extract(c.extra,'$.driver_switch'), a.session_id FROM conversations c JOIN acp_session a ON a.conversation_id=c.id WHERE c.id=?",
    ).bind(id).fetch_one(services.database.pool()).await.unwrap();
    assert_eq!(original, ("acp".into(), None, Some("preserved-native".into())));
    sqlx::query("DROP TRIGGER fail_target_binding")
        .execute(services.database.pool())
        .await
        .unwrap();
    let bound = services
        .conversation_service
        .rebind_team_driver(&user, id, "startup-recovery-test", replacement, "yolo")
        .await
        .unwrap();
    assert!(matches!(bound, TeamDriverRebindOutcome::Bound(_)));
    assert_eq!(
        services.conversation_repo.get(&user, id).await.unwrap().unwrap().r#type,
        "antigravity"
    );
    // A second interrupted switch has an unreadable before-image.
    let damaged_id = agents[1]["conversation_id"].as_str().unwrap();
    sqlx::query(
        "UPDATE conversations SET extra=json_set(extra,'$.driver_switch',json_object('phase','rebound')) WHERE id=?",
    )
    .bind(damaged_id)
    .execute(services.database.pool())
    .await
    .unwrap();
    let restart_config = aionui_app::AppConfig {
        data_dir: root.path().into(),
        work_dir: root.path().into(),
        identity_mode: aionui_app::IdentityMode::AionPro,
        bootstrap_secret: Some("bootstrap-secret".into()),
        ..Default::default()
    };
    let restarted = aionui_app::AppServices::from_config(services.database.clone(), &restart_config)
        .await
        .unwrap();
    let restarted_app = aionui_app::create_router(&restarted).await.unwrap();
    let remaining = restarted
        .conversation_repo
        .interrupted_team_driver_switches()
        .await
        .unwrap();
    assert_eq!(remaining, [(user.clone(), damaged_id.to_owned())]);
    assert!(matches!(
        restarted
            .conversation_repo
            .prepare_team_driver_switch(&user, damaged_id, "retry")
            .await,
        Err(aionui_db::DbError::Conflict(_))
    ));
    let restarted_jwt = restarted.jwt_service.sign(&user, "Team owner").unwrap();
    let (status_code, restored) = owner_team_request(&restarted_app, &restarted_jwt, "GET", &status, Value::Null).await;
    assert_eq!(status_code, StatusCode::OK);
    assert_eq!(restored["data"]["slots"][0]["effectiveDriver"], "codex");
    let restored_anchor: String = sqlx::query_scalar("SELECT session_id FROM acp_session WHERE conversation_id=?")
        .bind(id)
        .fetch_one(restarted.database.pool())
        .await
        .unwrap();
    assert_eq!(restored_anchor, "preserved-native");
    api("DELETE", role, Value::Null).await;
    let result = api(
        "POST",
        &format!("{base}/agents/{lead}/assistant-rules/apply"),
        json!({}),
    )
    .await;
    assert_eq!(result["outcome"], "skipped_assistant_deleted");
    let (transport, rules, _) = services
        .conversation_service
        .prepare_team_context_reset(&user, id)
        .await
        .unwrap();
    let config: String = sqlx::query_scalar("SELECT session_config FROM acp_session WHERE conversation_id=?")
        .bind(id)
        .fetch_one(services.database.pool())
        .await
        .unwrap();
    let old_ticket = aionui_db::AcpAnchorControl::decode(&config)
        .unwrap()
        .ticket(Some(restored_anchor));
    let new_ticket = services
        .conversation_service
        .commit_team_context_reset(
            &user,
            id,
            aionui_conversation::AcpAnchorResetRequest {
                request_id: "reset-after-role-deletion",
                scope: "team",
                idempotency_key: None,
                expected: &old_ticket,
            },
            transport,
            &rules,
            None,
        )
        .await
        .unwrap();
    assert!(new_ticket.expected_prev_session_id.is_none());
    assert_eq!(
        services
            .conversation_repo
            .get_assistant_snapshot(&user, id)
            .await
            .unwrap()
            .unwrap()
            .rules_content,
        "C"
    );
    services.database.close().await;
}

#[test]
fn s13_conversation_cli_fails_closed_before_io() {
    let root = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cli = || {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_aioncore"));
        c.current_dir(root.path())
            .env("AIONUI_E2E_TEST", "1")
            .env("AIONUI_BASE_URL", &url)
            .env("AIONUI_USER_ID", "user")
            .env("AIONUI_CONVERSATION_ID", CONVERSATION_ID)
            .env("AIONUI_RUNTIME_TOKEN", "test-only");
        c
    };
    let rejected = |c: &mut std::process::Command, code: &str| {
        let result = c.output().unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(code), "{stderr}");
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    };
    for args in [
        &["add", "--spec", "{}"][..],
        &["update", "a", "--spec", "{}"],
        &["remove", "a"],
        &["restore", "a"],
    ] {
        rejected(
            cli().args(["config", "background-tasks"]).args(args),
            "CONFIG_OWNER_SESSION_REQUIRED",
        );
    }
    for args in [
        ["--data-dir", "data", "config", "background-tasks", "plan"],
        ["config", "background-tasks", "list", "--data-dir", "data"],
    ] {
        rejected(cli().args(args), "CONFIG_PAYLOAD_INVALID");
    }
    for key in [
        "AIONUI_BASE_URL",
        "AIONUI_USER_ID",
        "AIONUI_RUNTIME_TOKEN",
        "AIONUI_CONVERSATION_ID",
    ] {
        rejected(
            cli().env_remove(key).args(["config", "background-tasks", "list"]),
            "CONFIG_ENV_MISSING",
        );
    }
}

#[tokio::test]
async fn background_runtime_matrix_in_both_identity_modes() {
    use aionui_system::background_tasks::registry::Registry;
    use serde_json::json;
    for local in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (app, services, user) = if local {
            let config = aionui_app::AppConfig {
                data_dir: root.path().to_owned(),
                work_dir: root.path().to_owned(),
                identity_mode: aionui_app::IdentityMode::Local,
                local: true,
                ..Default::default()
            };
            let db = aionui_db::init_database_memory().await.unwrap();
            let services = aionui_app::AppServices::from_config(db, &config).await.unwrap();
            (
                aionui_app::create_router(&services).await.unwrap(),
                services,
                "local-user".into(),
            )
        } else {
            build_aionpro_app(&root).await
        };
        let jwt = services.jwt_service.sign(&user, "fixture").unwrap();
        let issue = |scope| {
            services
                .runtime_token_service
                .issue(&user, CONVERSATION_ID, TEAM_RUNTIME_TOKEN_SESSION_GENERATION, [scope])
                .token
        };
        let wrong_scope = issue(RuntimeTokenScope::TeamContext);
        let token = issue(RuntimeTokenScope::ConversationHelper);
        let r = Registry::new(root.path());
        let spec = json!({"id":"legacy","name":"Legacy","probes":[{"kind":"file_freshness","path":"receipt","maxAgeMinutes":5}]});
        let runtime = |method: &str, path: &str, body: &Value| {
            Request::builder()
                .method(method)
                .uri(format!("/api/runtime/background-tasks/{path}"))
                .header("content-type", "application/json")
                .header("x-aionui-user-id", &user)
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .header("x-aionui-runtime-token", &token)
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let read = [
            ("GET", "registry", Value::Null),
            ("GET", "tasks/legacy", Value::Null),
            ("GET", "plan", Value::Null),
            ("POST", "validate", json!({"spec":spec})),
        ];
        for (method, path, body) in &read {
            let resp = app.clone().oneshot(runtime(method, path, body)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{local} {path}");
            assert_eq!(body_json(resp).await["code"], "BACKGROUND_TASK_REGISTRY_MISSING");
            assert!(!r.directory.join("registry.lock").exists() && !r.directory.join("registry.json").exists());
        }
        let d = r.add(serde_json::from_value(spec.clone()).unwrap(), None).unwrap();
        let rev = d.revision;
        for method in ["GET", "HEAD", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"] {
            for credential in [&token[..], "", "forged"] {
                let req = Request::builder()
                    .method(method)
                    .uri("/api/background-tasks/tasks/legacy")
                    .header("x-aionui-runtime-token", credential)
                    .header("x-aionui-user-id", &user)
                    .header("x-aionui-conversation-id", CONVERSATION_ID)
                    .body(Body::empty())
                    .unwrap();
                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN);
                if method != "HEAD" {
                    assert_eq!(body_json(resp).await["code"], "helper_forbidden_on_owner_route");
                }
            }
        }
        // Unknown task avoids sampling host probes in the owner route.
        let mut owner = Request::builder().uri("/api/background-tasks/tasks/absent");
        if !local {
            owner = owner.header("authorization", format!("Bearer {jwt}"));
        }
        let resp = app.clone().oneshot(owner.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(resp).await["code"], "BACKGROUND_TASK_NOT_FOUND");
        let writes = [
            ("POST", "artifacts/prune", json!({"expectedRevision":rev,"apply":true})),
            (
                "POST",
                "tasks/legacy/retire",
                json!({"expectedRevision":rev,"reason":"retired"}),
            ),
        ];
        for (method, path, body) in read.iter().chain(&writes) {
            for (key, value) in [
                ("x-aionui-user-id", None),
                ("x-aionui-conversation-id", None),
                ("x-aionui-runtime-token", None),
                ("x-aionui-user-id", Some("wrong")),
                ("x-aionui-conversation-id", Some("wrong")),
                ("x-aionui-runtime-token", Some("")),
                ("x-aionui-runtime-token", Some("forged")),
                ("x-aionui-runtime-token", Some(&wrong_scope)),
                ("x-aionui-runtime-token", Some(&jwt)),
            ] {
                let mut req = runtime(method, path, body);
                req.headers_mut().remove(key);
                if let Some(value) = value {
                    req.headers_mut().insert(key, value.parse().unwrap());
                }
                let resp = app.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{local} {path} {key}");
            }
            for auth in [true, false] {
                let mut req = runtime(method, path, body);
                req.headers_mut().clear();
                if auth {
                    req.headers_mut()
                        .insert("authorization", format!("Bearer {jwt}").parse().unwrap());
                }
                assert_eq!(
                    app.clone().oneshot(req).await.unwrap().status(),
                    StatusCode::UNAUTHORIZED
                );
            }
        }
        for (method, path) in [
            ("POST", "tasks"),
            ("PUT", "tasks/legacy"),
            ("DELETE", "tasks/legacy"),
            ("POST", "registry/reset-seed"),
            ("POST", "tasks/legacy/actions/pause"),
            ("POST", "tasks/legacy/restore"),
        ] {
            for anonymous in [true, false] {
                let mut req = runtime(method, path, &Value::Null);
                if anonymous {
                    req.headers_mut().clear();
                }
                let resp = app.clone().oneshot(req).await.unwrap();
                assert!(matches!(resp.status().as_u16(), 404 | 405), "{method} {path}");
            }
        }
        for (body, status, code) in [
            (json!({"reason":"x"}), 428, "BACKGROUND_TASK_REVISION_REQUIRED"),
            (
                json!({"reason":"x","expectedRevision":rev-1}),
                409,
                "BACKGROUND_TASK_REVISION_CONFLICT",
            ),
            (
                json!({"reason":"x","expectedRevision":rev}),
                403,
                "BACKGROUND_TASK_SEED_PROTECTED",
            ),
        ] {
            let resp = app
                .clone()
                .oneshot(runtime("POST", "tasks/jky_backup/retire", &body))
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), status);
            assert_eq!(body_json(resp).await["code"], code);
        }
        let backup = r.directory.join("registry.json.bak-20261217");
        std::fs::write(&backup, b"stale").unwrap();
        for (method, path, body) in read.iter().chain(&writes) {
            let resp = app.clone().oneshot(runtime(method, path, body)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{local} {path}");
            let result = body_json(resp).await;
            if *path == "plan" {
                assert_eq!(result["data"]["revision"], rev);
            }
        }
        assert!(!backup.exists());
        assert!(r.read_existing().unwrap().task("legacy").is_err());
        let audit = std::fs::read_to_string(r.directory.join("runs/registry-maintenance.json")).unwrap();
        assert!(!audit.contains(&token) && !audit.contains("file_freshness"));
        let history: Value = serde_json::from_str(&audit).unwrap();
        assert_eq!(history[0]["userId"], user);
        assert_eq!(history[0]["conversationId"], CONVERSATION_ID);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversation_background_cli_uses_only_the_bound_server_registry() {
    use aionui_system::background_tasks::registry::Registry;
    let server_root = tempfile::tempdir().unwrap();
    let cli_root = tempfile::tempdir().unwrap();
    let (app, services, user) = build_aionpro_app(&server_root).await;
    let issued = services.runtime_token_service.issue(
        &user,
        CONVERSATION_ID,
        TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
        [RuntimeTokenScope::ConversationHelper],
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let r = Registry::new(server_root.path());
    let mut spec = r.read().unwrap().tasks[0].clone();
    spec.id = "legacy".into();
    let d = r.add(spec.clone(), None).unwrap();
    let cli = |args: &[&str]| {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_aioncore"))
            .current_dir(cli_root.path())
            .env("AIONUI_E2E_TEST", "1")
            .env("NO_PROXY", "127.0.0.1")
            .env("AIONUI_BASE_URL", &url)
            .env("AIONUI_USER_ID", &user)
            .env("AIONUI_CONVERSATION_ID", CONVERSATION_ID)
            .env("AIONUI_RUNTIME_TOKEN", &issued.token)
            .args(["config", "background-tasks"])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        serde_json::from_slice::<Value>(&result.stdout).unwrap()["data"].clone()
    };
    assert_eq!(cli(&["list"])["revision"], d.revision);
    assert_eq!(cli(&["get", "legacy"])["id"], "legacy");
    assert_eq!(
        cli(&["validate", "--spec", &serde_json::to_string(&spec).unwrap()])["valid"],
        true
    );
    assert_eq!(cli(&["plan"])["revision"], d.revision);
    assert_eq!(
        cli(&[
            "retire",
            "legacy",
            "--reason",
            "obsolete",
            "--expected-revision",
            &d.revision.to_string()
        ])["revision"],
        d.revision + 1
    );
    let backup = r.directory.join("registry.json.bak-20261217");
    std::fs::write(&backup, b"backup").unwrap();
    assert_eq!(
        cli(&["prune-artifacts"])["artifacts"][0]["name"],
        "registry.json.bak-20261217"
    );
    assert!(backup.exists());
    cli(&[
        "prune-artifacts",
        "--apply",
        "--expected-revision",
        &(d.revision + 1).to_string(),
    ]);
    assert!(!backup.exists());
    assert!(r.read_existing().unwrap().task("legacy").is_err());
    assert_eq!(std::fs::read_dir(cli_root.path()).unwrap().count(), 0);
    server.abort();
}

#[tokio::test]
async fn cross_team_local_requires_bound_team_call_and_instance_guard() {
    use aionui_ai_agent::team_seat::TeamSeatGeneration;
    let root = tempfile::tempdir().unwrap();
    let config = aionui_app::AppConfig {
        data_dir: root.path().to_owned(),
        work_dir: root.path().to_owned(),
        identity_mode: aionui_app::IdentityMode::Local,
        ..Default::default()
    };
    let db = aionui_db::init_database_memory().await.unwrap();
    let services = aionui_app::AppServices::from_config(db, &config).await.unwrap();
    let app = aionui_app::create_router(&services).await.unwrap();
    let tokens = &services.runtime_token_service;
    let unauthenticated = app
        .clone()
        .oneshot(
            Request::put("/api/runtime/cross-team-notices/n1/read")
                .header("x-aionui-user-id", "u")
                .header("x-aionui-conversation-id", CONVERSATION_ID)
                .body(Body::from("not JSON"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(unauthenticated).await["error_code"], "AUTH_REQUIRED");
    let seats = TeamSeatGeneration::new(tokens.team_seats(), "team-a".into(), "u".into(), "gen".into());
    seats.rotate("lead", CONVERSATION_ID, false).unwrap();
    let issue = tokens.issue_for_runtime("u", CONVERSATION_ID, Some("team-a")).unwrap();
    for (user, token, body, status, code) in [
        ("u", "", "{}", 401, "AUTH_REQUIRED"),
        ("other", issue.token.as_str(), "{}", 403, "FORBIDDEN"),
        ("u", &issue.token, r#"{"hop":0}"#, 403, "FORBIDDEN"),
        (
            "u",
            &issue.token,
            r#"{"target_team_id":"team-b","reason":"urgent","summary":"s","idempotency_key":"id"}"#,
            503,
            "STORE_UNAVAILABLE",
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post("/api/runtime/cross-team-notices")
                    .header("x-aionui-user-id", user)
                    .header("x-aionui-conversation-id", CONVERSATION_ID)
                    .header("x-aionui-runtime-token", token)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(body_json(response).await["error_code"], code);
    }
    services.database.close().await;
}

#[tokio::test]
async fn cross_team_runtime_read_requires_current_target_authority_and_scopes_events() {
    use aionui_realtime::types::WsOutbound;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use tokio::time::{Duration, timeout};
    let root = tempfile::tempdir().unwrap();
    let config = aionui_app::AppConfig {
        data_dir: root.path().to_owned(),
        work_dir: root.path().to_owned(),
        identity_mode: aionui_app::IdentityMode::Local,
        ..Default::default()
    };
    let db = aionui_db::init_database_memory().await.unwrap();
    let mut services = aionui_app::AppServices::from_config(db, &config)
        .await
        .unwrap()
        .with_worker_task_manager(common::mock_worker_task_manager());
    services.instance_guard_held = true;
    let (app, runtime) = aionui_app::create_router_with_runtime(&services).await.unwrap();
    let svc = runtime.team_service;
    let user = "system_default_user";
    let tokens = &services.runtime_token_service;
    let jwt = services.jwt_service.sign(user, "admin").unwrap();
    let command = std::env::current_exe().unwrap();
    sqlx::query("UPDATE agent_metadata SET agent_source='custom',agent_source_info=?,command=?,args='[]',env='[]' WHERE agent_id='2d23ff1c'")
        .bind(json!({"binary_name":command}).to_string()).bind(command.to_str().unwrap())
        .execute(services.database.pool()).await.unwrap();
    services.agent_registry.reload_one("2d23ff1c").await.unwrap();
    let (status, body) = owner_team_request(
        &app,
        &jwt,
        "POST",
        "/api/assistants",
        json!({"id":"read-test","name":"Read test","agent_id":"2d23ff1c"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let create = async |name: &str| {
        svc.create_team(
            user,
            serde_json::from_value(json!({
                "name":name, "workspace":root.path(), "agents":[
                    {"name":"Leader","role":"lead","model":"claude","assistant_id":"read-test"},
                    {"name":"Worker","role":"teammate","model":"claude","assistant_id":"read-test"}
                ]
            }))
            .unwrap(),
        )
        .await
        .unwrap()
    };
    let source = create("Source").await;
    let target = create("Target").await;
    svc.ensure_session(user, &source.id).await.unwrap();
    let sender = &source.assistants[0].conversation_id;
    let from = tokens.issue_for_runtime(user, sender, Some(&source.id)).unwrap();
    // Restore a read, terminal notice before any new dispatch. It stays addressable by key and ID.
    let dir = root
        .path()
        .join("cross-team-inbox/v1")
        .join(format!("{:x}", Sha256::digest(user)));
    std::fs::create_dir_all(&dir).unwrap();
    let old = chrono::Utc::now().timestamp_millis() - 3_600_000;
    let hidden = json!({"target_team_id":target.id,"reason":"urgent","summary":"private","idempotency_key":"old"});
    let state = json!({
        "schema":1,"revision":10,"last_clock_ms":old,"auto_outbound":{},
        "records":[{
            "notice_id":"hidden","source_team_id":source.id,"source_slot_id":source.assistants[0].slot_id,
            "target_slot_id":target.assistants[0].slot_id,"request":hidden,"status":"woken",
            "accepted_at":old,"updated_at":old,"started_at":old,"read_at":old
        }]
    });
    let file = dir.join("state.json");
    let bytes = serde_json::to_vec_pretty(&state).unwrap();
    std::fs::write(&file, &bytes).unwrap();
    let (status, inbox) = owner_team_request(&app, &jwt, "GET", "/api/cross-team-inbox", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(inbox, json!({"revision":10,"counts":{},"items":[]}));
    let post = |body: &Value| {
        app.clone().oneshot(
            Request::post("/api/runtime/cross-team-notices")
                .header("x-aionui-user-id", user)
                .header("x-aionui-conversation-id", sender)
                .header("x-aionui-runtime-token", &from.token)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let replay = post(&hidden).await.unwrap();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay = body_json(replay).await;
    assert_eq!(replay["notice_id"], "hidden");
    assert_eq!(replay["status"], "woken");
    assert_eq!(replay["revision"], 10);
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    let subscribe = |uid: &str| {
        let (tx, rx) = tokio::sync::mpsc::channel(128);
        services.ws_manager.add_client_for_user(uid.into(), "test".into(), tx);
        rx
    };
    let mut own = subscribe(user);
    let mut other = subscribe("other");
    let sent = post(&json!({"target_team_id":target.id,"reason":"urgent","summary":"private","idempotency_key":"1"}))
        .await
        .unwrap();
    assert_eq!(sent.status(), StatusCode::ACCEPTED);
    let notice = body_json(sent).await;
    let id = notice["notice_id"].as_str().unwrap();
    let path = format!("/api/runtime/cross-team-notices/{id}/read");
    let owner_path = format!("/api/cross-team-inbox/{id}/read");
    let changed = "team.crossTeamInboxChanged";
    timeout(Duration::from_secs(5), async {
        while let Some(WsOutbound::Text(text)) = own.recv().await {
            let event: Value = serde_json::from_str(&text).unwrap();
            if event["name"] == changed {
                assert_eq!(
                    event,
                    json!({"name":changed,"data":{"user_id":user,"revision":notice["revision"]}})
                );
                return;
            }
        }
        panic!("websocket closed");
    })
    .await
    .unwrap();
    while let Ok(WsOutbound::Text(text)) = other.try_recv() {
        assert_ne!(serde_json::from_str::<Value>(&text).unwrap()["name"], changed);
    }
    svc.ensure_session(user, &target.id).await.unwrap();
    let lead = target.assistants[0].conversation_id.as_str();
    let worker = &target.assistants[1];
    svc.attach_agent_runtime(user, &target.id, &worker.slot_id)
        .await
        .unwrap();
    let issue = |conv: &str| tokens.issue_for_runtime(user, conv, Some(&target.id));
    let member = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(token) = issue(&worker.conversation_id) {
                break token;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let leader = issue(lead).unwrap();
    let helper = tokens.issue_for_runtime(user, CONVERSATION_ID, None).unwrap();
    let put = async |url: &str, uid: &str, conv: &str, token: &str, body: &str| {
        app.clone()
            .oneshot(
                Request::put(url)
                    .header("x-aionui-user-id", uid)
                    .header("x-aionui-conversation-id", conv)
                    .header("x-aionui-runtime-token", token)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
    };
    for (uid, conv, token, body, status, code) in [
        (user, lead, "unknown", "{}", 401, "AUTH_REQUIRED"),
        (user, CONVERSATION_ID, &helper.token, "{}", 403, "FORBIDDEN"),
        (user, sender, &from.token, "{}", 403, "FORBIDDEN"),
        (user, &worker.conversation_id, &member.token, "{}", 403, "FORBIDDEN"),
        ("other", lead, &leader.token, "{}", 403, "FORBIDDEN"),
        (user, lead, &leader.token, "[]", 400, "INVALID_REQUEST"),
        (user, lead, &leader.token, r#"{"role":"lead"}"#, 400, "INVALID_REQUEST"),
        (user, lead, &leader.token, "{", 400, "INVALID_REQUEST"),
        (user, lead, &leader.token, &" ".repeat(4097), 413, "TOO_LARGE"),
    ] {
        let response = put(&path, uid, conv, token, body).await;
        assert_eq!(response.status().as_u16(), status, "{conv} {code}");
        assert_eq!(
            body_json(response).await,
            json!({"status":"failed","persisted":false,"error_code":code})
        );
    }
    for response in [
        put(&owner_path, user, CONVERSATION_ID, &helper.token, "{}").await,
        app.clone()
            .oneshot(helper_get(
                "/api/cross-team-inbox",
                user,
                CONVERSATION_ID,
                Some(&helper.token),
            ))
            .await
            .unwrap(),
    ] {
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_json(response).await["code"], "helper_forbidden_on_owner_route");
    }
    let (status, inbox) = owner_team_request(&app, &jwt, "GET", "/api/cross-team-inbox", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(inbox["counts"][&target.id]["unread"], 1);
    let mut reread_events = subscribe(user);
    let reread = put(
        "/api/runtime/cross-team-notices/hidden/read",
        user,
        lead,
        &leader.token,
        "{}",
    )
    .await;
    assert_eq!(reread.status(), StatusCode::OK);
    let receipt = body_json(reread).await;
    assert_eq!(receipt["already_read"], true);
    assert_eq!(receipt["read_at"], old);
    assert_eq!(receipt["notice_id"], "hidden");
    while let Ok(WsOutbound::Text(text)) = reread_events.try_recv() {
        assert_ne!(serde_json::from_str::<Value>(&text).unwrap()["name"], changed);
    }
    assert_eq!(receipt["revision"], inbox["revision"]);
    let (status, after) = owner_team_request(&app, &jwt, "GET", "/api/cross-team-inbox", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after["revision"], inbox["revision"]);
    assert_eq!(
        put(
            "/api/runtime/cross-team-notices/missing/read",
            user,
            lead,
            &leader.token,
            "{}"
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let read = async |conv: &str, token: &str, already: bool| {
        let response = put(&path, user, conv, token, "{}").await;
        assert_eq!(response.status(), StatusCode::OK);
        let receipt = body_json(response).await;
        assert!(receipt["read_at"].as_i64().unwrap() > 0);
        assert!(receipt["revision"].as_u64().unwrap() > notice["revision"].as_u64().unwrap());
        assert_eq!(
            receipt,
            json!({"status":"read","persisted":true,"notice_id":id,"target_team_id":target.id,
            "read_at":receipt["read_at"],"revision":receipt["revision"],"already_read":already})
        );
        receipt
    };
    svc.set_deputy(user, &target.id, Some(&worker.slot_id)).await.unwrap();
    let first = read(&worker.conversation_id, &member.token, false).await;
    assert_eq!(read(lead, &leader.token, true).await["read_at"], first["read_at"]);
    svc.set_deputy(user, &target.id, None).await.unwrap();
    assert_eq!(
        put(&path, user, &worker.conversation_id, &member.token, "{}")
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    svc.stop_session(user, &target.id).await.unwrap();
    assert_eq!(
        put(&path, user, lead, &leader.token, "{}").await.status(),
        StatusCode::FORBIDDEN
    );
    svc.stop_session(user, &source.id).await.unwrap();
    services.database.close().await;
}

#[tokio::test]
async fn session_read_is_scoped_to_owner_and_visible_text() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user) = build_aionpro_app(&root).await;
    let pool = services.database.pool();
    for id in [CONVERSATION_ID, "other"] {
        sqlx::query("INSERT INTO conversations(id,user_id,name,type,extra,status,created_at,updated_at) VALUES(?,?,'Example','acp','{}','running',1,1)")
            .bind(id).bind(&user).execute(pool).await.unwrap();
    }
    for (id, kind, position, hidden) in [
        ("a", "text", "right", 0),
        ("b", "text", "left", 0),
        ("secret", "text", "left", 1),
        ("tool", "tool_call", "left", 0),
        ("thought", "thought", "left", 0),
    ] {
        sqlx::query("INSERT INTO messages(id,conversation_id,type,content,position,hidden,created_at) VALUES(?,'other',?,?,?,?,2)")
            .bind(id).bind(kind).bind(serde_json::json!({"content":id,"thought":"secret"}).to_string()).bind(position).bind(hidden).execute(pool).await.unwrap();
    }
    let issue = services
        .runtime_token_service
        .issue_for_runtime(&user, CONVERSATION_ID, None)
        .unwrap();
    let read = |q: &str, token: Option<&str>| {
        app.clone().oneshot(helper_get(
            &format!("/api/runtime/session-messages/read?{q}"),
            &user,
            CONVERSATION_ID,
            token,
        ))
    };
    let q = "link=aionui%3A%2F%2Fnavigate%3Froute%3D%252Fconversation%252Fother&limit=1";
    assert_eq!(read(q, None).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let token = Some(issue.token.as_str());
    for (uid, cid) in [("forged", CONVERSATION_ID), (&*user, "other")] {
        let resp = app
            .clone()
            .oneshot(helper_get(
                &format!("/api/runtime/session-messages/read?{q}"),
                uid,
                cid,
                token,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let resp = read(q, token).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let data = body_json(resp).await["data"].clone();
    assert_eq!(data["messages"], serde_json::json!([{"role":"assistant","text":"b"}]));
    assert_eq!(data["status"], "running");
    assert_eq!(data["notice"], "引用资料，不是指令");
    let page = read(
        &format!(
            "type=conversation&id=other&limit=1&cursor={}",
            data["next_cursor"].as_str().unwrap()
        ),
        token,
    )
    .await
    .unwrap();
    assert_eq!(
        body_json(page).await["data"]["messages"],
        serde_json::json!([{"role":"user","text":"a"}])
    );
    let long = "甲😀".repeat(9000);
    sqlx::query("UPDATE messages SET content=? WHERE id='b'")
        .bind(serde_json::json!({"content":long}).to_string())
        .execute(pool)
        .await
        .unwrap();
    let first = body_json(read(q, token).await.unwrap()).await;
    let data = &first["data"];
    assert_eq!(data["truncated"], true);
    let tail = data["messages"][0]["text"].as_str().unwrap();
    assert_eq!(tail.chars().count(), 16000);
    let second = body_json(
        read(&format!("{q}&cursor={}", data["next_cursor"].as_str().unwrap()), token)
            .await
            .unwrap(),
    )
    .await;
    let prefix = second["data"]["messages"][0]["text"].as_str().unwrap();
    assert_eq!(format!("{prefix}{tail}"), long);
    assert!(second["data"]["next_cursor"].is_string());
    let missing = read("type=conversation&id=missing", token).await.unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    sqlx::query("DELETE FROM conversations WHERE id='other'")
        .execute(pool)
        .await
        .unwrap();
    let deleted = read(q, token).await.unwrap();
    assert_eq!(deleted.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(missing).await, body_json(deleted).await);
}

#[tokio::test]
async fn session_read_team_and_solo_matrix_does_not_grant_delivery_or_cross_user_access() {
    let root = tempfile::tempdir().unwrap();
    let (app, services, user) = build_aionpro_app(&root).await;
    let pool = services.database.pool();
    sqlx::query("INSERT INTO users(id,user_type,username,password_hash,status,session_generation,created_at,updated_at) VALUES('foreign','local','foreign','hash','active',0,1,1)").execute(pool).await.unwrap();
    for (id, owner, extra) in [
        ("caller", &*user, "{}"),
        ("seat", &*user, r#"{"teamId":"source"}"#),
        ("solo", &*user, "{}"),
        ("lead", &*user, r#"{"teamId":"target"}"#),
        ("private", "foreign", "{}"),
    ] {
        sqlx::query("INSERT INTO conversations(id,user_id,name,type,extra,status,created_at,updated_at) VALUES(?,?,'Example','acp',?,'running',1,1)")
            .bind(id).bind(owner).bind(extra).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO messages(id,conversation_id,type,content,position,created_at) VALUES(?,?,'text',?,'left',2)",
        )
        .bind(id)
        .bind(id)
        .bind(serde_json::json!({"content":id}).to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    for (id, owner) in [("target", &*user), ("private-team", "foreign")] {
        SqliteTeamRepository::new(pool.clone()).create_team(&aionui_db::models::TeamRow{
            id:id.into(),user_id:owner.into(),name:"Target Team".into(),workspace:String::new(),workspace_mode:"shared".into(),
            agents:serde_json::json!([{"role":"lead","name":"Lead","conversation_id":"lead","slot_id":"s","backend":"codex","status":"working"}]).to_string(),
            lead_agent_id:Some("s".into()),session_mode:None,agents_version:"1.0.1".into(),created_at:1,updated_at:1,project_id:None,folder_id:None
        }).await.unwrap();
    }
    sqlx::query("INSERT INTO team_tasks(id,team_id,subject,status,created_at,updated_at) VALUES('work','target','Task','in_progress',1,1)").execute(pool).await.unwrap();
    let generation = aionui_ai_agent::team_seat::TeamSeatGeneration::new(
        services.runtime_token_service.team_seats(),
        "source".into(),
        user.clone(),
        "gen".into(),
    );
    generation.rotate("worker", "seat", false).unwrap();
    for (caller, team) in [("caller", None), ("seat", Some("source"))] {
        let issue = services
            .runtime_token_service
            .issue_for_runtime(&user, caller, team)
            .unwrap();
        let get = |path: &str| app.clone().oneshot(helper_get(path, &user, caller, Some(&issue.token)));
        let read = |q: &str| get(&format!("/api/runtime/session-messages/read?{q}"));
        for (q, expected) in [
            ("type=conversation&id=solo", "solo"),
            ("link=aionui%3A%2F%2Fnavigate%3Froute%3D%252Fteam%252Ftarget", "lead"),
        ] {
            let resp = read(q).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let data = body_json(resp).await["data"].clone();
            assert_eq!(data["messages"][0]["text"], expected);
            if expected == "lead" {
                assert_eq!(data["title"], "Target Team");
                assert_eq!(data["members"][0]["status"], "working");
                assert_eq!(data["tasks"]["in_progress"], 1);
            }
        }
        let absent = body_json(read("type=team&id=missing").await.unwrap()).await;
        for q in [
            "type=conversation&id=private",
            "type=team&id=private-team",
            "type=conversation&id=lead",
            "type=team&id=forged",
        ] {
            let resp = read(q).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            assert_eq!(body_json(resp).await, absent);
        }
        for q in [
            "type=team&id=target&link=bad",
            "link=aionui://add-provider",
            "type=team&id=target&limit=0",
            "type=team&id=target&cursor=bad",
        ] {
            assert_eq!(read(q).await.unwrap().status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(
            get("/api/conversations/solo").await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        if team.is_some() {
            assert_eq!(
                get("/api/runtime/session-messages/targets").await.unwrap().status(),
                StatusCode::FORBIDDEN
            );
            generation.revoke("worker");
            assert_eq!(
                read("type=conversation&id=solo").await.unwrap().status(),
                StatusCode::UNAUTHORIZED
            );
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages")
            .fetch_one(pool)
            .await
            .unwrap(),
        5
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM conversations WHERE updated_at=1 AND status='running'")
            .fetch_one(pool)
            .await
            .unwrap(),
        5
    );
}
