mod common;

use std::sync::Arc;

use aionui_ai_agent::team_seat::{TeamSeatGeneration, TeamSeatRegistry};
use aionui_api_types::{TeamMcpStdioConfig, WebSocketMessage};
use aionui_realtime::EventBroadcaster;
use aionui_team::mcp::protocol::{read_frame, write_frame};
use aionui_team::{Mailbox, TaskBoard, TeamAgent, TeamMcpServer, TeammateManager, TeammateRole};
use common::MockTeamRepo;
use serde_json::{Value, json};
use tokio::net::TcpStream;

struct NullBroadcaster;

impl EventBroadcaster for NullBroadcaster {
    fn broadcast(&self, _event: WebSocketMessage<Value>) {}
}

async fn send_request(stream: &mut TcpStream, request: &Value) {
    let data = serde_json::to_vec(request).unwrap();
    write_frame(stream, &data).await.unwrap();
}

async fn read_response(stream: &mut TcpStream) -> Value {
    let frame = read_frame(stream).await.unwrap();
    serde_json::from_slice(&frame).unwrap()
}

async fn call_tool(stream: &mut TcpStream, id: u64, tool: &str, args: Value) -> Value {
    send_request(
        stream,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        }),
    )
    .await;
    read_response(stream).await
}

/// Runs in its own integration-test process so mutating
/// `AIONUI_DISABLE_MODULE_COMPLETION_LOCK` cannot race with other tests.
#[tokio::test]
async fn env_disable_module_completion_lock_skips_interception_while_preserving_state() {
    // SAFETY: This integration test file contains a single test running in its
    // own OS process, so setting the process environment variable is race-free.
    unsafe {
        std::env::set_var("AIONUI_DISABLE_MODULE_COMPLETION_LOCK", "1");
    }

    let repo = Arc::new(MockTeamRepo::new());
    let mailbox = Arc::new(Mailbox::new(repo.clone()));
    let task_board = Arc::new(TaskBoard::new(repo.clone()));
    let broadcaster: Arc<dyn EventBroadcaster> = Arc::new(NullBroadcaster);
    let agents = vec![
        TeamAgent {
            slot_id: "lead-1".into(),
            name: "Leader".into(),
            role: TeammateRole::Lead,
            deputy: false,
            conversation_id: "conv-lead".into(),
            backend: "acp".into(),
            model: "claude".into(),
            assistant_id: None,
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
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        },
    ];
    let scheduler = Arc::new(TeammateManager::new(
        "team-env".into(),
        "user-1".into(),
        &agents,
        mailbox,
        task_board,
        broadcaster.clone(),
    ));
    let registry = Arc::new(TeamSeatRegistry::default());
    let seats = Arc::new(TeamSeatGeneration::new(
        registry.clone(),
        "team-env".into(),
        "user-1".into(),
        "gen-1".into(),
    ));
    for agent in &agents {
        seats.rotate(&agent.slot_id, &agent.conversation_id, true).unwrap();
    }
    let server = TeamMcpServer::start(seats, scheduler, "team-env".into(), broadcaster, std::sync::Weak::new())
        .await
        .unwrap();

    let lead_id = registry.current("user-1", "conv-lead").unwrap();
    let token = registry
        .runtime_mcp_config(
            &lead_id,
            &TeamMcpStdioConfig {
                team_id: "team-env".into(),
                port: server.port(),
                token: String::new(),
                slot_id: "lead-1".into(),
                binary_path: "aioncore".into(),
            },
            false,
        )
        .unwrap()
        .token;

    let mut lead = TcpStream::connect(format!("127.0.0.1:{}", server.port()))
        .await
        .unwrap();
    send_request(
        &mut lead,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "auth_token": token,
                "slot_id": "lead-1",
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }
        }),
    )
    .await;
    let _ = read_response(&mut lead).await;

    // Complete worker-1's task: lock status field is still set and readable...
    let create_resp = call_tool(
        &mut lead,
        2,
        "team_task_create",
        json!({ "subject": "Module 1", "owner": "worker-1" }),
    )
    .await;
    assert!(!create_resp["result"]["isError"].as_bool().unwrap_or(false));
    let task_id = serde_json::from_str::<Value>(create_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
        ["task"]["task_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let done_resp = call_tool(
        &mut lead,
        3,
        "team_task_update",
        json!({ "task_id": task_id, "status": "completed" }),
    )
    .await;
    assert!(!done_resp["result"]["isError"].as_bool().unwrap_or(false));

    let members_resp = call_tool(&mut lead, 4, "team_members", json!({})).await;
    let members: Vec<Value> =
        serde_json::from_str(members_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let worker = members.iter().find(|m| m["slot_id"] == "worker-1").unwrap();
    assert_eq!(worker["awaiting_context_reset"], true);

    // ...but interception is skipped when AIONUI_DISABLE_MODULE_COMPLETION_LOCK=1.
    let next_create = call_tool(
        &mut lead,
        5,
        "team_task_create",
        json!({ "subject": "Module 2 without fix", "owner": "worker-1" }),
    )
    .await;
    assert!(
        !next_create["result"]["isError"].as_bool().unwrap_or(false),
        "emergency disable env var must bypass task_create interception: {next_create}"
    );

    let dm_resp = call_tool(
        &mut lead,
        6,
        "team_send_message",
        json!({ "to": "worker-1", "message": "Normal message without fix" }),
    )
    .await;
    let dm_text = dm_resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        !dm_text.contains("【模块结单锁】"),
        "emergency disable env var must bypass send_message interception, got: {dm_text}"
    );

    server.stop();
}
