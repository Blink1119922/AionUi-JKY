mod common;

use std::sync::Arc;

use aionui_ai_agent::team_seat::{TeamSeatGeneration, TeamSeatRegistry};
use aionui_api_types::{TeamMcpStdioConfig, WebSocketMessage};
use aionui_db::{ITeamRepository, models::TeamTaskRow};
use aionui_realtime::EventBroadcaster;
use aionui_team::mcp::protocol::{read_frame, write_frame};
use aionui_team::{Mailbox, TaskBoard, TeamAgent, TeamMcpServer, TeamPromptDumpConfig, TeammateManager, TeammateRole};
use common::MockTeamRepo;
use serde_json::{Value, json};
use tokio::net::TcpStream;

// ---------------------------------------------------------------------------
// Test infrastructure
// ---------------------------------------------------------------------------

struct RecordingBroadcaster {
    events: std::sync::Mutex<Vec<WebSocketMessage<Value>>>,
}

impl RecordingBroadcaster {
    fn new() -> Self {
        Self {
            events: std::sync::Mutex::new(vec![]),
        }
    }
}

impl EventBroadcaster for RecordingBroadcaster {
    fn broadcast(&self, event: WebSocketMessage<Value>) {
        self.events.lock().unwrap().push(event);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn make_agents() -> Vec<TeamAgent> {
    vec![
        TeamAgent {
            slot_id: "lead-1".into(),
            name: "Leader".into(),
            role: TeammateRole::Lead,
            deputy: false,
            conversation_id: "conv-lead".into(),
            backend: "acp".into(),
            model: "claude".into(),
            assistant_id: Some("lead-assistant".into()),
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        },
        TeamAgent {
            slot_id: "worker-1".into(),
            name: "Worker".into(),
            role: TeammateRole::Teammate,
            deputy: false,
            conversation_id: "conv-worker".into(),
            backend: "acp".into(),
            model: "claude".into(),
            assistant_id: Some("worker-assistant".into()),
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        },
    ]
}

struct TestEnv {
    server: TeamMcpServer,
    _repo: Arc<MockTeamRepo>,
    seats: Arc<TeamSeatGeneration>,
    registry: Arc<TeamSeatRegistry>,
}

impl TestEnv {
    fn token(&self, slot_id: &str) -> String {
        let agent = make_agents()
            .into_iter()
            .find(|agent| agent.slot_id == slot_id)
            .unwrap();
        let identity = self.registry.current("user-1", &agent.conversation_id).unwrap();
        self.registry
            .runtime_mcp_config(
                &identity,
                &TeamMcpStdioConfig {
                    team_id: "team-1".into(),
                    port: self.server.port(),
                    token: String::new(),
                    slot_id: slot_id.into(),
                    binary_path: "aioncore".into(),
                },
                false,
            )
            .unwrap()
            .token
    }
}

async fn setup() -> TestEnv {
    setup_with_prompt_dump(None).await
}

async fn setup_with_prompt_dump(prompt_dump: Option<TeamPromptDumpConfig>) -> TestEnv {
    setup_with_agents(prompt_dump, make_agents()).await
}

async fn setup_with_agents(prompt_dump: Option<TeamPromptDumpConfig>, agents: Vec<TeamAgent>) -> TestEnv {
    let repo = Arc::new(MockTeamRepo::new());
    let mailbox = Arc::new(Mailbox::new(repo.clone()));
    let task_board = Arc::new(TaskBoard::new(repo.clone()));
    let recorder = Arc::new(RecordingBroadcaster::new());
    let broadcaster: Arc<dyn EventBroadcaster> = recorder.clone();
    let scheduler = Arc::new(TeammateManager::new(
        "team-1".into(),
        "user-1".into(),
        &agents,
        mailbox,
        task_board,
        broadcaster.clone(),
    ));

    // W5-D29e: standalone MCP server without a live TeamSessionService —
    // the Weak cannot upgrade, so `team_spawn_agent` will surface the
    // service-unavailable error. Non-spawn tools still exercise scheduler
    // flows directly and do not hit this path.
    let registry = Arc::new(TeamSeatRegistry::default());
    let seats = Arc::new(TeamSeatGeneration::new(
        registry.clone(),
        "team-1".into(),
        "user-1".into(),
        "test-generation".into(),
    ));
    for agent in &agents {
        seats.rotate(&agent.slot_id, &agent.conversation_id, true).unwrap();
    }
    let server = TeamMcpServer::start_with_prompt_dump(
        seats.clone(),
        scheduler,
        "team-1".into(),
        broadcaster,
        std::sync::Weak::new(),
        prompt_dump,
    )
    .await
    .unwrap();

    TestEnv {
        server,
        _repo: repo,
        seats,
        registry,
    }
}

async fn connect_and_init(port: u16, token: &str, slot_id: &str) -> TcpStream {
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "auth_token": token,
            "slot_id": slot_id,
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0" }
        }
    });
    send_request(&mut stream, &init_req).await;
    let resp = read_response(&mut stream).await;
    assert!(resp["result"]["serverInfo"]["name"].is_string());

    stream
}

async fn send_request(stream: &mut TcpStream, request: &Value) {
    let data = serde_json::to_vec(request).unwrap();
    write_frame(stream, &data).await.unwrap();
}

async fn read_response(stream: &mut TcpStream) -> Value {
    let frame = read_frame(stream).await.unwrap();
    serde_json::from_slice(&frame).unwrap()
}

async fn http_rpc(env: &TestEnv, slot_id: &str, payload: Value) -> Value {
    http_rpc_with_auth(env.server.http_port(), slot_id, Some(&env.token(slot_id)), payload).await
}

async fn http_rpc_with_auth(port: u16, slot_id: &str, token: Option<&str>, payload: Value) -> Value {
    let response = read_http_response(post_http(port, slot_id, token, payload).await).await;
    let body = response.split("\r\n\r\n").nth(1).unwrap_or("");
    serde_json::from_str(body).unwrap()
}

async fn call_tool(stream: &mut TcpStream, id: u64, tool: &str, args: Value) -> Value {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": args
        }
    });
    send_request(stream, &req).await;
    read_response(stream).await
}

async fn list_tools(stream: &mut TcpStream, id: u64) -> Vec<String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/list"
    });
    send_request(stream, &req).await;
    let resp = read_response(stream).await;
    resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

fn extract_text(resp: &Value) -> String {
    resp["result"]["content"][0]["text"].as_str().unwrap_or("").to_string()
}

fn is_error_response(resp: &Value) -> bool {
    resp["result"]["isError"].as_bool().unwrap_or(false)
}

async fn create_task(stream: &mut TcpStream, id: u64, subject: &str, owner: Option<&str>) -> String {
    let mut args = json!({ "subject": subject });
    if let Some(owner) = owner {
        args["owner"] = json!(owner);
    }
    let resp = call_tool(stream, id, "team_task_create", args).await;
    assert!(!is_error_response(&resp), "team_task_create failed: {resp}");
    let payload: Value = serde_json::from_str(&extract_text(&resp)).unwrap();
    payload["task"]["task_id"].as_str().unwrap().to_owned()
}

