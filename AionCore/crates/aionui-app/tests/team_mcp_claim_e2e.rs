use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use aionui_ai_agent::team_seat::{TeamSeatGeneration, TeamSeatRegistry};
use aionui_api_types::TeamMcpStdioConfig;
use aionui_common::{CommandSpec, EnvVar};
use aionui_process::{ManagedProcess, ProcessError, Spawner};
use aionui_session::{
    BackendConnection, ClaudeConnection, DynamicMcpServer, McpServerSpec, McpTransport, SessionConfig, SessionInit,
    SessionSpec,
};
use aionui_team::{Mailbox, TaskBoard, TeamAgent, TeamMcpServer, TeammateManager, TeammateRole};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::ChildStdout;

const CORE: &str = env!("CARGO_BIN_EXE_aioncore");
const START_FAILURE: &str = "MCP_STDIO_SERVE_FAILED subcommand=mcp-team-stdio: failed to start MCP stdio server";
const FRAME_SENTINEL: &str = "k2-synthetic-frame-sentinel";
const BEARER_SENTINEL: &str = "k2-synthetic-bearer-sentinel";

fn initialize_request() -> Value {
    json!({"jsonrpc": "2.0", "method": "initialize", "id": 1, "params": {
        "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"},
    }})
}

async fn read_stdio_response(output: &mut Lines<BufReader<ChildStdout>>, secrets: &[&str]) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(5), output.next_line())
        .await
        .expect("timed out waiting for MCP stdio response")
        .unwrap()
        .expect("stdout EOF before MCP stdio response");
    assert!(secrets.iter().all(|&secret| !line.contains(secret)));
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["jsonrpc"], "2.0");
    response
}

async fn failed_stdio_start(frame: Option<Value>, close_stdout: bool) -> Output {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut command = aionui_runtime::Builder::clean_cli(CORE);
    command
        .arg("mcp-team-stdio")
        .env(
            TeamMcpStdioConfig::ENV_PORT,
            listener.local_addr().unwrap().port().to_string(),
        )
        .env(TeamMcpStdioConfig::ENV_SLOT_ID, "k2-fixture")
        .env(TeamMcpStdioConfig::ENV_TOKEN, BEARER_SENTINEL)
        .env_remove(TeamMcpStdioConfig::ENV_CLAIM_TICKET)
        .stdin(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take();
    if close_stdout {
        drop(child.stdout.take().unwrap());
    }
    if let Some(frame) = frame {
        let input = input.as_mut().unwrap();
        input.write_all(format!("{frame}\n").as_bytes()).await.unwrap();
        input.flush().await.unwrap();
    } else {
        drop(input.take());
    }

    // For framed cases keep stdin open until the child exits on its own.
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("MCP stdio child must exit")
        .unwrap();
    drop(input);
    output
}

fn assert_startup_failure(output: Output, category: &str) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert!(!stderr.contains(FRAME_SENTINEL));
    assert!(!stderr.contains(BEARER_SENTINEL));
    let diagnostic = format!("MCP_STDIO_DIAGNOSTIC stage=initialize category={category}");
    assert_eq!(stderr.lines().collect::<Vec<_>>(), [START_FAILURE, diagnostic.as_str()]);
}

#[tokio::test]
async fn stdio_initialization_rejects_a_non_initialize_first_request() {
    let frame = json!({"jsonrpc": "2.0", "method": "tools/list", "id": FRAME_SENTINEL});
    assert_startup_failure(
        failed_stdio_start(Some(frame), false).await,
        "expected_initialize_request",
    );
}

#[tokio::test]
async fn stdio_initialization_reports_stdin_closed_before_the_first_frame() {
    assert_startup_failure(failed_stdio_start(None, false).await, "initialize_read_closed");
}

#[tokio::test]
async fn stdio_initialization_reports_a_closed_stdout_reader() {
    assert_startup_failure(
        failed_stdio_start(Some(initialize_request()), true).await,
        "initialize_response_write_failed",
    );
}

struct ClaudeSpawn {
    command: CommandSpec,
    extra_env: Vec<(String, String)>,
    config: String,
}

#[derive(Default)]
struct CaptureClaudeSpawn(std::sync::Mutex<Option<ClaudeSpawn>>);

