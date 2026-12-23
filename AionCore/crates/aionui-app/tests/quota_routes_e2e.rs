use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use aionui_ai_agent::protocol::send_error::AgentSendError;
use aionui_ai_agent::types::{BuildTaskOptions, SendMessageData};
use aionui_ai_agent::{
    AcpSessionBuildContext, AgentError, AgentInstance, AgentSessionContext, AgentSessionKind, AgentStreamEvent,
    ConversationContext, IAgentTask, IMockAgent, IWorkerTaskManager, WorkerTaskManagerImpl, WorkspaceContext,
};
use aionui_app::{AppConfig, AppServices, IdentityMode, build_module_states, create_router_with_states};
use aionui_auth::WEB_HOST_PROXY_HEADER;
use aionui_common::{AgentKillReason, AgentType, ConversationStatus, ProviderWithModel, now_ms};
use aionui_db::UserType;
use aionui_system::quota::vault::{InMemoryVaultBackend, VaultBackend};
use aionui_system::quota::{ExternalProcessInfo, ProviderEnv, QuotaProvider};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::broadcast;
use tower::ServiceExt;
use wiremock::matchers::{header as header_matches, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const USER: &str = "system_default_user";

async fn local_services(root: &tempfile::TempDir) -> AppServices {
    let configuration = AppConfig {
        data_dir: root.path().join("data"),
        work_dir: root.path().to_owned(),
        local: true,
        identity_mode: IdentityMode::Local,
        ..Default::default()
    };
    fs::create_dir_all(&configuration.data_dir).unwrap();
    AppServices::from_config(aionui_db::init_database_memory().await.unwrap(), &configuration)
        .await
        .unwrap()
}

async fn body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

fn request(method: &str, uri: &str, json: Option<Value>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if json.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    builder
        .body(json.map_or_else(Body::empty, |json| Body::from(json.to_string())))
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>) -> Response {
    app.clone().oneshot(request).await.unwrap()
}

fn auto_session_request() -> Request<Body> {
    let mut request = request("POST", "/api/webui/auto-session", None);
    request
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()));
    request
}

fn session_cookie(response: &Response) -> &str {
    assert_eq!(response.status(), StatusCode::OK);
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|value| value.to_str().unwrap().split(';').next().unwrap())
        .find(|cookie| cookie.starts_with("aionui-session="))
        .unwrap()
}

#[tokio::test]
async fn local_quota_distinguishes_proxy_session_and_tcp_peer() {
    let root = tempfile::tempdir().unwrap();
    let services = local_services(&root).await;
    let (mut states, _) = build_module_states(&services).await.unwrap();
    states.quota.service = Arc::new(states.quota.service.isolated_copy().unwrap());
    let app = create_router_with_states(&services, states);

    let mut local = request("GET", "/api/quota", None);
    local
        .extensions_mut()
        .insert(ConnectInfo("127.0.0.1:50000".parse::<SocketAddr>().unwrap()));
    assert_eq!(send(&app, local).await.status(), StatusCode::OK);

    for (method, route) in [("GET", "/api/quota"), ("POST", "/api/quota/accounts/switch")] {
        let mut proxy = request(method, route, None);
        proxy
            .headers_mut()
            .insert("x-aionui-proxy", "web-host".parse().unwrap());
        assert_eq!(send(&app, proxy).await.status(), StatusCode::UNAUTHORIZED);
    }

    for blocked_header in ["x-aionui-proxy", aionui_auth::RUNTIME_TOKEN_HEADER] {
        let mut blocked = auto_session_request();
        blocked.headers_mut().insert(blocked_header, "".parse().unwrap());
        let response = send(&app, blocked).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
    }

    let response = send(&app, auto_session_request()).await;
    let session_cookie = session_cookie(&response);
    let proxy_session = || {
        Request::builder()
            .uri("/api/quota")
            .header("x-aionui-proxy", "web-host")
            .header(header::COOKIE, session_cookie)
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(send(&app, proxy_session()).await.status(), StatusCode::OK);
    services.user_repo.increment_session_generation(USER).await.unwrap();
    assert_eq!(send(&app, proxy_session()).await.status(), StatusCode::UNAUTHORIZED);

    let mut remote = request("GET", "/api/quota", None);
    remote
        .extensions_mut()
        .insert(ConnectInfo("192.168.1.88:50000".parse::<SocketAddr>().unwrap()));
    let response = send(&app, remote).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(body(response).await["code"], "helper_forbidden_on_owner_route");
    let mut services = services;
    services.local = false;
    let (states, _) = build_module_states(&services).await.unwrap();
    let non_local = create_router_with_states(&services, states);
    let response = send(&non_local, auto_session_request()).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!response.headers().contains_key(header::SET_COOKIE));
    services.database.close().await;
}