async fn update_task_status(stream: &mut TcpStream, id: u64, task_id: &str, status: &str) {
    let resp = call_tool(
        stream,
        id,
        "team_task_update",
        json!({ "task_id": task_id, "status": status }),
    )
    .await;
    assert!(!is_error_response(&resp), "team_task_update failed: {resp}");
}

async fn list_tasks_with_args(stream: &mut TcpStream, id: u64, args: Value) -> Vec<Value> {
    let resp = call_tool(stream, id, "team_task_list", args).await;
    assert!(!is_error_response(&resp), "team_task_list failed: {resp}");
    serde_json::from_str(&extract_text(&resp)).unwrap()
}

// ---------------------------------------------------------------------------
// Tests: Connection & Authentication (MC-1, MC-2, MC-3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mc1_correct_token_connects() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list"
    });
    send_request(&mut stream, &req).await;
    let resp = read_response(&mut stream).await;
    let tools = resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 14);
    let names: Vec<&str> = tools.iter().filter_map(|tool| tool["name"].as_str()).collect();
    assert!(!names.contains(&"team_list_models"));

    env.server.stop();
}

#[tokio::test]
async fn mc2_wrong_token_rejected() {
    let env = setup().await;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{}", env.server.port()))
        .await
        .unwrap();

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "auth_token": "wrong-token", "slot_id": "s1" }
    });
    send_request(&mut stream, &init_req).await;
    let resp = read_response(&mut stream).await;
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Authentication failed")
    );

    env.server.stop();
}

#[tokio::test]
async fn mc3_no_token_rejected() {
    let env = setup().await;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{}", env.server.port()))
        .await
        .unwrap();

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {}
    });
    send_request(&mut stream, &init_req).await;
    let resp = read_response(&mut stream).await;
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Authentication failed")
    );

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: tools/list (TTL-1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tools_list_returns_all_14_tools() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let names = list_tools(&mut stream, 10).await;
    assert_eq!(names.len(), 14);

    assert!(names.contains(&"team_read_messages".to_owned()));
    assert!(names.contains(&"team_send_message".to_owned()));
    assert!(names.contains(&"team_interrupt_agent".to_owned()));
    assert!(names.contains(&"team_spawn_agent".to_owned()));
    assert!(names.contains(&"team_task_create".to_owned()));
    assert!(names.contains(&"team_task_update".to_owned()));
    assert!(names.contains(&"team_task_list".to_owned()));
    assert!(names.contains(&"team_members".to_owned()));
    assert!(names.contains(&"team_rename_agent".to_owned()));
    assert!(names.contains(&"team_clear_agent_context".to_owned()));
    assert!(names.contains(&"team_retry_agent_handoff".to_owned()));
    assert!(names.contains(&"team_shutdown_agent".to_owned()));
    assert!(names.contains(&"team_list_assistants".to_owned()));
    assert!(names.contains(&"team_describe_assistant".to_owned()));
    assert!(!names.contains(&"team_list_models".to_owned()));

    env.server.stop();
}

#[tokio::test]
async fn mcp_tools_list_filters_lead_only_tools() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let names = list_tools(&mut stream, 10).await;

    let lead_only = [
        "team_clear_agent_context",
        "team_spawn_agent",
        "team_rename_agent",
        "team_shutdown_agent",
        "team_interrupt_agent",
        "team_retry_agent_handoff",
    ];
    for (request_id, tool) in (11..).zip(lead_only) {
        assert!(!names.iter().any(|name| name == tool));
        let response = call_tool(&mut stream, request_id, tool, json!({"slot_id": "worker-1"})).await;
        assert!(is_error_response(&response));
        let allowed = if matches!(tool, "team_spawn_agent" | "team_shutdown_agent") {
            "Lead"
        } else {
            "Lead or Deputy"
        };
        assert!(extract_text(&response).contains(&format!("Only {allowed} can use {tool}")));
    }
    assert!(names.contains(&"team_send_message".to_owned()));
    assert!(names.contains(&"team_task_create".to_owned()));
    assert!(names.contains(&"team_task_update".to_owned()));
    assert!(names.contains(&"team_task_list".to_owned()));
    assert!(names.contains(&"team_members".to_owned()));
    assert!(names.contains(&"team_list_assistants".to_owned()));
    assert!(names.contains(&"team_describe_assistant".to_owned()));
    assert!(!names.contains(&"team_list_models".to_owned()));

    env.server.stop();
}

#[tokio::test]
async fn deputy_mcp_tools_list_and_target_guards() {
    let mut agents = make_agents();
    agents[1].deputy = true;
    let mut ordinary = agents[1].clone();
    ordinary.deputy = false;
    ordinary.slot_id = "ordinary".into();
    ordinary.conversation_id = "ordinary-conversation".into();
    ordinary.name = "Ordinary".into();
    agents.push(ordinary);
    let env = setup_with_agents(None, agents).await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;
    let visible = list_tools(&mut stream, 2).await;
    assert_eq!(visible.len(), 12);
    assert!(
        !visible
            .iter()
            .any(|name| matches!(name.as_str(), "team_spawn_agent" | "team_shutdown_agent"))
    );
    for (id, (tool, args)) in [
        ("team_clear_agent_context", json!({"slot_id":"worker-1"})),
        ("team_retry_agent_handoff", json!({"slot_id":"worker-1"})),
        ("team_interrupt_agent", json!({"slot_id":"worker-1","message":"stop"})),
        ("team_rename_agent", json!({"slot_id":"worker-1","new_name":"New"})),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(visible.iter().any(|name| name == tool));
        let result = call_tool(&mut stream, id as u64 + 3, tool, args).await;
        assert!(is_error_response(&result));
        assert!(
            result.to_string().contains("TEAM_TOOL_SELF_TARGET_FORBIDDEN"),
            "{result}"
        );
    }
    let response = call_tool(
        &mut stream,
        8,
        "team_rename_agent",
        json!({"slot_id":"ordinary","new_name":"Renamed"}),
    )
    .await;
    assert!(!is_error_response(&response), "{response}");
    assert!(extract_text(&response).contains("Renamed"));
    let response = call_tool(&mut stream, 9, "team_members", json!({})).await;
    let members: Value = serde_json::from_str(&extract_text(&response)).unwrap();
    assert_eq!(members[0]["role"], "lead");
    assert_eq!(members[1]["deputy"], true);
    assert_eq!(members[2]["name"], "Renamed");
    assert!(members[2].get("deputy").is_none());
    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_send_message (TS-1, TS-2, TS-3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ts1_send_message_requires_live_team_run_service() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "worker-1", "message": "Hello worker"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Team service not available"));

    env.server.stop();
}

#[tokio::test]
async fn ts2_broadcast_message_requires_live_team_run_service() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "*", "message": "Attention all"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Team service not available"));

    env.server.stop();
}

#[tokio::test]
async fn ts3_send_message_to_nonexistent_agent() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "nonexistent", "message": "Hello?"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("expected slot_id or \"*\""), "unexpected error: {text}");

    env.server.stop();
}