#[async_trait::async_trait]
impl Spawner for CaptureClaudeSpawn {
    async fn spawn(
        &self,
        command: CommandSpec,
        extra_env: &[(String, String)],
        _owner: &str,
    ) -> Result<Arc<ManagedProcess>, ProcessError> {
        let path = command.args.windows(2).find(|pair| pair[0] == "--mcp-config").unwrap();
        let config = std::fs::read_to_string(&path[1]).unwrap();
        *self.0.lock().unwrap() = Some(ClaudeSpawn {
            command,
            extra_env: extra_env.to_vec(),
            config,
        });
        Err(ProcessError::internal(
            "capture Claude startup without launching the CLI",
        ))
    }
}

#[tokio::test]
async fn real_stdio_helper_redeems_its_private_ticket_once() {
    exercise_stdio_claim(false).await;
}

#[tokio::test]
async fn stdio_discover_falls_back_on_the_same_pipe_and_lists_team_tools() {
    exercise_stdio_claim(true).await;
}

async fn exercise_stdio_claim(probe_discover: bool) {
    let db = aionui_db::init_database_memory().await.unwrap();
    let repo = Arc::new(aionui_db::SqliteTeamRepository::new(db.pool().clone()));
    let broadcaster = Arc::new(aionui_realtime::BroadcastEventBus::new(4));
    let agents: Vec<_> = [("lead", TeammateRole::Lead), ("worker", TeammateRole::Teammate)]
        .into_iter()
        .map(|(slot, role)| TeamAgent {
            slot_id: slot.into(),
            conversation_id: format!("conv-{slot}"),
            name: slot.into(),
            backend: "claude".into(),
            model: "default".into(),
            role,
            deputy: false,
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        })
        .collect();
    let sched = Arc::new(TeammateManager::new(
        "claim-team".into(),
        "claim-user".into(),
        &agents,
        Arc::new(Mailbox::new(repo.clone())),
        Arc::new(TaskBoard::new(repo)),
        broadcaster.clone(),
    ));
    let registry = Arc::new(TeamSeatRegistry::default());
    let seats = Arc::new(TeamSeatGeneration::new(
        registry.clone(),
        "claim-team".into(),
        "claim-user".into(),
        "claim-generation".into(),
    ));
    let server = TeamMcpServer::start(
        seats.clone(),
        sched,
        "claim-team".into(),
        broadcaster,
        std::sync::Weak::new(),
    )
    .await
    .unwrap();
    let lead = seats.rotate("lead", "conv-lead", true).unwrap();
    let worker = seats.rotate("worker", "conv-worker", true).unwrap();
    let config = TeamMcpStdioConfig {
        team_id: "claim-team".into(),
        port: server.port(),
        slot_id: "lead".into(),
        binary_path: CORE.into(),
        token: String::new(),
    };
    let bearer = registry.runtime_mcp_config(&lead, &config, false).unwrap();
    let worker_config = TeamMcpStdioConfig {
        slot_id: "worker".into(),
        ..config.clone()
    };
    let worker_bearer = registry.runtime_mcp_config(&worker, &worker_config, false).unwrap();
    assert!(bearer.token != worker_bearer.token);
    let ticket = registry.runtime_mcp_config(&lead, &config, true).unwrap();

    let team_spec = McpServerSpec {
        name: "aionui-team".into(),
        transport: McpTransport::Stdio {
            command: CORE.into(),
            args: vec!["mcp-team-stdio".into()],
            env: vec![
                (TeamMcpStdioConfig::ENV_PORT.into(), server.port().to_string()),
                (TeamMcpStdioConfig::ENV_SLOT_ID.into(), lead.slot_id.clone()),
                (TeamMcpStdioConfig::ENV_CLAIM_TICKET.into(), ticket.token.clone()),
                (TeamMcpStdioConfig::ENV_TOKEN.into(), bearer.token.clone()),
            ],
        },
    };
    let capture = Arc::new(CaptureClaudeSpawn::default());
    let result = ClaudeConnection::new(capture.clone())
        .open_session(
            SessionSpec::Fresh {
                session_id: lead.conversation_id.clone(),
            },
            SessionConfig {
                cli_program: Some(CORE.into()),
                spawn_env: vec![EnvVar {
                    name: "FIXTURE_PARENT_ENV".into(),
                    value: "present".into(),
                }],
                dynamic_mcp_server: Some(DynamicMcpServer::new(move || Some(team_spec.clone()))),
                init: SessionInit {
                    mcp_servers: vec![McpServerSpec {
                        name: "user-mcp".into(),
                        transport: McpTransport::Stdio {
                            command: CORE.into(),
                            args: vec!["--help".into()],
                            env: vec![("FIXTURE_SIBLING_ENV".into(), "present".into())],
                        },
                    }],
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await;
    assert!(result.is_err());
    let ClaudeSpawn {
        command,
        extra_env,
        config: private_config,
    } = capture.0.lock().unwrap().take().unwrap();
    let pos = command.args.iter().position(|arg| arg == "--mcp-config").unwrap();
    assert!(std::path::Path::new(&command.args[pos + 1]).is_absolute());
    assert!(!std::path::Path::new(&command.args[pos + 1]).exists());
    assert_eq!(command.args[pos + 2], "--strict-mcp-config");
    let isolated = |value: &str| !value.contains(&bearer.token) && !value.contains(&ticket.token);
    assert!(command.args.iter().all(|arg| isolated(arg) && !arg.contains("\"env\"")));
    assert!(command.env.iter().all(|entry| {
        entry.name != TeamMcpStdioConfig::ENV_TOKEN
            && entry.name != TeamMcpStdioConfig::ENV_CLAIM_TICKET
            && isolated(&entry.value)
    }));
    assert!(extra_env.iter().all(|(key, value)| {
        key != TeamMcpStdioConfig::ENV_TOKEN && key != TeamMcpStdioConfig::ENV_CLAIM_TICKET && isolated(value)
    }));
    assert!(
        command
            .env
            .iter()
            .any(|entry| entry.name == "FIXTURE_PARENT_ENV" && entry.value == "present")
            || extra_env
                .iter()
                .any(|(key, value)| key == "FIXTURE_PARENT_ENV" && value == "present")
    );
    assert!(!private_config.contains(&bearer.token));
    let private_config: Value = serde_json::from_str(&private_config).unwrap();
    let servers = &private_config["mcpServers"];
    assert_eq!(servers["user-mcp"]["env"]["FIXTURE_SIBLING_ENV"], "present");
    assert!(isolated(&servers["user-mcp"].to_string()));
    let target = &servers["aionui-team"];
    assert!(target["env"][TeamMcpStdioConfig::ENV_CLAIM_TICKET] == ticket.token.as_str());
    assert!(target["env"].get(TeamMcpStdioConfig::ENV_TOKEN).is_none());
    assert!(isolated(&worker_bearer.token));

    let helper = |slot: &str, claim: Option<&str>| {
        let mut cmd = aionui_runtime::Builder::clean_cli(target["command"].as_str().unwrap());
        cmd.args(
            target["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap()),
        )
        .env_remove(TeamMcpStdioConfig::ENV_TOKEN)
        .env_remove(TeamMcpStdioConfig::ENV_CLAIM_TICKET)
        .env(
            TeamMcpStdioConfig::ENV_PORT,
            target["env"][TeamMcpStdioConfig::ENV_PORT].as_str().unwrap(),
        )
        .env(TeamMcpStdioConfig::ENV_SLOT_ID, slot);
        if let Some(claim) = claim {
            cmd.env(TeamMcpStdioConfig::ENV_CLAIM_TICKET, claim);
        }
        cmd
    };
    for (command, code, expected) in [
        (
            helper("worker", Some(&ticket.token)),
            1,
            "Team MCP credential claim rejected",
        ),
        (helper("lead", None), 2, "missing required environment variable"),
    ] {
        let result = command.output().await.unwrap();
        assert_eq!(result.status.code(), Some(code));
        assert!(result.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains(expected));
        assert!(!stderr.contains(&bearer.token));
        assert!(!stderr.contains(&ticket.token));
    }

    let target_ticket = target["env"][TeamMcpStdioConfig::ENV_CLAIM_TICKET].as_str().unwrap();
    let target_slot = target["env"][TeamMcpStdioConfig::ENV_SLOT_ID].as_str().unwrap();
    let mut process_cmd = helper(target_slot, Some(target_ticket));
    process_cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut process = process_cmd.spawn().unwrap();
    let mut input = process.stdin.take().unwrap();
    let mut output = BufReader::new(process.stdout.take().unwrap()).lines();
    let secrets = [bearer.token.as_str(), ticket.token.as_str()];
    let initialize = initialize_request();
    if probe_discover {
        let early_ping = json!({"jsonrpc": "2.0", "method": "ping", "id": "before-initialize"});
        input.write_all(format!("{early_ping}\n").as_bytes()).await.unwrap();
        assert_eq!(
            read_stdio_response(&mut output, &secrets).await,
            json!({"jsonrpc": "2.0", "id": "before-initialize", "result": {}})
        );

        let discover = json!({
            "jsonrpc": "2.0", "method": "server/discover", "id": "discover",
            "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}
        });
        input
            .write_all(format!("{discover}\n{initialize}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(
            read_stdio_response(&mut output, &secrets).await,
            json!({"jsonrpc": "2.0", "id": "discover",
                "error": {"code": -32601, "message": "Method not found"}})
        );
    } else {
        input.write_all(format!("{initialize}\n").as_bytes()).await.unwrap();
    }
    let initialized = read_stdio_response(&mut output, &secrets).await;
    assert_eq!(initialized["id"], initialize["id"]);
    assert_eq!(initialized["result"]["protocolVersion"], "2024-11-05");

    let requests = [
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "method": "ping", "id": 2}),
        json!({"jsonrpc": "2.0", "method": "tools/list", "id": 4}),
        json!({"jsonrpc": "2.0", "method": "tools/call", "id": 3, "params": {
            "name": "team_members", "arguments": {},
        }}),
    ];
    for request in requests {
        let frame = format!("{request}\n");
        input.write_all(frame.as_bytes()).await.unwrap();
        if request.get("id").is_some() {
            let response = read_stdio_response(&mut output, &secrets).await;
            assert_eq!(response["id"], request["id"]);
            assert!(response.get("result").is_some());
            if request["id"] == 2 {
                assert_eq!(response["result"], json!({}));
            }
            if request["id"] == 3 {
                let members: Value =
                    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
                assert_eq!(members.as_array().unwrap().len(), 2);
            }
            if request["id"] == 4 {
                let tools = response["result"]["tools"].as_array().unwrap();
                assert!(tools.iter().any(|tool| tool["name"] == "team_members"));
            }
        }
    }

    let replay = helper("lead", Some(&ticket.token)).output().await.unwrap();
    assert_eq!(replay.status.code(), Some(1));
    assert!(replay.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&replay.stderr);
    assert!(stderr.contains("Team MCP credential claim rejected"));
    assert!(!stderr.contains(&bearer.token));
    assert!(!stderr.contains(&ticket.token));

    drop(input);
    let ended = tokio::time::timeout(Duration::from_secs(5), process.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(ended.status.success());
    assert!(ended.stderr.is_empty());
    assert!(output.next_line().await.unwrap().is_none());
}

#[tokio::test]
async fn cancelling_stdio_tool_closes_only_its_connection_and_sends_no_reply() {
    use aionui_team::mcp::protocol::{read_frame, write_frame};
    use tokio::io::AsyncReadExt;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut command = aionui_runtime::Builder::clean_cli(CORE);
    command
        .arg("mcp-team-stdio")
        .env(
            TeamMcpStdioConfig::ENV_PORT,
            listener.local_addr().unwrap().port().to_string(),
        )
        .env(TeamMcpStdioConfig::ENV_SLOT_ID, "fixture")
        .env(TeamMcpStdioConfig::ENV_TOKEN, BEARER_SENTINEL)
        .env_remove(TeamMcpStdioConfig::ENV_CLAIM_TICKET)
        .stdin(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    input
        .write_all(format!("{}\n", initialize_request()).as_bytes())
        .await
        .unwrap();
    assert_eq!(read_stdio_response(&mut output, &[BEARER_SENTINEL]).await["id"], 1);
    let initialized = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let call =
        json!({"jsonrpc":"2.0","id":"test","method":"tools/call","params":{"name":"team_members","arguments":{}}});
    input
        .write_all(format!("{initialized}\n{call}\n").as_bytes())
        .await
        .unwrap();
    let duration = Duration::from_secs(5);
    let (mut peer, _) = tokio::time::timeout(duration, listener.accept())
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(duration, async {
        read_frame(&mut peer).await.unwrap();
        write_frame(&mut peer, br#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .await
            .unwrap();
        let request: Value = serde_json::from_slice(&read_frame(&mut peer).await.unwrap()).unwrap();
        assert_eq!(request["method"], "tools/call");
    })
    .await
    .unwrap();

    let cancel = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"test"}});
    input.write_all(format!("{cancel}\n").as_bytes()).await.unwrap();
    assert_eq!(
        tokio::time::timeout(duration, peer.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    input
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    assert_eq!(read_stdio_response(&mut output, &[BEARER_SENTINEL]).await["id"], 3);
    drop(input);
    tokio::time::timeout(duration, child.wait()).await.unwrap().unwrap();
    assert!(output.next_line().await.unwrap().is_none());
}