#[tokio::test]
async fn local_proxy_rejects_aionpro_session_and_resolves_local_cron_with_auto_session() {
    const JOB_ID: &str = "local-cron-job";
    const JOB_NAME: &str = "Local cron job";
    const CONVERSATION_ID: &str = "local-cron-conversation";
    const ASSISTANT_ID: &str = "local-cron-assistant";
    const TASK_PATH: &str = "/api/background-tasks/tasks/local-cron-task";

    let root = tempfile::tempdir().unwrap();
    let services = local_services(&root).await;
    let old_user = services
        .user_repo
        .ensure_external_user(UserType::Aionpro, "legacy-aionpro", Default::default())
        .await
        .unwrap();
    let old_access_token = services
        .jwt_service
        .sign_with_session_generation(&old_user.id, "legacy-aionpro", old_user.session_generation)
        .unwrap();
    let old_cookie = format!("aionui-session={old_access_token}");

    let pool = services.database.pool();
    sqlx::query(
        "INSERT INTO conversations (id, user_id, name, type, extra, status, created_at, updated_at)
         VALUES (?, ?, 'Local cron conversation', 'acp', '{}', 'finished', 1, 1)",
    )
    .bind(CONVERSATION_ID)
    .bind(USER)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO cron_jobs
         (id, user_id, name, enabled, schedule_kind, schedule_value, payload_message, conversation_id,
          agent_config, created_by, created_at, updated_at)
         VALUES (?, ?, ?, 0, 'every', '60000', 'fixture', ?, ?, 'user', 1, 1)",
    )
    .bind(JOB_ID)
    .bind(USER)
    .bind(JOB_NAME)
    .bind(CONVERSATION_ID)
    .bind(json!({"name": "Local cron assistant", "assistant_id": ASSISTANT_ID}).to_string())
    .execute(pool)
    .await
    .unwrap();

    // Only the in-memory cron probe should run in this test.
    let registry_dir = services.data_dir.join("background-tasks");
    fs::create_dir_all(&registry_dir).unwrap();
    fs::write(
        registry_dir.join("registry.seed.json"),
        json!({
            "schemaVersion": 1,
            "revision": 1,
            "updatedAt": "2026-01-01T00:00:00Z",
            "sources": {},
            "tasks": [{
                "id": "local-cron-task",
                "name": "Local cron task",
                "probes": [{"kind": "aionui_cron", "jobId": JOB_ID}]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let (mut states, _) = build_module_states(&services).await.unwrap();
    states.quota.service = Arc::new(states.quota.service.isolated_copy().unwrap());
    let app = create_router_with_states(&services, states);
    let assistant = request(
        "POST",
        "/api/assistants",
        Some(json!({"id": ASSISTANT_ID, "name": "Local cron assistant", "agent_id": "2d23ff1c"})),
    );
    assert_eq!(send(&app, assistant).await.status(), StatusCode::CREATED);
    let proxy_get = |path: &str, cookie: &str| {
        Request::builder()
            .uri(path)
            .header(WEB_HOST_PROXY_HEADER, "web-host")
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap()
    };

    let issued_session = send(&app, auto_session_request()).await;
    let response = send(&app, proxy_get(TASK_PATH, session_cookie(&issued_session))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let detail = body(response).await;
    let probe = &detail["data"]["probeResults"][0];
    assert_eq!(probe["probe"]["kind"], "aionui_cron");
    assert_eq!(probe["result"]["summary"], JOB_NAME);
    assert_eq!(probe["result"]["details"]["details"]["jobId"], JOB_ID);

    for path in [TASK_PATH, "/api/background-tasks/status", "/api/quota"] {
        let response = send(&app, proxy_get(path, &old_cookie)).await;
        let status = response.status();
        let payload = body(response).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {payload}");
        assert_eq!(payload["code"], "UNAUTHORIZED", "{path}");
    }
    services.database.close().await;
}

#[tokio::test]
async fn isolation_has_no_host_backend_and_refuses_mutation() {
    let root = tempfile::tempdir().unwrap();
    let services = local_services(&root).await;
    let (mut states, _) = build_module_states(&services).await.unwrap();
    states.quota.service = Arc::new(states.quota.service.isolated_copy().unwrap());
    let app = create_router_with_states(&services, states);
    let key = "a".repeat(32);
    for request in [
        request("GET", "/api/quota", None),
        request("POST", "/api/quota/refresh", Some(json!({}))),
    ] {
        let response = send(&app, request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = body(response).await;
        let accounts = body["data"]["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 3);
        for account in accounts {
            assert_eq!(account["status"], "unavailable");
            assert_eq!(
                account["reason"],
                "Local account lookup is disabled in an isolated instance."
            );
        }
    }
    for request in [
        request(
            "POST",
            "/api/quota/accounts/switch",
            Some(json!({"provider":"codex","accountKey":key})),
        ),
        request("DELETE", &format!("/api/quota/accounts/codex/{key}"), None),
    ] {
        let response = send(&app, request).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(body(response).await["code"], "ISOLATED_RUNTIME_FORBIDDEN");
    }
    assert!(!services.data_dir.join("quota-panel").exists());
    services.database.close().await;
}

#[tokio::test]
async fn failed_upgrade_closes_the_http1_transport() {
    let root = tempfile::tempdir().unwrap();
    let services = local_services(&root).await;
    let (states, _) = build_module_states(&services).await.unwrap();
    let app = create_router_with_states(&services, states);
    for path in ["/ws", "/api/stt/stream"] {
        let response = send(&app, request("GET", path, None)).await;
        assert_ne!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(response.headers()[header::CONNECTION], "close");
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .unwrap();
    });
    for path in ["/ws", "/api/stt/stream"] {
        let response = tokio::time::timeout(Duration::from_secs(5), async {
            let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
            socket
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut response = Vec::new();
            socket.read_to_end(&mut response).await.unwrap();
            String::from_utf8_lossy(&response).to_ascii_lowercase()
        })
        .await
        .expect("HTTP transport should close after the failed upgrade");
        assert!(response.contains("\r\nconnection: close\r\n"));
    }
    server.abort();
    let _ = server.await;
    services.database.close().await;
}

struct OfflineCodex {
    id: String,
    stops: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl IAgentTask for OfflineCodex {
    fn agent_type(&self) -> AgentType {
        AgentType::Acp
    }
    fn conversation_id(&self) -> &str {
        &self.id
    }
    fn workspace(&self) -> &str {
        "."
    }
    fn status(&self) -> Option<ConversationStatus> {
        Some(ConversationStatus::Finished)
    }
    fn last_activity_at(&self) -> i64 {
        now_ms() - 100
    }
    fn runtime_provider_label(&self) -> Option<&str> {
        Some("codex")
    }
    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        broadcast::channel(4).1
    }

    async fn send_message(&self, _: SendMessageData) -> Result<(), AgentSendError> {
        Ok(())
    }
    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    fn kill(&self, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.stops.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

impl IMockAgent for OfflineCodex {}

fn task_options(root: &tempfile::TempDir, id: &str) -> BuildTaskOptions {
    BuildTaskOptions::new(AgentSessionContext {
        conversation: ConversationContext {
            conversation_id: id.into(),
            user_id: USER.into(),
            agent_type: AgentType::Acp,
            source: None,
        },
        workspace: WorkspaceContext {
            path: root.path().to_string_lossy().into_owned(),
            stored_path: root.path().to_string_lossy().into_owned(),
            is_custom: true,
        },
        model: ProviderWithModel {
            provider_id: "fixture".into(),
            model: "fixture".into(),
            use_model: None,
        },
        skills: Vec::new(),
        runtime_env: Vec::new(),
        team: None,
        kind: AgentSessionKind::Acp(Box::new(AcpSessionBuildContext {
            config: Default::default(),
            team: None,
            belongs_to_team: false,
            session_id: None,
            session_snapshot: None,
            anchor_ticket: None,
        })),
    })
}

fn fake_codex(user: &str, access: &str, mut seed: u32) -> Vec<u8> {
    let claims = BASE64_URL_SAFE_NO_PAD.encode(
        json!({
            "email": format!("{user}@example.com"),
            "sub": user,
            "https://api.openai.com/auth":{"chatgpt_user_id":user,"chatgpt_account_id":"fixture-workspace"}
        })
        .to_string(),
    );
    let bytes: Vec<u8> = (0..3550)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    serde_json::to_vec(&json!({
        "tokens":{"id_token":format!("x.{claims}.x"),"access_token":access,"refresh_token":BASE64_URL_SAFE_NO_PAD.encode(bytes)}
    })).unwrap()
}

#[tokio::test]
async fn forced_codex_switch_uses_large_backup_and_reaps_real_worker_manager_task() {
    let root = tempfile::tempdir().unwrap();
    let mut services = local_services(&root).await;
    let stops = Arc::new(AtomicUsize::new(0));
    let stops_for_factory = stops.clone();
    let manager = Arc::new(WorkerTaskManagerImpl::new(Arc::new(move |options| {
        let stops = stops_for_factory.clone();
        Box::pin(async move {
            Ok(AgentInstance::Mock(Arc::new(OfflineCodex {
                id: options.conversation_id().into(),
                stops,
            })))
        })
    })));
    services.worker_task_manager = manager.clone();
    let (mut states, _) = build_module_states(&services).await.unwrap();

    let server = MockServer::start().await;
    for token in ["fixture-a", "fixture-b"] {
        Mock::given(method("GET"))
            .and(path("/usage"))
            .and(header_matches("authorization", format!("Bearer {token}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "rate_limit":{"primary_window":{"used_percent":21,"limit_window_seconds":18000}},
                "credits":{"unlimited":true}
            })))
            .mount(&server)
            .await;
    }
    let mut env = ProviderEnv::new(root.path().to_owned());
    env.lock_dir = root.path().join("locks");
    env.codex_usage_url = format!("{}/usage", server.uri());
    fs::create_dir_all(&env.lock_dir).unwrap();
    fs::create_dir_all(&env.codex_home).unwrap();
    let auth = env.codex_home.join("auth.json");
    let vault = Arc::new(InMemoryVaultBackend::default());
    states.quota.service = Arc::new(
        states
            .quota
            .service
            .with_sources(
                env,
                vault.clone(),
                Arc::new(|provider| {
                    Ok(if provider == QuotaProvider::Codex {
                        vec![ExternalProcessInfo {
                            pid: 42,
                            name: "codex.exe".into(),
                        }]
                    } else {
                        Vec::new()
                    })
                }),
            )
            .unwrap(),
    );
    let app = create_router_with_states(&services, states);
    let a = fake_codex("first", "fixture-a", 42);
    let b = fake_codex("second", "fixture-b", 43);
    assert!(a.len() > 3000 && b.len() > 3000);
    fs::write(&auth, &a).unwrap();
    let refresh = || request("POST", "/api/quota/refresh", Some(json!({"provider":"codex"})));
    let response = send(&app, refresh()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let key_a = body(response).await["data"]["accounts"][1]["accountKey"]
        .as_str()
        .unwrap()
        .to_owned();
    let target = format!("aionui:account-vault:codex:{key_a}");
    assert!(vault.read_entry(&format!("{target}#g1-2")).unwrap().is_some());

    fs::write(&auth, &b).unwrap();
    let response = send(&app, refresh()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let key_b = body(response).await["data"]["accounts"][1]["accountKey"]
        .as_str()
        .unwrap()
        .to_owned();
    manager
        .get_or_build_task("quota-old", task_options(&root, "quota-old"))
        .await
        .unwrap();

    let switch = |force| {
        request(
            "POST",
            "/api/quota/accounts/switch",
            Some(json!({"provider":"codex","accountKey":key_a,"force":force})),
        )
    };
    let response = send(&app, switch(false)).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let conflict = body(response).await;
    assert_eq!(conflict["code"], "ACCOUNT_SWITCH_PRECONDITION");
    assert_eq!(conflict["details"]["inFlightConversations"], json!([]));
    assert_eq!(
        conflict["details"]["externalProcesses"],
        json!([{"pid":42,"name":"codex.exe"}])
    );
    assert_eq!(fs::read(&auth).unwrap(), b);
    assert!(manager.get_task("quota-old").is_some());

    let response = send(&app, switch(true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let snapshot = body(response).await;
    let account = &snapshot["data"]["accounts"][1];
    assert_eq!(account["accountKey"], key_a);
    assert_eq!(account["savedAccounts"].as_array().unwrap().len(), 2);
    assert_eq!(fs::read(&auth).unwrap(), a);
    assert!(manager.get_task("quota-old").is_none());
    assert_eq!(stops.load(Ordering::Relaxed), 1);

    let remove = |key: &str| request("DELETE", &format!("/api/quota/accounts/codex/{key}"), None);
    let response = send(&app, remove("not-a-hex-key")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(body(response).await["code"], "BAD_REQUEST");

    assert_eq!(send(&app, remove(&key_a)).await.status(), StatusCode::BAD_REQUEST);
    let response = send(&app, remove(&key_b)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body(response).await["data"]["accounts"][1]["savedAccounts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let response = send(&app, remove(&key_b)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(body(response).await["code"], "NOT_FOUND");

    services.database.close().await;
}