#[tokio::test]
async fn team_send_message_rejects_display_name_target() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "Worker", "message": "Hello by name"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("expected slot_id or \"*\""), "unexpected error: {text}");

    env.server.stop();
}

#[tokio::test]
async fn team_send_message_shutdown_approved_intercepted() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "lead-1", "message": "shutdown_approved"}),
    )
    .await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let payload: Value = serde_json::from_str(&text).expect("interception payload is JSON");
    assert_eq!(payload["status"], "shutdown_approved_received");

    env.server.stop();
}

#[tokio::test]
async fn team_send_message_shutdown_rejected_intercepted() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "lead-1", "message": "shutdown_rejected: still finishing task"}),
    )
    .await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let payload: Value = serde_json::from_str(&text).expect("shutdown_rejected response must be JSON");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["action"], "shutdown_rejected");
    assert_eq!(payload["reason"], "still finishing task");

    env.server.stop();
}

#[tokio::test]
async fn team_send_message_regular_message_rejects_without_live_team_run_service() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "lead-1", "message": "just a normal update"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Team service not available"));
    assert!(!text.contains("shutdown_approved_received"));
    assert!(!text.contains("shutdown_rejected_received"));

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_read_messages argument contract on the real wire
// ---------------------------------------------------------------------------

/// The tool's schema must reach the wire, so an agent can discover the cursor.
#[tokio::test]
async fn read_messages_advertises_only_an_optional_cursor_over_the_wire() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let req = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
    send_request(&mut stream, &req).await;
    let resp = read_response(&mut stream).await;
    let tool = resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "team_read_messages")
        .expect("team_read_messages must be visible to a teammate")
        .clone();

    // NOTE: `tools/list` serializes `TeamToolDescriptor` verbatim, so the wire key is
    // `input_schema`. The `inputSchema` projection is only used for the prompt dump.
    let schema = &tool["input_schema"];
    assert_eq!(schema["additionalProperties"], json!(false));
    assert!(
        schema.get("required").is_none(),
        "a bare team_read_messages call must stay valid"
    );
    assert!(
        schema["properties"]["since_message_id"]["type"] == "string",
        "the paging cursor must be discoverable, got {schema}"
    );

    env.server.stop();
}

/// Argument validation happens before the service lookup, so it is observable
/// even in this standalone env (no live `TeamSessionService`, same as
/// `sp1_lead_spawn_requires_live_session_service`). The deeper peek → observe →
/// acknowledge path is covered by the `src/session.rs` lib tests that wire a
/// real session and coordinator.
#[tokio::test]
async fn read_messages_rejects_unknown_arguments_before_touching_the_service() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(&mut stream, 2, "team_read_messages", json!({"limit": 10})).await;
    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(
        text.starts_with("Invalid params:"),
        "an unknown argument must fail schema validation, got {text:?}"
    );
    assert!(
        !text.contains("Team service not available"),
        "validation must run before the service lookup, got {text:?}"
    );

    env.server.stop();
}

#[tokio::test]
async fn read_messages_accepts_a_bare_call_and_a_cursor() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    for (id, args) in [(2, json!({})), (3, json!({"since_message_id": "message-01"}))] {
        let resp = call_tool(&mut stream, id, "team_read_messages", args.clone()).await;
        let text = extract_text(&resp);
        assert!(
            text.contains("Team service not available"),
            "{args} must pass validation and reach the service lookup, got {text:?}"
        );
    }

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_spawn_agent (SP-1, SP-2, SP-3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sp1_lead_spawn_requires_live_session_service() {
    // W5-D29e: this standalone test env spins up TeamMcpServer with
    // `Weak::new()` (no live TeamSessionService), so a well-formed Lead
    // spawn now surfaces the service-unavailable error. Real session-level
    // spawn success is covered by `tests/e2e_smoke.rs` scenario 2 and by
    // lib unit tests in `src/session.rs` that wire a TeamSessionService.
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_spawn_agent",
        json!({"name": "Helper", "assistant_id": "word-creator"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(
        text.contains("Team service not available"),
        "expected service-unavailable error, got {text:?}"
    );

    env.server.stop();
}

#[tokio::test]
async fn sp2_legacy_backend_alias_rejected() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_spawn_agent",
        json!({"name": "X", "backend": "malicious"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(
        text.contains("backend is no longer accepted"),
        "unexpected error: {text}"
    );

    env.server.stop();
}

#[tokio::test]
async fn sp3_teammate_cannot_spawn() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_spawn_agent",
        json!({"name": "Helper", "backend": "claude"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Only Lead"));

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_task_create / team_task_list (TTC-1, TTC-2, TTL-1, TTL-2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ttc1_create_basic_task() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_task_create",
        json!({"subject": "Implement feature X"}),
    )
    .await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let payload: Value = serde_json::from_str(&text).expect("team_task_create must return JSON");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["task"]["subject"], "Implement feature X");
    assert!(payload["task"]["task_id"].as_str().is_some());

    env.server.stop();
}

#[tokio::test]
async fn ttc2_create_task_with_dependency() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    call_tool(&mut stream, 2, "team_task_create", json!({"subject": "Task A"})).await;

    let list_resp = call_tool(&mut stream, 3, "team_task_list", json!({})).await;
    let tasks: Vec<Value> = serde_json::from_str(&extract_text(&list_resp)).unwrap();
    let task_a_id = tasks[0]["id"].as_str().unwrap();

    let resp = call_tool(
        &mut stream,
        4,
        "team_task_create",
        json!({"subject": "Task B", "blocked_by": [task_a_id]}),
    )
    .await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let payload: Value = serde_json::from_str(&text).expect("team_task_create must return JSON");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["task"]["subject"], "Task B");

    let list_resp2 = call_tool(&mut stream, 5, "team_task_list", json!({})).await;
    let tasks2: Vec<Value> = serde_json::from_str(&extract_text(&list_resp2)).unwrap();
    assert_eq!(tasks2.len(), 2);

    let task_b = tasks2.iter().find(|t| t["subject"] == "Task B").unwrap();
    let blocked_by: Vec<String> = serde_json::from_value(task_b["blocked_by"].clone()).unwrap_or_default();
    assert!(blocked_by.contains(&task_a_id.to_string()));

    env.server.stop();
}

#[tokio::test]
async fn ttl2_task_list_empty() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(&mut stream, 2, "team_task_list", json!({})).await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let tasks: Vec<Value> = serde_json::from_str(&text).unwrap();
    assert!(tasks.is_empty());

    env.server.stop();
}

#[tokio::test]
async fn ttl1_task_list_after_create() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    call_tool(&mut stream, 2, "team_task_create", json!({"subject": "Task A"})).await;

    let resp = call_tool(&mut stream, 3, "team_task_list", json!({})).await;
    let text = extract_text(&resp);
    let tasks: Vec<Value> = serde_json::from_str(&text).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["subject"], "Task A");

    env.server.stop();
}

#[tokio::test]
async fn ttl3_task_list_empty_args_still_returns_full_board() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    let keep_id = create_task(&mut stream, 2, "Keep", Some("worker-1")).await;
    let deleted_id = create_task(&mut stream, 3, "Deleted", Some("worker-2")).await;
    update_task_status(&mut stream, 4, &deleted_id, "deleted").await;

    let tasks = list_tasks_with_args(&mut stream, 5, json!({})).await;
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().any(|task| task["id"] == keep_id));
    assert!(tasks.iter().any(|task| task["id"] == deleted_id));

    env.server.stop();
}

#[tokio::test]
async fn ttl4_task_list_filters_owner_status_include_deleted_and_limit() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    let worker_pending = create_task(&mut stream, 2, "Worker pending", Some("worker-1")).await;
    let lead_pending = create_task(&mut stream, 3, "Lead pending", Some("lead-1")).await;
    let worker_progress = create_task(&mut stream, 4, "Worker progress", Some("worker-1")).await;
    let deleted = create_task(&mut stream, 5, "Deleted", Some("worker-1")).await;
    update_task_status(&mut stream, 6, &worker_progress, "in_progress").await;
    update_task_status(&mut stream, 7, &deleted, "deleted").await;

    let owner_tasks = list_tasks_with_args(&mut stream, 8, json!({"owner": "worker-1"})).await;
    assert_eq!(owner_tasks.len(), 3);
    assert!(owner_tasks.iter().all(|task| task["owner"] == "worker-1"));

    let pending_tasks = list_tasks_with_args(&mut stream, 9, json!({"status": "pending"})).await;
    assert_eq!(pending_tasks.len(), 2);
    assert!(pending_tasks.iter().all(|task| task["status"] == "pending"));

    let active_tasks = list_tasks_with_args(&mut stream, 10, json!({"status": ["pending", "in_progress"]})).await;
    assert_eq!(active_tasks.len(), 3);
    assert!(active_tasks.iter().any(|task| task["id"] == worker_progress));
    assert!(!active_tasks.iter().any(|task| task["id"] == deleted));

    let no_deleted = list_tasks_with_args(&mut stream, 11, json!({"include_deleted": false})).await;
    assert_eq!(no_deleted.len(), 3);
    assert!(!no_deleted.iter().any(|task| task["id"] == deleted));

    let status_with_deleted_flag =
        list_tasks_with_args(&mut stream, 12, json!({"status": "pending", "include_deleted": true})).await;
    assert_eq!(status_with_deleted_flag.len(), 2);
    assert!(status_with_deleted_flag.iter().all(|task| task["status"] == "pending"));
    assert!(!status_with_deleted_flag.iter().any(|task| task["id"] == deleted));

    let limited = list_tasks_with_args(&mut stream, 13, json!({"owner": "worker-1", "limit": 1})).await;
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0]["id"], worker_pending);
    assert_ne!(limited[0]["id"], lead_pending);

    env.server.stop();
}

#[tokio::test]
async fn ttl5_task_list_clamps_large_limit_after_filtering() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    for index in 0..205 {
        create_task(&mut stream, 2 + index, &format!("Task {index}"), Some("worker-1")).await;
    }

    let tasks = list_tasks_with_args(&mut stream, 300, json!({"limit": 10000})).await;
    assert_eq!(tasks.len(), 200);
    assert_eq!(tasks[0]["subject"], "Task 0");
    assert_eq!(tasks[199]["subject"], "Task 199");

    env.server.stop();
}

#[tokio::test]
async fn ttl6_task_list_rejects_invalid_filter_arguments() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    for (id, args, expected) in [
        (2, json!({"slot_id": "worker-1"}), "Invalid params"),
        (3, json!({"status": "blocked"}), "Invalid params"),
        (4, json!({"status": []}), "Invalid params"),
        (5, json!({"limit": 0}), "Invalid params"),
        (6, json!({"brief": "true"}), "expected a boolean"),
    ] {
        let resp = call_tool(&mut stream, id, "team_task_list", args).await;
        assert!(is_error_response(&resp), "expected error response: {resp}");
        assert!(extract_text(&resp).contains(expected));
    }

    env.server.stop();
}

#[tokio::test]
async fn ttl7_task_list_includes_timestamps_and_omits_description_only_in_brief_mode() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    let rows = [
        ("task-a", Some("Task details"), 1_780_000_000_123, 1_780_000_015_456),
        ("task-b", None, 1_780_000_001_234, 1_780_000_020_567),
    ];
    for (id, description, created_at, updated_at) in rows {
        let row = TeamTaskRow {
            id: id.into(),
            team_id: "team-1".into(),
            subject: id.into(),
            description: description.map(str::to_owned),
            status: "pending".into(),
            owner: None,
            blocked_by: "[]".into(),
            blocks: "[]".into(),
            metadata: None,
            created_at,
            updated_at,
        };
        env._repo.create_task("user-1", &row).await.unwrap();
    }

    for (request_id, args, brief) in [
        (2, json!({}), false),
        (3, json!({"brief": true}), true),
        (4, json!({"brief": false}), false),
    ] {
        let tasks = list_tasks_with_args(&mut stream, request_id, args).await;
        assert_eq!(tasks.len(), rows.len());
        for (id, description, created_at, updated_at) in rows {
            let task = tasks.iter().find(|task| task["id"] == id).unwrap();
            assert_eq!(task["created_at"].as_i64(), Some(created_at));
            assert_eq!(task["updated_at"].as_i64(), Some(updated_at));
            let expected_description = (!brief).then(|| json!(description));
            assert_eq!(task.get("description"), expected_description.as_ref());
        }
    }

    env.server.stop();
}

#[tokio::test]
async fn tools_list_dumps_team_tool_schema_when_enabled() {
    let temp = tempfile::TempDir::new().unwrap();
    let dump_config = TeamPromptDumpConfig::enabled(temp.path());
    let env = setup_with_prompt_dump(Some(dump_config)).await;

    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    send_request(
        &mut stream,
        &json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "tools/list"
        }),
    )
    .await;
    let response = read_response(&mut stream).await;
    assert!(response["result"]["tools"].as_array().unwrap().len() > 1);

    let dumps: Vec<_> = std::fs::read_dir(temp.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(dumps.len(), 1);
    let dump: Value = serde_json::from_str(&std::fs::read_to_string(&dumps[0]).unwrap()).unwrap();
    assert_eq!(dump["kind"], "team-tools-list");
    assert_eq!(dump["scope"], "team-mcp-server-tools-only");
    assert_eq!(dump["not_final_agent_tools"], true);
    assert_eq!(dump["team_id"], "team-1");
    assert_eq!(dump["caller_slot_id"], "lead-1");
    assert_eq!(dump["caller_role"], "lead");
    assert!(dump["tools"].as_array().unwrap().iter().any(|tool| {
        tool["name"] == "team_spawn_agent" && tool["inputSchema"]["properties"]["assistant_id"].is_object()
    }));

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_task_update (TTU-1, TTU-2, TTU-3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ttu1_update_task_status() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    call_tool(&mut stream, 2, "team_task_create", json!({"subject": "Task A"})).await;

    let list_resp = call_tool(&mut stream, 3, "team_task_list", json!({})).await;
    let tasks: Vec<Value> = serde_json::from_str(&extract_text(&list_resp)).unwrap();
    let task_id = tasks[0]["id"].as_str().unwrap();

    let resp = call_tool(
        &mut stream,
        4,
        "team_task_update",
        json!({"task_id": task_id, "status": "completed"}),
    )
    .await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let payload: Value = serde_json::from_str(&text).expect("team_task_update must return JSON");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["task"]["task_id"], task_id);
    assert_eq!(payload["task"]["status"], "completed");

    let list_resp2 = call_tool(&mut stream, 5, "team_task_list", json!({})).await;
    let tasks2: Vec<Value> = serde_json::from_str(&extract_text(&list_resp2)).unwrap();
    assert_eq!(tasks2[0]["status"], "completed");

    env.server.stop();
}

#[tokio::test]
async fn ttu3_update_nonexistent_task() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_task_update",
        json!({"task_id": "nonexistent-id", "status": "completed"}),
    )
    .await;

    assert!(is_error_response(&resp));

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_members (TM-1)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tm1_list_all_members() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(&mut stream, 2, "team_members", json!({})).await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let members: Vec<Value> = serde_json::from_str(&text).unwrap();
    assert_eq!(members.len(), 2);

    assert_eq!(members[0]["name"], "Leader");
    assert_eq!(members[0]["role"], "lead");
    assert_eq!(members[0]["assistant_id"], "lead-assistant");
    assert_eq!(members[0]["model"], "claude");
    assert_eq!(members[0]["awaiting_context_reset"], false);
    assert_eq!(members[0]["compaction_count"], 0);
    assert_eq!(members[0]["context_warning"], "none");
    assert_eq!(members[0]["context_reset_epoch"], 0);
    assert!(members[0].get("conversation_id").is_none());
    assert_eq!(members[1]["name"], "Worker");
    assert_eq!(members[1]["role"], "teammate");
    assert_eq!(members[1]["assistant_id"], "worker-assistant");
    assert_eq!(members[1]["model"], "claude");
    assert_eq!(members[1]["awaiting_context_reset"], false);
    assert_eq!(members[1]["compaction_count"], 0);
    assert_eq!(members[1]["context_warning"], "none");
    assert_eq!(members[1]["context_reset_epoch"], 0);
    assert!(members[1].get("conversation_id").is_none());

    // Regression: cold-start agents (including the lead before its first
    // wake) must report an explicit `idle` status — never `null` — so MCP
    // clients do not misread a live teammate as offline.
    for m in &members {
        assert_eq!(
            m["status"].as_str(),
            Some("idle"),
            "team_members must report idle status for cold-start agents, got {:?}",
            m["status"]
        );
    }

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_rename_agent (TRA-1, TRA-2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tra1_rename_existing_agent() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_rename_agent",
        json!({"slot_id": "worker-1", "new_name": "Senior Worker"}),
    )
    .await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let payload: Value = serde_json::from_str(&text).expect("team_rename_agent must return JSON");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["action"], "agent_renamed");
    assert_eq!(payload["agent"]["slot_id"], "worker-1");
    assert_eq!(payload["agent"]["name"], "Senior Worker");

    env.server.stop();
}

#[tokio::test]
async fn team_rename_agent_rejects_display_name_target() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_rename_agent",
        json!({"slot_id": "Worker", "new_name": "Senior Worker"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("expected slot_id"), "unexpected error: {text}");

    env.server.stop();
}

#[tokio::test]
async fn tra2_rename_nonexistent_agent() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_rename_agent",
        json!({"slot_id": "nonexistent", "new_name": "X"}),
    )
    .await;

    assert!(is_error_response(&resp));

    env.server.stop();
}

#[tokio::test]
async fn mcp_non_lead_cannot_rename_agent() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_rename_agent",
        json!({"slot_id": "worker-1", "new_name": "Renamed"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Only Lead"));

    env.server.stop();
}

#[tokio::test]
async fn http_mcp_tools_list_filters_lead_only_tools() {
    let env = setup().await;

    let resp = http_rpc(
        &env,
        "worker-1",
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list"}),
    )
    .await;
    let names: Vec<String> = resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();

    assert!(!names.contains(&"team_spawn_agent".to_owned()));
    assert!(!names.contains(&"team_rename_agent".to_owned()));
    assert!(!names.contains(&"team_shutdown_agent".to_owned()));
    assert!(names.contains(&"team_send_message".to_owned()));

    env.server.stop();
}

#[tokio::test]
async fn http_mcp_non_lead_cannot_rename_agent() {
    let env = setup().await;

    let resp = http_rpc(
        &env,
        "worker-1",
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "team_rename_agent",
                "arguments": {
                    "slot_id": "worker-1",
                    "new_name": "Renamed"
                }
            }
        }),
    )
    .await;

    assert!(resp["result"]["isError"].as_bool().unwrap_or(false));
    let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("Only Lead"));

    env.server.stop();
}

#[tokio::test]
async fn http_mcp_rejects_missing_auth_token() {
    let env = setup().await;

    let resp = http_rpc_with_auth(
        env.server.http_port(),
        "worker-1",
        None,
        json!({"jsonrpc": "2.0", "id": 12, "method": "tools/list"}),
    )
    .await;

    assert_eq!(resp["error"]["code"].as_i64(), Some(-32600));
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Authentication failed")
    );

    env.server.stop();
}

#[tokio::test]
async fn http_mcp_rejects_invalid_auth_token() {
    let env = setup().await;

    let resp = http_rpc_with_auth(
        env.server.http_port(),
        "worker-1",
        Some("wrong-token"),
        json!({"jsonrpc": "2.0", "id": 13, "method": "tools/list"}),
    )
    .await;

    assert_eq!(resp["error"]["code"].as_i64(), Some(-32600));
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Authentication failed")
    );

    env.server.stop();
}

#[tokio::test]
async fn http_mcp_rejects_lead_slot_spoof_without_valid_auth() {
    let env = setup().await;

    let resp = http_rpc_with_auth(
        env.server.http_port(),
        "lead-1",
        Some("wrong-token"),
        json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "team_rename_agent",
                "arguments": {
                    "slot_id": "worker-1",
                    "new_name": "Spoofed"
                }
            }
        }),
    )
    .await;

    assert_eq!(resp["error"]["code"].as_i64(), Some(-32600));
    assert!(
        resp["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Authentication failed")
    );

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_shutdown_agent (TSA-1, TSA-4)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tsa1_lead_shutdown_request_requires_live_team_run_service() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_shutdown_agent",
        json!({"slot_id": "worker-1", "reason": "Task complete"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Team service not available"));

    env.server.stop();
}

#[tokio::test]
async fn tsa4_non_lead_cannot_shutdown() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(&mut stream, 2, "team_shutdown_agent", json!({"slot_id": "lead-1"})).await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Only Lead"));

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: team_interrupt_agent argument contract on the real wire
// ---------------------------------------------------------------------------

#[tokio::test]
async fn interrupt_agent_is_hidden_from_and_refused_to_a_teammate() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let names = list_tools(&mut stream, 2).await;
    assert!(
        !names.contains(&"team_interrupt_agent".to_owned()),
        "a lead-only tool must not be advertised to a teammate"
    );

    let resp = call_tool(
        &mut stream,
        3,
        "team_interrupt_agent",
        json!({"slot_id": "lead-1", "message": "stop"}),
    )
    .await;
    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(
        text.contains("Only Lead"),
        "a teammate calling it directly must be refused, got {text:?}"
    );

    env.server.stop();
}

/// Validation runs before the service lookup, so these are observable in this
/// standalone env (no live `TeamSessionService`, same as
/// `sp1_lead_spawn_requires_live_session_service`).
#[tokio::test]
async fn interrupt_agent_rejects_wildcard_empty_message_and_unknown_arguments() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let cases: &[(u64, Value, &str)] = &[
        (
            2,
            json!({"slot_id": "*", "message": "stop"}),
            "wildcard is not supported",
        ),
        (3, json!({"slot_id": "worker-1", "message": "   "}), "must not be empty"),
        (
            4,
            json!({"slot_id": "worker-1", "message": "stop", "queued_policy": "discard"}),
            "Invalid params:",
        ),
        (5, json!({"slot_id": "worker-1"}), "Invalid params:"),
    ];

    for (id, args, expected) in cases {
        let resp = call_tool(&mut stream, *id, "team_interrupt_agent", args.clone()).await;
        assert!(is_error_response(&resp), "{args} should be rejected");
        let text = extract_text(&resp);
        assert!(
            text.contains(expected),
            "{args} should mention {expected:?}, got {text:?}"
        );
    }

    env.server.stop();
}

#[tokio::test]
async fn interrupt_agent_rejects_an_unknown_target_before_touching_the_service() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_interrupt_agent",
        json!({"slot_id": "ghost-9", "message": "stop"}),
    )
    .await;
    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(
        text.contains("Invalid agent target"),
        "an unresolvable slot_id must be named, got {text:?}"
    );

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: Unknown method / non-initialize first request
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_method_returns_error() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;

    let req = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "unknown/method"
    });
    send_request(&mut stream, &req).await;
    let resp = read_response(&mut stream).await;
    assert!(resp["error"]["code"].as_i64().unwrap() == -32601);

    env.server.stop();
}

#[tokio::test]
async fn non_initialize_first_request_rejected() {
    let env = setup().await;
    let mut stream = TcpStream::connect(format!("127.0.0.1:{}", env.server.port()))
        .await
        .unwrap();

    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list"
    });
    send_request(&mut stream, &req).await;
    let resp = read_response(&mut stream).await;
    assert!(resp["error"]["message"].as_str().unwrap().contains("initialize"));

    env.server.stop();
}

// ---------------------------------------------------------------------------
// Tests: Server stop (SS-2)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ss2_stop_server_closes_listener() {
    let env = setup().await;
    let port = env.server.port();

    let _stream = connect_and_init(port, &env.token("lead-1"), "lead-1").await;
    env.server.stop();

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let result = TcpStream::connect(format!("127.0.0.1:{port}")).await;
    assert!(result.is_err());
}

// ---------------------------------------------------------------------------
// Tests: W5-D30b — shutdown_rejected detection in team_send_message
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tsr1_shutdown_rejected_notifies_lead_and_preserves_agent() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "lead-1", "message": "shutdown_rejected: still working"}),
    )
    .await;

    assert!(!is_error_response(&resp));
    let text = extract_text(&resp);
    let payload: Value = serde_json::from_str(&text).expect("shutdown_rejected response must be JSON");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["action"], "shutdown_rejected");
    assert_eq!(payload["reason"], "still working");

    // Leader mailbox contains the notification, worker did not receive a
    // literal copy of the sentinel.
    let state = env._repo.state.lock().unwrap();
    let lead_msgs: Vec<_> = state.messages.iter().filter(|m| m.to_agent_id == "lead-1").collect();
    assert_eq!(lead_msgs.len(), 1, "expected exactly one message to lead");
    assert_eq!(lead_msgs[0].from_agent_id, "worker-1");
    assert!(lead_msgs[0].content.contains("Worker"));
    assert!(lead_msgs[0].content.contains("declined shutdown"));
    assert!(lead_msgs[0].content.contains("still working"));

    let lead_self_msgs: Vec<_> = state
        .messages
        .iter()
        .filter(|m| m.to_agent_id == "lead-1" && m.content == "shutdown_rejected: still working")
        .collect();
    assert!(
        lead_self_msgs.is_empty(),
        "raw sentinel must not be delivered as a normal message"
    );
    drop(state);

    env.server.stop();
}

#[tokio::test]
async fn tsr2_shutdown_rejected_with_whitespace_reason() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "lead-1", "message": "  shutdown_rejected:   need more time  "}),
    )
    .await;

    assert!(!is_error_response(&resp));

    let state = env._repo.state.lock().unwrap();
    let lead_msgs: Vec<_> = state.messages.iter().filter(|m| m.to_agent_id == "lead-1").collect();
    assert_eq!(lead_msgs.len(), 1);
    // Reason is trimmed before inclusion in the notification.
    assert!(lead_msgs[0].content.contains("need more time"));
    assert!(!lead_msgs[0].content.contains("  need more time  "));
    drop(state);

    env.server.stop();
}

#[tokio::test]
async fn tsr3_send_message_without_sentinel_rejects_without_live_team_run_service() {
    let env = setup().await;
    let mut stream = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    let resp = call_tool(
        &mut stream,
        2,
        "team_send_message",
        json!({"to": "lead-1", "message": "regular update"}),
    )
    .await;

    assert!(is_error_response(&resp));
    let text = extract_text(&resp);
    assert!(text.contains("Team service not available"));

    // The literal message must not land in the lead mailbox.
    let state = env._repo.state.lock().unwrap();
    assert!(
        state.messages.iter().all(|m| m.content != "regular update"),
        "rejected message should not be delivered: {:?}",
        state.messages
    );
    drop(state);

    env.server.stop();
}

#[tokio::test]
async fn revoked_and_spoofed_seats_fail_on_both_transports() {
    use std::time::Duration;
    use tokio::io::AsyncReadExt as _;

    let env = setup().await;
    let worker_token = env.token("worker-1");
    let mut spoof = TcpStream::connect(("127.0.0.1", env.server.port())).await.unwrap();
    send_request(
        &mut spoof,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "auth_token": worker_token, "slotId": "lead-1" }
        }),
    )
    .await;
    assert_eq!(read_response(&mut spoof).await["error"]["code"], -32600);
    let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
    assert_eq!(
        http_rpc_with_auth(env.server.http_port(), "lead-1", Some(&worker_token), list.clone()).await["error"]["code"],
        -32600
    );

    let mut worker = connect_and_init(env.server.port(), &worker_token, "worker-1").await;
    let mut lead = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    env.seats.revoke("worker-1");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), worker.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert_eq!(
        http_rpc_with_auth(env.server.http_port(), "worker-1", Some(&worker_token), list).await["error"]["code"],
        -32600
    );
    assert!(list_tools(&mut lead, 2).await.contains(&"team_shutdown_agent".into()));
    env.server.stop();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), lead.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
}

// ---------------------------------------------------------------------------
// Tests: Module Completion Lock & Full Intercept Matrix (Ticket 03)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn module_completion_lock_auto_locks_and_enforces_full_mcp_intercept_matrix() {
    let env = setup().await;
    let mut lead = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    let mut worker = connect_and_init(env.server.port(), &env.token("worker-1"), "worker-1").await;

    // 1. Lead completing its own task never locks Lead.
    let lead_task = create_task(&mut lead, 10, "Lead planning", Some("lead-1")).await;
    update_task_status(&mut lead, 11, &lead_task, "completed").await;
    let members_resp = call_tool(&mut lead, 12, "team_members", json!({})).await;
    let members: Vec<Value> = serde_json::from_str(&extract_text(&members_resp)).unwrap();
    assert_eq!(members[0]["awaiting_context_reset"], false);

    // 2. Worker with two in_progress tasks: completing one does NOT lock yet.
    let t1 = create_task(&mut lead, 20, "Module A part 1", Some("worker-1")).await;
    let t2 = create_task(&mut lead, 21, "Module A part 2", Some("worker-1")).await;
    update_task_status(&mut lead, 22, &t1, "in_progress").await;
    update_task_status(&mut lead, 23, &t2, "in_progress").await;

    // Pre-schedule downstream task T3 blocked_by T2 (allowed).
    let t3_resp = call_tool(
        &mut lead,
        24,
        "team_task_create",
        json!({ "subject": "Module B", "owner": "worker-1", "blocked_by": [t2] }),
    )
    .await;
    assert!(!is_error_response(&t3_resp));
    let t3: Value = serde_json::from_str(&extract_text(&t3_resp)).unwrap();
    let t3_id = t3["task"]["task_id"].as_str().unwrap().to_owned();

    // Completing t1 while t2 is still in_progress must NOT lock worker-1.
    update_task_status(&mut worker, 25, &t1, "completed").await;
    let members: Vec<Value> = serde_json::from_str(&extract_text(
        &call_tool(&mut lead, 26, "team_members", json!({})).await,
    ))
    .unwrap();
    let w = members.iter().find(|m| m["slot_id"] == "worker-1").unwrap();
    assert_eq!(w["awaiting_context_reset"], false);

    // 3. Completing the last in_progress task (t2) locks worker-1 BEFORE processing downstream t3 unblock.
    update_task_status(&mut worker, 27, &t2, "completed").await;
    let members: Vec<Value> = serde_json::from_str(&extract_text(
        &call_tool(&mut lead, 28, "team_members", json!({})).await,
    ))
    .unwrap();
    let w = members.iter().find(|m| m["slot_id"] == "worker-1").unwrap();
    assert_eq!(w["awaiting_context_reset"], true);
    assert_eq!(w["completed_module_task_id"], t2);
    assert_eq!(w["completed_module_subject"], "Module A part 2");
    assert_eq!(w["context_reset_epoch"], 0);

    // Verify downstream unblock notified Lead (NOT worker-1) and did not write to worker-1's mailbox.
    {
        let state = env._repo.state.lock().unwrap();
        assert!(
            state.messages.iter().all(|m| m.to_agent_id != "worker-1"),
            "locked worker-1 must not receive downstream unblock mailbox wake: {:?}",
            state.messages
        );
        assert!(
            state.messages.iter().any(|m| m.to_agent_id == "lead-1"
                && m.content.contains("【模块结单锁】")
                && m.content.contains(&t3_id)),
            "lead-1 must receive deferred wake system notice for {t3_id}: {:?}",
            state.messages
        );
    }

    // 4. Intercept matrix when worker-1 is locked:
    let tasks_before = list_tasks_with_args(&mut lead, 29, json!({})).await.len();

    // 4a. Unblocked team_task_create without [fix] is rejected BEFORE DB write.
    let bad_create = call_tool(
        &mut lead,
        30,
        "team_task_create",
        json!({ "subject": "New Module C", "owner": "worker-1" }),
    )
    .await;
    assert!(is_error_response(&bad_create));
    let create_err = extract_text(&bad_create);
    assert!(create_err.contains("【模块结单锁】"));
    assert!(create_err.contains("worker-1"));
    assert!(create_err.contains("team_clear_agent_context"));
    assert!(create_err.contains("[fix]"));
    assert_eq!(
        list_tasks_with_args(&mut lead, 31, json!({})).await.len(),
        tasks_before,
        "rejected task_create must not persist a task row"
    );

    // 4b. Pre-scheduled blocked team_task_create IS allowed even while locked.
    let blocked_create = call_tool(
        &mut lead,
        32,
        "team_task_create",
        json!({ "subject": "Future Module D", "owner": "worker-1", "blocked_by": [t3_id] }),
    )
    .await;
    assert!(!is_error_response(&blocked_create));

    // 4c. [fix] team_task_create passes once and does NOT clear the lock.
    let fix_create = call_tool(
        &mut lead,
        33,
        "team_task_create",
        json!({ "subject": "[fix] small typo", "owner": "worker-1" }),
    )
    .await;
    assert!(!is_error_response(&fix_create));
    let members: Vec<Value> = serde_json::from_str(&extract_text(
        &call_tool(&mut lead, 34, "team_members", json!({})).await,
    ))
    .unwrap();
    assert_eq!(
        members.iter().find(|m| m["slot_id"] == "worker-1").unwrap()["awaiting_context_reset"],
        true,
        "[fix] pass must never unlock awaiting_context_reset"
    );

    // 4d. Next non-[fix] task_create is still rejected.
    let still_blocked = call_tool(
        &mut lead,
        35,
        "team_task_create",
        json!({ "subject": "Another Module", "owner": "worker-1" }),
    )
    .await;
    assert!(is_error_response(&still_blocked));

    // 4e. Reassigning another task to locked worker-1 or pushing another pending task to in_progress is rejected.
    let unassigned = create_task(&mut lead, 36, "Unassigned task", None).await;
    let bad_reassign = call_tool(
        &mut lead,
        37,
        "team_task_update",
        json!({ "task_id": unassigned, "owner": "worker-1" }),
    )
    .await;
    assert!(is_error_response(&bad_reassign));
    assert!(extract_text(&bad_reassign).contains("【模块结单锁】"));

    let bad_push = call_tool(
        &mut lead,
        38,
        "team_task_update",
        json!({ "task_id": t3_id, "status": "in_progress" }),
    )
    .await;
    assert!(is_error_response(&bad_push));
    assert!(extract_text(&bad_push).contains("【模块结单锁】"));

    // 4f. Worker editing own task description or deleting own task is allowed.
    let self_edit = call_tool(
        &mut worker,
        39,
        "team_task_update",
        json!({ "task_id": t2, "description": "Final notes attached" }),
    )
    .await;
    assert!(!is_error_response(&self_edit));

    // 4g. team_send_message single, broadcast, and team_interrupt_agent without [fix] are rejected.
    let bad_dm = call_tool(
        &mut lead,
        40,
        "team_send_message",
        json!({ "to": "worker-1", "message": "Start Module B" }),
    )
    .await;
    assert!(is_error_response(&bad_dm));
    assert!(extract_text(&bad_dm).contains("【模块结单锁】"));

    let bad_broadcast = call_tool(
        &mut lead,
        41,
        "team_send_message",
        json!({ "to": "*", "message": "Everyone start next phase" }),
    )
    .await;
    assert!(is_error_response(&bad_broadcast));
    let bc_err = extract_text(&bad_broadcast);
    assert!(bc_err.contains("【模块结单锁】"));
    assert!(bc_err.contains("worker-1"));

    let bad_interrupt = call_tool(
        &mut lead,
        42,
        "team_interrupt_agent",
        json!({ "slot_id": "worker-1", "message": "Pivot now" }),
    )
    .await;
    assert!(is_error_response(&bad_interrupt));
    assert!(extract_text(&bad_interrupt).contains("【模块结单锁】"));

    // 4h. Worker reporting to Lead is exempt (reaches service-unavailable in standalone MCP, NOT lock error).
    let report_to_lead = call_tool(
        &mut worker,
        43,
        "team_send_message",
        json!({ "to": "lead-1", "message": "Module A finished" }),
    )
    .await;
    assert!(!extract_text(&report_to_lead).contains("【模块结单锁】"));

    // 4i. [fix] prefix on send_message & interrupt_agent bypasses the lock gate (reaches service-unavailable in standalone MCP).
    let fix_dm = call_tool(
        &mut lead,
        44,
        "team_send_message",
        json!({ "to": "worker-1", "message": "@worker-1 [FIX]：补一条单测" }),
    )
    .await;
    assert!(!extract_text(&fix_dm).contains("【模块结单锁】"));
    let fix_interrupt = call_tool(
        &mut lead,
        45,
        "team_interrupt_agent",
        json!({ "slot_id": "worker-1", "message": "[fix] quick adjustment" }),
    )
    .await;
    assert!(!extract_text(&fix_interrupt).contains("【模块结单锁】"));

    // 5. Lead reopening completed module task t2 -> in_progress auto-unlocks without bumping epoch.
    let reopen = call_tool(
        &mut lead,
        46,
        "team_task_update",
        json!({ "task_id": t2, "status": "in_progress" }),
    )
    .await;
    assert!(!is_error_response(&reopen));
    let members: Vec<Value> = serde_json::from_str(&extract_text(
        &call_tool(&mut lead, 47, "team_members", json!({})).await,
    ))
    .unwrap();
    let w = members.iter().find(|m| m["slot_id"] == "worker-1").unwrap();
    assert_eq!(w["awaiting_context_reset"], false);
    assert!(w["completed_module_task_id"].is_null());
    assert_eq!(w["context_reset_epoch"], 0);

    env.server.stop();
}

#[tokio::test]
async fn tcp_cancellation_stops_blocked_write_without_an_extra_reply() {
    let env = setup().await;
    let seat = env.registry.current("user-1", "conv-lead").unwrap();
    let lock = env.seats.begin_commit(&seat).await.unwrap();
    let mut stream = connect_and_init(env.server.port(), &env.token("lead-1"), "lead-1").await;
    send_request(
        &mut stream,
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"team_task_create","arguments":{"subject":"cancel me"}}}),
    )
    .await;
    send_request(
        &mut stream,
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}),
    )
    .await;
    send_request(&mut stream, &json!({"jsonrpc":"2.0","id":3,"method":"tools/list"})).await;
    let reply = tokio::time::timeout(std::time::Duration::from_secs(3), read_response(&mut stream))
        .await
        .unwrap();
    assert_eq!(reply["id"], 3);
    drop(lock);
    let reply = call_tool(&mut stream, 4, "team_task_create", json!({"subject":"keep me"})).await;
    assert!(!is_error_response(&reply));
    assert_eq!(env._repo.state.lock().unwrap().tasks.len(), 1);
}

async fn post_http(port: u16, slot_id: &str, token: Option<&str>, payload: Value) -> TcpStream {
    use tokio::io::AsyncWriteExt;

    let body = serde_json::to_string(&payload).unwrap();
    let auth_header = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{auth_header}x-slot-id: {slot_id}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();

    stream
}

async fn read_http_response(mut stream: TcpStream) -> String {
    use tokio::io::AsyncReadExt;
    let mut response = String::new();
    tokio::time::timeout(std::time::Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[tokio::test]
async fn http_notifications_return_empty_204_without_content_headers() {
    let env = setup().await;
    let token = env.token("lead-1");
    for method in [
        "notifications/initialized",
        "notifications/cancelled",
        "notifications/progress",
    ] {
        let payload = json!({"jsonrpc":"2.0","method":method,"params":{"requestId":2}});
        let stream = post_http(env.server.http_port(), "lead-1", Some(&token), payload).await;
        let response = read_http_response(stream).await;
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(headers.starts_with("HTTP/1.1 204 No Content"), "{method}: {headers}");
        assert!(
            !headers.to_ascii_lowercase().contains("content-"),
            "{method}: {headers}"
        );
        assert!(body.is_empty());
    }
}

#[tokio::test]
async fn http_cancellation_is_scoped_to_the_authenticated_seat_and_string_id() {
    use std::time::Duration;
    let env = setup().await;
    let port = env.server.http_port();
    let lead = env.token("lead-1");
    let worker = env.token("worker-1");
    let seat = env.registry.current("user-1", "conv-lead").unwrap();
    let lock = env.seats.begin_commit(&seat).await.unwrap();
    let call = json!({"jsonrpc":"2.0","id":"same","method":"tools/call",
        "params":{"name":"team_task_create","arguments":{"subject":"cancel me"}}});
    let peer = post_http(port, "lead-1", Some(&lead), call).await;
    let response = read_http_response(peer);
    tokio::pin!(response);
    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"same"}});
    let wrong = post_http(port, "worker-1", Some(&worker), cancel.clone()).await;
    assert!(read_http_response(wrong).await.starts_with("HTTP/1.1 204"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .is_err()
    );
    let right = post_http(port, "lead-1", Some(&lead), cancel).await;
    for reply in [read_http_response(right).await, response.await] {
        assert!(reply.starts_with("HTTP/1.1 204"));
        assert!(reply.ends_with("\r\n\r\n"));
    }
    drop(lock);
    let next = json!({"jsonrpc":"2.0","id":"same","method":"tools/call",
        "params":{"name":"team_task_create","arguments":{"subject":"keep me"}}});
    let reply = http_rpc_with_auth(port, "lead-1", Some(&lead), next).await;
    assert_eq!(reply["id"], "same");
    assert!(!is_error_response(&reply));
    assert_eq!(env._repo.state.lock().unwrap().tasks.len(), 1);
}
