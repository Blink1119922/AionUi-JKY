mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aionui_ai_agent::session_agent::SessionAgentTask;
use aionui_ai_agent::{AgentError, AgentInstance, WorkerTaskManagerImpl};
use aionui_app::{AppConfig, AppServices, build_module_states, create_router_with_states};
use aionui_common::{AgentType, DeliveryAttemptBudget};
use aionui_conversation::{ConversationAgentTurnOutcome, ConversationAgentTurnRequest, ConversationAgentTurnStatus};
use aionui_process::{BoxedStdin, BoxedStdout};
use aionui_session::testing::{FakeAgentIo, FakeSpawner};
use aionui_session::{
    AgentIo, AntigravityConnection, BackendConnection, ExitStatusLite, SessionConfig, SessionEvent, SessionSpec,
};
use axum::http::StatusCode;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep, timeout};
use tower::ServiceExt;

const AGENT_ID: &str = "a9f3c21e";
const ASSISTANT: &str = "agy-ticket-21-fixture";
const A: &str = "stub-primary-high";
const B: &str = "stub-alternate-low";
const INVALID: &str = "nonexistent-model";
const UNKNOWN_503_MODEL: &str = "unknown-503-model";
const TEMP_MODEL: &str = "unrequested-default";
const REPLY: &str = "Synthetic successful reply";
const FAULT: &str = "HTTP 503 Service Unavailable (synthetic AGY fixture)";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Acp,
    Legacy,
}

const TRANSPORTS: [Transport; 2] = [Transport::Acp, Transport::Legacy];

#[derive(Debug, Clone, Copy)]
enum Reply {
    Success,
    Unavailable(u8),
    UnknownAttempts,
    EarlyExit,
    WaitForCancel,
    TextThen503,
    ToolThen503,
    PlanThen503,
    AutoApprovedPermissionThen503,
    DefaultDrift503,
    AuthFailure,
    MissingModelSuccess,
    MissingModelTool,
    WrongModel,
    InvalidModel,
    UnknownModelWith503,
    ModelRejectedWith503,
}

#[derive(Debug, Clone)]
struct PromptTrace {
    model: Option<String>,
    process: usize,
    at: Instant,
}

#[derive(Debug, Clone)]
struct AcpOpenTrace {
    process: usize,
    method: String,
    anchor: Option<String>,
    at: Instant,
}

type AcpStop = Arc<Mutex<Option<oneshot::Sender<()>>>>;

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    prompts: Vec<PromptTrace>,
    model_requests: Vec<String>,
    acp_opens: Vec<AcpOpenTrace>,
    acp_stop: Option<AcpStop>,
    observe_detach: Option<oneshot::Sender<()>>,
}

struct WireFixture {
    transport: Transport,
    scripts: Mutex<HashMap<String, Script>>,
    processes: AtomicUsize,
}

impl WireFixture {
    fn new(transport: Transport) -> Self {
        Self {
            transport,
            scripts: Mutex::default(),
            processes: AtomicUsize::new(0),
        }
    }

    fn queue(&self, conversation: &str, replies: impl IntoIterator<Item = Reply>) {
        let mut scripts = self.scripts.lock().unwrap();
        let script = scripts.entry(conversation.into()).or_default();
        script.replies = replies.into_iter().collect();
        script.prompts.clear();
    }

    fn prompt(&self, conversation: &str, model: Option<&str>, process: usize) -> Reply {
        let mut scripts = self.scripts.lock().unwrap();
        let script = scripts.entry(conversation.into()).or_default();
        script.prompts.push(PromptTrace {
            model: model.map(str::to_owned),
            process,
            at: Instant::now(),
        });
        script.replies.pop_front().unwrap_or(if model == Some(INVALID) {
            Reply::InvalidModel
        } else if model == Some(UNKNOWN_503_MODEL) {
            Reply::UnknownModelWith503
        } else {
            Reply::Success
        })
    }

    fn prompts(&self, conversation: &str) -> Vec<PromptTrace> {
        self.scripts
            .lock()
            .unwrap()
            .get(conversation)
            .map(|script| script.prompts.clone())
            .unwrap_or_default()
    }

    fn legacy_io(&self, conversation: &str, spec: aionui_common::CommandSpec) -> Arc<dyn AgentIo> {
        let model = spec
            .args
            .windows(2)
            .find(|pair| pair[0] == "--model")
            .map(|pair| pair[1].as_str());
        let process = self.processes.fetch_add(1, Ordering::SeqCst);
        let reply = self.prompt(conversation, model, process);
        if matches!(reply, Reply::WaitForCancel) {
            let (core, mut peer) = tokio::io::duplex(512);
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let line = json!({"event":"init","init":{"model":model}}).to_string() + "\n";
            tokio::spawn(async move {
                let _ = peer.write_all(line.as_bytes()).await;
                let _ = stopped.await;
            });
            return Arc::new(ProtocolIo {
                core: Mutex::new(Some(core)),
                stop: Arc::new(Mutex::new(Some(stop))),
            });
        }
        let mut init = json!({});
        // The clean 503 shape without an Init model matches the deny-fallback fixture.
        if !matches!(
            reply,
            Reply::Unavailable(_)
                | Reply::MissingModelSuccess
                | Reply::MissingModelTool
                | Reply::InvalidModel
                | Reply::UnknownModelWith503
                | Reply::ModelRejectedWith503
        ) && let Some(chosen) = model
        {
            init["model"] = json!(if matches!(reply, Reply::WrongModel) {
                TEMP_MODEL
            } else {
                chosen
            });
        }
        let mut frames = vec![json!({"event":"init","conversation_id":"synthetic-backend-id","init":init})];
        if matches!(
            reply,
            Reply::TextThen503 | Reply::MissingModelSuccess | Reply::WrongModel
        ) {
            frames.push(json!({"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Synthetic partial reply"}}));
        }
        if matches!(reply, Reply::ToolThen503 | Reply::MissingModelTool) {
            frames.push(
                json!({"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"subagent"}}),
            );
        }
        if let Reply::Unavailable(count) = reply {
            for index in 1..=count {
                frames.push(json!({"event":"step_update","step_update":{"step_index":index,"state":"DONE","step_type":"error_message"}}));
            }
        }
        let result = match reply {
            Reply::Success | Reply::MissingModelSuccess | Reply::MissingModelTool | Reply::WrongModel => {
                json!({"status":"SUCCESS","response":REPLY})
            }
            Reply::UnknownAttempts => json!({"status":"ERROR","error":FAULT,"attempts_unknown":true}),
            Reply::InvalidModel => json!({"status":"ERROR","error":"invalid model selection"}),
            Reply::UnknownModelWith503 => json!({"status":"ERROR","error":"unknown model (HTTP 503)"}),
            Reply::ModelRejectedWith503 => json!({"status":"ERROR","error":"model rejected (HTTP 503)"}),
            Reply::AuthFailure => json!({"status":"ERROR","error":"authentication failed (HTTP 401)"}),
            _ => json!({"status":"ERROR","error":FAULT}),
        };
        if !matches!(reply, Reply::EarlyExit) {
            frames.push(json!({"event":"result","result":result}));
        }
        let bytes = frames
            .into_iter()
            .map(|frame| format!("{frame}\n"))
            .collect::<String>()
            .into_bytes();
        let io = FakeAgentIo::new(
            bytes,
            Some(ExitStatusLite {
                code: Some(if matches!(reply, Reply::EarlyExit) { 1 } else { 0 }),
                signal: None,
            }),
        )
        .with_stderr(FAULT);
        io.release_exit();
        Arc::new(io)
    }

    fn observe_next_detach(&self, conversation: &str) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        self.scripts
            .lock()
            .unwrap()
            .entry(conversation.into())
            .or_default()
            .observe_detach = Some(tx);
        rx
    }

    fn exit_acp_peer(&self, conversation: &str) {
        let stop = self.scripts.lock().unwrap()[conversation].acp_stop.clone().unwrap();
        stop.lock()
            .unwrap()
            .take()
            .expect("first peer must be alive")
            .send(())
            .unwrap();
    }

    fn acp_opens(&self, conversation: &str) -> Vec<AcpOpenTrace> {
        self.scripts.lock().unwrap()[conversation].acp_opens.clone()
    }

    fn acp_io(self: &Arc<Self>, conversation: String) -> Box<dyn AgentIo> {
        let process = self.processes.fetch_add(1, Ordering::SeqCst);
        let (core, peer) = tokio::io::duplex(8192);
        let fixture = self.clone();
        let (stop, stopped) = oneshot::channel();
        let stop = Arc::new(Mutex::new(Some(stop)));
        self.scripts
            .lock()
            .unwrap()
            .entry(conversation.clone())
            .or_default()
            .acp_stop = Some(stop.clone());
        tokio::spawn(async move {
            tokio::select! {
                _ = fixture.run_acp_peer(conversation, process, peer) => {},
                _ = stopped => {},
            }
        });
        Box::new(ProtocolIo {
            core: Mutex::new(Some(core)),
            stop,
        })
    }

    async fn run_acp_peer(&self, conversation: String, process: usize, peer: DuplexStream) {
        let (input, mut output) = tokio::io::split(peer);
        let mut requests = BufReader::new(input).lines();
        let mut configured = TEMP_MODEL.to_owned();
        let mut cancellation_target = None;
        while let Ok(Some(request)) = requests.next_line().await {
            let frame: Value = serde_json::from_str(&request).unwrap();
            let id = &frame["id"];
            let mut extra_update = None;
            let body = match frame["method"].as_str().unwrap_or_default() {
                "initialize" => json!({"result":{"protocolVersion":1,"agentCapabilities":{}}}),
                method @ ("session/new" | "session/resume" | "session/load") => {
                    self.scripts
                        .lock()
                        .unwrap()
                        .entry(conversation.clone())
                        .or_default()
                        .acp_opens
                        .push(AcpOpenTrace {
                            process,
                            method: method.into(),
                            anchor: frame["params"]["sessionId"].as_str().map(str::to_owned),
                            at: Instant::now(),
                        });
                    extra_update = Some(acp_update(
                        json!({"sessionUpdate":"config_option_update","configOptions":[{"id":"model","currentValue":TEMP_MODEL}]}),
                    ));
                    json!({"result":{"sessionId":"synthetic-backend-id","models":{"currentModelId":TEMP_MODEL,"availableModels":[]}}})
                }
                "session/set_model" => {
                    let model = frame["params"]["modelId"].as_str().unwrap();
                    self.scripts
                        .lock()
                        .unwrap()
                        .entry(conversation.clone())
                        .or_default()
                        .model_requests
                        .push(model.into());
                    if model == INVALID {
                        json!({"error":{"code":-32602,"message":"Invalid params"}})
                    } else if model == UNKNOWN_503_MODEL {
                        json!({"error":{"code":-32000,"message":"unknown model","data":{"httpStatusCode":503,"cli_attempts":1}}})
                    } else {
                        configured = model.into();
                        json!({"result":{}})
                    }
                }
                "session/set_mode" | "session/set_config_option" => json!({"result":{}}),
                "session/prompt" => {
                    let reply = self.prompt(&conversation, Some(&configured), process);
                    match reply {
                        Reply::Success => {
                            extra_update = Some(acp_update(
                                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":REPLY}}),
                            ));
                            json!({"result":{"stopReason":"end_turn"}})
                        }
                        Reply::EarlyExit => return,
                        Reply::WaitForCancel => {
                            cancellation_target = Some(id.clone());
                            continue;
                        }
                        Reply::AutoApprovedPermissionThen503 => {
                            let perm_req = json!({
                                "jsonrpc": "2.0",
                                "id": "perm-1",
                                "method": "session/request_permission",
                                "params": {
                                    "sessionId": "synthetic-backend-id",
                                    "options": [
                                        {"optionId": "allow_once", "kind": "allow_once"},
                                        {"optionId": "reject_once", "kind": "reject_once"}
                                    ]
                                }
                            });
                            if output.write_all(format!("{perm_req}\n").as_bytes()).await.is_err() {
                                return;
                            }
                            let Ok(Some(perm_reply)) = requests.next_line().await else {
                                return;
                            };
                            let perm_json: Value = serde_json::from_str(&perm_reply).unwrap();
                            assert_eq!(perm_json["id"], "perm-1");
                            assert_eq!(perm_json["result"]["outcome"]["optionId"], "allow_once");
                            json!({"error":{"code":-32603,"message":FAULT,"data":{"upstream_status":503,"cli_attempts":1}}})
                        }
                        Reply::DefaultDrift503 => {
                            configured = B.to_owned();
                            extra_update = Some(acp_update(
                                json!({"sessionUpdate":"config_option_update","configOptions":[{"id":"model","currentValue":B}]}),
                            ));
                            json!({"error":{"code":-32603,"message":FAULT,"data":{"upstream_status":503,"cli_attempts":1}}})
                        }
                        Reply::AuthFailure => json!({"error":{"code":-32000,"message":"authentication required"}}),
                        Reply::InvalidModel => json!({"error":{"code":-32602,"message":"model not found"}}),
                        Reply::UnknownModelWith503 => {
                            json!({"error":{"code":-32603,"message":"unknown model","data":{"httpStatusCode":503,"cli_attempts":1}}})
                        }
                        Reply::ModelRejectedWith503 => {
                            json!({"error":{"code":-32603,"message":"model rejected (HTTP 503)","data":{"httpStatusCode":503,"cli_attempts":1}}})
                        }
                        reply => {
                            let data = match reply {
                                Reply::Unavailable(attempts) => json!({"upstream_status":503,"cli_attempts":attempts}),
                                Reply::UnknownAttempts => json!({"status":503,"cli_attempts_unknown":true}),
                                _ => json!({"http_status":503}),
                            };
                            extra_update = match reply {
                                Reply::TextThen503 => Some(acp_update(
                                    json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"Synthetic partial thought"}}),
                                )),
                                Reply::ToolThen503 => Some(acp_update(
                                    json!({"sessionUpdate":"tool_call","toolCallId":"synthetic-tool","title":"Synthetic tool","status":"in_progress"}),
                                )),
                                Reply::PlanThen503 => Some(acp_update(json!({"sessionUpdate":"plan","entries":[{
                                    "content":"Synthetic visible plan","priority":"high","status":"pending"
                                }]}))),
                                _ => None,
                            };
                            json!({"error":{"code":-32603,"message":FAULT,"data":data}})
                        }
                    }
                }
                "session/cancel" => {
                    if let Some(prompt_id) = cancellation_target.take() {
                        let terminal = json!({"jsonrpc":"2.0","id":prompt_id,"result":{"stopReason":"cancelled"}});
                        if output.write_all(format!("{terminal}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    continue;
                }
                _ => continue,
            };
            let mut response = body;
            response["jsonrpc"] = json!("2.0");
            response["id"] = id.clone();
            // Deliver in-turn frames before their terminal. The startup default
            // update can race with subscription and is also in the open response.
            let startup = matches!(
                frame["method"].as_str(),
                Some("session/new" | "session/resume" | "session/load")
            );
            let wire = match (startup, extra_update) {
                (false, Some(update)) => format!("{update}\n{response}\n"),
                (true, Some(update)) => format!("{response}\n{update}\n"),
                (_, None) => format!("{response}\n"),
            };
            if output.write_all(wire.as_bytes()).await.is_err() {
                return;
            }
        }
    }
}

fn acp_update(update: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"synthetic-backend-id","update":update}})
}

struct ProtocolIo {
    core: Mutex<Option<DuplexStream>>,
    stop: AcpStop,
}

#[async_trait::async_trait]
impl AgentIo for ProtocolIo {
    async fn take_stdio(&self) -> Option<(BoxedStdin, BoxedStdout)> {
        let (reader, writer) = tokio::io::split(self.core.lock().unwrap().take()?);
        Some((Box::new(writer), Box::new(reader)))
    }

    async fn wait_for_exit(&self) -> Option<ExitStatusLite> {
        Some(ExitStatusLite {
            code: Some(1),
            signal: None,
        })
    }

    async fn terminate(&self) {
        if let Some(stop) = self.stop.lock().unwrap().take() {
            let _ = stop.send(());
        }
    }
}

struct TestApp {
    router: axum::Router,
    services: AppServices,
    team: Arc<aionui_team::TeamSessionService>,
    fixture: Arc<WireFixture>,
    token: String,
    csrf: String,
    user_id: String,
    _root: tempfile::TempDir,
}

impl TestApp {
    async fn new(transport: Transport) -> Self {
        let root = tempfile::tempdir().unwrap();
        let db = aionui_db::init_database_memory().await.unwrap();
        // Restrict startup probes to this test program, before registry hydration.
        let command = std::env::current_exe().unwrap().to_string_lossy().into_owned();
        sqlx::query("UPDATE agent_metadata SET enabled=0 WHERE id<>?")
            .bind(AGENT_ID)
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE agent_metadata SET agent_source='custom', agent_source_info=?, command=?, args='[]', env='[]' WHERE id=?")
            .bind(json!({"binary_name":command}).to_string())
            .bind(command)
            .bind(AGENT_ID)
            .execute(db.pool())
            .await
            .unwrap();
        let cfg = AppConfig {
            data_dir: root.path().join("data"),
            work_dir: root.path().join("work"),
            ..Default::default()
        };
        let fixture = Arc::new(WireFixture::new(transport));
        let factory_fixture = fixture.clone();
        let workspace = root.path().to_string_lossy().into_owned();
        let repo = Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone()));
        let manager = Arc::new(WorkerTaskManagerImpl::new(Arc::new(move |options| {
            let fixture = factory_fixture.clone();
            let workspace = workspace.clone();
            let repo = repo.clone();
            Box::pin(async move {
                let conversation = options.conversation_id().to_owned();
                let (extra, anchor, snapshot) = match &options.context.kind {
                    aionui_ai_agent::AgentSessionKind::Antigravity(ctx) => {
                        (&ctx.config, &ctx.session_id, ctx.session_snapshot.as_ref())
                    }
                    aionui_ai_agent::AgentSessionKind::Acp(ctx) => {
                        (&ctx.config, &ctx.session_id, ctx.session_snapshot.as_ref())
                    }
                    _ => panic!("expected an Antigravity fixture conversation"),
                };
                let user_id = extra.user_id.as_ref().unwrap().clone();
                let config = SessionConfig {
                    cwd: Some(workspace.clone()),
                    model: aionui_ai_agent::session_agent::resolve_antigravity_model_selection(extra, snapshot),
                    mode: Some("yolo".into()),
                    ..Default::default()
                };
                let spec = anchor.as_ref().map_or_else(
                    || SessionSpec::Fresh {
                        session_id: conversation.clone(),
                    },
                    |anchor| SessionSpec::Resume {
                        session_id: conversation.clone(),
                        backend_session_id: Some(anchor.clone()),
                    },
                );
                let spawner = Arc::new(FakeSpawner::new());
                let fixture_conversation = conversation.clone();
                let observe_detach = fixture
                    .scripts
                    .lock()
                    .unwrap()
                    .entry(conversation.clone())
                    .or_default()
                    .observe_detach
                    .take();
                let backend = match fixture.transport {
                    Transport::Legacy => {
                        AntigravityConnection::new(spawner)
                            .with_turn_io_for_test(move |spec| Ok(fixture.legacy_io(&fixture_conversation, spec)))
                            .open_session(spec, config)
                            .await
                    }
                    Transport::Acp => {
                        let wake_fixture = fixture.clone();
                        let wake_conversation = fixture_conversation.clone();
                        aionui_session::antigravity_acp_connection(spawner, None, None, true)
                            .with_startup_io_for_test(move || fixture.acp_io(fixture_conversation.clone()))
                            .with_wake_io_for_test(move || wake_fixture.acp_io(wake_conversation.clone()))
                            .open_session(spec, config)
                            .await
                    }
                }
                .map_err(|error| AgentError::bad_gateway(error.to_string()))?;
                if let Some(observe_detach) = observe_detach {
                    let mut events = backend.events();
                    tokio::spawn(async move {
                        while let Some(event) = events.next().await {
                            if matches!(event.event, SessionEvent::Detached { .. }) {
                                let _ = observe_detach.send(());
                                return;
                            }
                        }
                    });
                }
                Ok(AgentInstance::Session(SessionAgentTask::new(
                    AgentType::Antigravity,
                    conversation,
                    user_id,
                    workspace,
                    backend,
                    Some(repo),
                )))
            })
        })));
        let services = AppServices::from_config(db, &cfg)
            .await
            .unwrap()
            .with_worker_task_manager(manager);
        let (states, _) = build_module_states(&services).await.unwrap();
        let team = states.team.service.clone();
        let mut router = create_router_with_states(&services, states);
        let (token, csrf) = common::setup_and_login(&mut router, &services, "admin", "FixtureOnly-Pass123").await;
        let user_id: String = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(services.database.pool())
            .await
            .unwrap();
        let app = Self {
            router,
            services,
            team,
            fixture,
            token,
            csrf,
            user_id,
            _root: root,
        };
        app.request(
            "POST",
            "/api/assistants",
            json!({"id":ASSISTANT,"name":"Fixture Assistant","agent_id":AGENT_ID}),
            StatusCode::CREATED,
        )
        .await;
        app
    }

    async fn request(&self, method: &str, path: &str, body: Value, expected: StatusCode) -> Value {
        let response = self
            .router
            .clone()
            .oneshot(common::json_with_token(method, path, body, &self.token, &self.csrf))
            .await
            .unwrap();
        let status = response.status();
        let body = common::body_json(response).await;
        assert_eq!(status, expected, "{method} {path}: {body}");
        body["data"].clone()
    }

    async fn request_error(&self, method: &str, path: &str, body: Value, expected: StatusCode) -> Value {
        let response = self
            .router
            .clone()
            .oneshot(common::json_with_token(method, path, body, &self.token, &self.csrf))
            .await
            .unwrap();
        let status = response.status();
        let body = common::body_json(response).await;
        assert_eq!(status, expected, "{method} {path}: {body}");
        body
    }

    async fn chat(&self, model: Option<&str>) -> String {
        let mut extra = json!({"agent_id":AGENT_ID,"backend":"antigravity"});
        if let Some(model) = model {
            extra["current_model_id"] = json!(model);
        }
        self.request(
            "POST",
            "/api/conversations",
            json!({"type":"antigravity","name":"Fixture Chat","extra":extra}),
            StatusCode::CREATED,
        )
        .await["id"]
            .as_str()
            .unwrap()
            .into()
    }

    async fn turn(&self, conversation: &str, delivery_budget: DeliveryAttemptBudget) -> ConversationAgentTurnOutcome {
        self.turn_with_model(conversation, delivery_budget, None).await
    }

    async fn turn_with_model(
        &self,
        conversation: &str,
        delivery_budget: DeliveryAttemptBudget,
        model: Option<&str>,
    ) -> ConversationAgentTurnOutcome {
        timeout(
            WAIT,
            self.services
                .conversation_service
                .run_agent_turn(ConversationAgentTurnRequest {
                    user_id: self.user_id.clone(),
                    conversation_id: conversation.into(),
                    content: "Synthetic test prompt".into(),
                    files: Vec::new(),
                    inject_skills: Vec::new(),
                    required_runtime_mode: None,
                    required_runtime_model: model.map(str::to_owned),
                    required_runtime_thought_level: None,
                    persist_user_message: true,
                    user_message_hidden: false,
                    on_started: None,
                    delivery_budget,
                }),
        )
        .await
        .expect("turn must settle")
        .unwrap()
    }

    async fn message_bodies(&self, conversation: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT content FROM messages WHERE conversation_id=?")
            .bind(conversation)
            .fetch_all(self.services.database.pool())
            .await
            .unwrap()
    }

    async fn assert_seed(&self, conversation: &str, model: &str, explicit_change: bool) {
        let seed: String =
            sqlx::query_scalar("SELECT json_extract(extra,'$.current_model_id') FROM conversations WHERE id=?")
                .bind(conversation)
                .fetch_one(self.services.database.pool())
                .await
                .unwrap();
        assert_eq!(seed, model);
        let runtime: (Option<String>, Option<String>) = sqlx::query_as("SELECT json_extract(session_config,'$.runtime.current_model_id'),json_extract(session_config,'$.runtime.config_selections.model') FROM acp_session WHERE conversation_id=?")
            .bind(conversation).fetch_one(self.services.database.pool()).await.unwrap();
        assert_eq!(runtime.0.as_deref(), Some(model));
        assert_eq!(runtime.1.as_deref(), explicit_change.then_some(model));
    }
}

fn retry_disabled() -> bool {
    std::env::var("AIONUI_ANTIGRAVITY_DISABLE_503_RETRY")
        .is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

#[derive(Clone, Default)]
struct ModelLog(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for ModelLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn team_model_snapshot(app: &TestApp, member: &Value) -> Value {
    let conversation = member["conversation_id"].as_str().unwrap();
    let (seed, snapshot, runtime, selection): (Option<String>, Option<String>, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT json_extract(c.extra, '$.current_model_id'), s.resolved_model_id,
                    json_extract(a.session_config, '$.runtime.current_model_id'),
                    json_extract(a.session_config, '$.runtime.config_selections.model')
             FROM conversations c JOIN acp_session a ON c.id = a.conversation_id
             LEFT JOIN conversation_assistant_snapshots s ON c.id = s.conversation_id
             WHERE c.user_id = ? AND c.id = ?",
        )
        .bind(&app.user_id)
        .bind(conversation)
        .fetch_one(app.services.database.pool())
        .await
        .unwrap();
    json!({"slot": member["model"], "seed": seed, "snapshot": snapshot, "runtime": runtime, "selection": selection})
}

#[tokio::test]
async fn antigravity_team_create_keeps_explicit_model_over_assistant_default() {
    let app = TestApp::new(Transport::Acp).await;
    let assistant = "agy-team-fixed-default";
    app.request(
        "POST",
        "/api/assistants",
        json!({"id":assistant,"name":"Fixed Model Fixture","agent_id":AGENT_ID,
            "defaults":{"model":{"mode":"fixed","value":B}}}),
        StatusCode::CREATED,
    )
    .await;
    let team = app
        .request(
            "POST",
            "/api/teams",
            json!({"name":"Model precedence fixture","agents":[
                {"name":"Lead","role":"lead","model":A,"assistant_id":assistant},
                {"name":"Worker","role":"teammate","model":A,"assistant_id":assistant}
            ]}),
            StatusCode::CREATED,
        )
        .await;
    let team_id = team["id"].as_str().unwrap();
    let worker = &team["assistants"][1];
    let conversation = worker["conversation_id"].as_str().unwrap();
    let created = team_model_snapshot(&app, worker).await;
    eprintln!("L2_MODEL created {created}");

    let loaded = app
        .request("GET", &format!("/api/teams/{team_id}"), Value::Null, StatusCode::OK)
        .await;
    let after_read = team_model_snapshot(&app, &loaded["assistants"][1]).await;
    assert_eq!(after_read, created, "a team read must leave model records untouched");
    eprintln!("L2_MODEL after_read {after_read}");

    let session = format!("/api/teams/{team_id}/session");
    app.request("POST", &session, json!({}), StatusCode::OK).await;
    let started = app
        .request("GET", &format!("/api/teams/{team_id}"), Value::Null, StatusCode::OK)
        .await;
    let started = team_model_snapshot(&app, &started["assistants"][1]).await;
    eprintln!("L2_MODEL started {started}");

    let log = ModelLog::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer({
            let log = log.clone();
            move || log.clone()
        })
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    assert_eq!(
        app.turn(conversation, Default::default()).await.status,
        ConversationAgentTurnStatus::Completed
    );
    {
        let scripts = app.fixture.scripts.lock().unwrap();
        let script = &scripts[conversation];
        assert_eq!(script.model_requests.as_slice(), [A]);
        assert_eq!(script.prompts.len(), 1);
        assert_eq!(script.prompts[0].model.as_deref(), Some(A));
        eprintln!(
            "L2_MODEL wire set_model={:?} first_prompt_config={:?}",
            script.model_requests, script.prompts[0].model
        );
    }
    let records = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(records.lines().any(|line| {
        line.contains(&format!("requested_model=Some(\"{A}\")"))
            && line.contains("actual_model=None")
            && line.contains("model_verification=Unverified")
    }));
    eprintln!("L2_MODEL evidence actual_model=None model_verification=Unverified");

    let expected = json!({"slot": A, "seed": A, "snapshot": A, "runtime": A, "selection": null});
    assert_eq!(created, expected, "persist the team selection at creation");
    assert_eq!(started, expected, "preserve the team selection on start");

    let slot = worker["slot_id"].as_str().unwrap();
    app.request(
        "PATCH",
        &format!("/api/teams/{team_id}/agents/{slot}/model"),
        json!({"model_id": B}),
        StatusCode::OK,
    )
    .await;
    app.request("DELETE", &session, Value::Null, StatusCode::OK).await;
    app.request("POST", &session, json!({}), StatusCode::OK).await;
    let restarted = app
        .request("GET", &format!("/api/teams/{team_id}"), Value::Null, StatusCode::OK)
        .await;
    let restarted = team_model_snapshot(&app, &restarted["assistants"][1]).await;
    eprintln!("L2_MODEL switched_and_restarted {restarted}");
    assert_eq!(
        restarted,
        json!({"slot": B, "seed": B, "snapshot": B, "runtime": B, "selection": B})
    );
    app.fixture.queue(conversation, [Reply::Success]);
    assert_eq!(
        app.turn(conversation, Default::default()).await.status,
        ConversationAgentTurnStatus::Completed
    );
    assert_eq!(app.fixture.prompts(conversation)[0].model.as_deref(), Some(B));
}

#[tokio::test]
async fn antigravity_team_uses_the_assistant_recent_model_for_implicit_slots() {
    let app = TestApp::new(Transport::Acp).await;
    let solo = app
        .request(
            "POST",
            "/api/conversations",
            json!({"assistant":{
                "id":ASSISTANT,"conversation_overrides":{"model":B}
            },"extra":{}}),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(solo["extra"]["current_model_id"], B);

    let team = app
        .request(
            "POST",
            "/api/teams",
            json!({"name":"Implicit model fixture","agents":[
                {"name":"Lead","role":"lead","model":A,"assistant_id":ASSISTANT},
                {"name":"Unselected","role":"teammate","model":"","assistant_id":ASSISTANT},
                {"name":"Placeholder","role":"teammate","model":"default","assistant_id":ASSISTANT}
            ]}),
            StatusCode::CREATED,
        )
        .await;
    let team_id = team["id"].as_str().unwrap();
    let expected_models = [(A, A), ("", B), ("default", B)];
    let members = team["assistants"].as_array().unwrap();
    assert_eq!(members.len(), expected_models.len());
    for (member, (slot, resolved)) in members.iter().zip(expected_models) {
        let expected = json!({"slot":slot,"seed":resolved,"snapshot":resolved,"runtime":resolved,"selection":null});
        let created = team_model_snapshot(&app, member).await;
        eprintln!("L2_MODEL recent_created {created}");
        assert_eq!(created, expected);
    }

    let mut expected_models = expected_models.to_vec();
    for slot in ["", "default"] {
        let added = app
            .request(
                "POST",
                &format!("/api/teams/{team_id}/agents"),
                json!({"name":"Added","role":"teammate","model":slot,"backend":"antigravity","assistant_id":ASSISTANT}),
                StatusCode::CREATED,
            )
            .await;
        assert_eq!(
            team_model_snapshot(&app, &added).await,
            json!({"slot":slot,"seed":B,"snapshot":B,"runtime":B,"selection":null})
        );
        expected_models.push((slot, B));
    }

    let session = format!("/api/teams/{team_id}/session");
    app.request("POST", &session, json!({}), StatusCode::OK).await;
    let started = app
        .request("GET", &format!("/api/teams/{team_id}"), Value::Null, StatusCode::OK)
        .await;
    let members = started["assistants"].as_array().unwrap();
    assert_eq!(members.len(), expected_models.len());
    for (member, (slot, model)) in members.iter().zip(expected_models) {
        let snapshot = team_model_snapshot(&app, member).await;
        eprintln!("L2_MODEL recent_started {snapshot}");
        assert_eq!(
            snapshot,
            json!({"slot":slot,"seed":model,"snapshot":model,"runtime":model,"selection":null})
        );
        let id = member["conversation_id"].as_str().unwrap();
        assert_eq!(
            app.turn(id, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        assert_eq!(app.fixture.prompts(id)[0].model.as_deref(), Some(model));
    }
}

#[tokio::test]
async fn implicit_team_slots_use_driver_specific_fixed_models_and_cross_driver_defaults() {
    let app = TestApp::new(Transport::Acp).await;
    app.request(
        "PUT",
        &format!("/api/assistants/{ASSISTANT}/driver-profiles/antigravity"),
        json!({"defaultModelMode":"fixed","defaultModelValue":A}),
        StatusCode::OK,
    )
    .await;
    let codex_model = "codex-fixture-default";
    let metadata =
        sqlx::query("UPDATE agent_metadata SET available_models=? WHERE agent_source='builtin' AND backend='codex'")
            .bind(json!({"current_model_id":codex_model}).to_string())
            .execute(app.services.database.pool())
            .await
            .unwrap();
    assert!(metadata.rows_affected() > 0);

    let team = app
        .request(
            "POST",
            "/api/teams",
            json!({"name":"Driver defaults","agents":[
                {"name":"Lead","role":"lead","model":"","assistant_id":ASSISTANT}
            ]}),
            StatusCode::CREATED,
        )
        .await;
    let team_id = team["id"].as_str().unwrap();
    let added = app.request(
        "POST",
        &format!("/api/teams/{team_id}/agents"),
        json!({"name":"Cross driver","role":"teammate","backend":"codex","model":"default","assistant_id":ASSISTANT}),
        StatusCode::CREATED,
    ).await;
    for (member, model) in [(&team["assistants"][0], A), (&added, codex_model)] {
        assert_eq!(
            team_model_snapshot(&app, member).await,
            json!({"slot":model,"seed":model,"snapshot":model,"runtime":model,"selection":null})
        );
    }
}

#[tokio::test]
async fn antigravity_cancellation_stops_the_active_prompt_and_any_503_retry() {
    for transport in TRANSPORTS {
        let app = TestApp::new(transport).await;
        let chat = app.chat(Some(A)).await;
        let replies = if retry_disabled() {
            vec![Reply::WaitForCancel]
        } else {
            vec![Reply::WaitForCancel, Reply::Unavailable(1)]
        };
        for reply in replies {
            app.fixture.queue(&chat, [reply]);
            let pending = app.turn(&chat, Default::default());
            tokio::pin!(pending);
            tokio::select! {
                result = &mut pending => panic!("turn settled before the test cancelled it: {result:?}"),
                found = timeout(WAIT, async {
                    while app.fixture.prompts(&chat).is_empty() {
                        sleep(Duration::from_millis(5)).await;
                    }
                }) => found.expect("first prompt must be dispatched"),
            }
            let turn_id = app
                .services
                .conversation_runtime_state
                .active_turn_id_for(&chat)
                .unwrap();
            app.services
                .conversation_service
                .cancel(&app.user_id, &chat, &turn_id, &app.services.worker_task_manager)
                .await
                .unwrap();
            let result = pending.await;
            assert!(result.delivery_attempts.stop_delivery_replay);
            assert_eq!(app.fixture.prompts(&chat).len(), 1, "{transport:?} {reply:?}");
        }
    }
}

#[tokio::test]
async fn antigravity_legacy_pending_model_survives_rebuild_before_the_next_turn() {
    let app = TestApp::new(Transport::Legacy).await;
    let chat = app.chat(Some(A)).await;
    app.fixture.queue(&chat, [Reply::WaitForCancel]);
    let pending = app.turn(&chat, Default::default());
    tokio::pin!(pending);
    tokio::select! {
        result = &mut pending => panic!("turn settled before the model switch: {result:?}"),
        found = timeout(WAIT, async {
            while app.fixture.prompts(&chat).is_empty() {
                sleep(Duration::from_millis(5)).await;
            }
        }) => found.expect("first prompt must be dispatched"),
    }
    let response = app
        .request(
            "PUT",
            &format!("/api/conversations/{chat}/config-options/model"),
            json!({"value":B}),
            StatusCode::OK,
        )
        .await;
    assert_eq!(response["confirmation"], "pending_next_turn");
    app.assert_seed(&chat, B, true).await;
    let turn_id = app
        .services
        .conversation_runtime_state
        .active_turn_id_for(&chat)
        .unwrap();
    app.services
        .conversation_service
        .cancel(&app.user_id, &chat, &turn_id, &app.services.worker_task_manager)
        .await
        .unwrap();
    pending.await;
    app.services.worker_task_manager.kill_and_wait(&chat, None).await;
    assert_eq!(
        app.turn(&chat, Default::default()).await.status,
        ConversationAgentTurnStatus::Completed
    );
    let prompts = app.fixture.prompts(&chat);
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0].model.as_deref(), Some(A));
    assert_eq!(prompts[1].model.as_deref(), Some(B));
}

#[tokio::test]
async fn antigravity_mailbox_redelivery_never_gets_a_fresh_budget() {
    for transport in TRANSPORTS {
        let app = TestApp::new(transport).await;
        let chat = app.chat(Some(A)).await;
        for prior in [1, 2] {
            app.fixture.queue(&chat, [Reply::Unavailable(1); 3]);
            let keys = vec![format!("synthetic-mail-{prior}")];
            let delivery = DeliveryAttemptBudget {
                delivery_keys: keys.clone(),
                prior_attempts: prior,
            };
            let first = app.turn(&chat, delivery).await;
            assert_eq!(first.status, ConversationAgentTurnStatus::Failed);
            assert!(first.delivery_attempts.stop_delivery_replay);
            let seen = app.fixture.prompts(&chat).len();
            let remaining = if retry_disabled() { 0 } else { usize::from(3 - prior) };
            assert_eq!(seen, remaining, "{transport:?}, prior={prior}");
            let second = app
                .turn(
                    &chat,
                    DeliveryAttemptBudget {
                        delivery_keys: keys,
                        prior_attempts: 0,
                    },
                )
                .await;
            assert_eq!(second.status, ConversationAgentTurnStatus::Failed);
            assert!(second.delivery_attempts.stop_delivery_replay);
            assert_eq!(app.fixture.prompts(&chat).len(), seen);
        }
    }
}

#[tokio::test]
async fn cron_antigravity_pins_the_required_model_across_503_and_blocks_acp_rejection() {
    for transport in TRANSPORTS {
        let app = TestApp::new(transport).await;
        let chat = app.chat(Some(A)).await;
        app.fixture.queue(&chat, [Reply::Unavailable(1), Reply::Success]);
        let result = app.turn_with_model(&chat, Default::default(), Some(B)).await;
        let prompts = app.fixture.prompts(&chat);
        if retry_disabled() {
            assert_eq!(result.status, ConversationAgentTurnStatus::Failed);
            assert_eq!(prompts.len(), 1);
        } else {
            assert_eq!(
                result.status,
                ConversationAgentTurnStatus::Completed,
                "{transport:?}: {result:?}"
            );
            assert_eq!(prompts.len(), 2);
        }
        assert!(prompts.iter().all(|p| p.model.as_deref() == Some(B)));
        if transport == Transport::Acp {
            let rejected = app.chat(Some(A)).await;
            let result = app.turn_with_model(&rejected, Default::default(), Some(INVALID)).await;
            assert_eq!(result.status, ConversationAgentTurnStatus::Failed);
            assert!(result.error_message.unwrap().contains(INVALID));
            assert!(app.fixture.prompts(&rejected).is_empty());
        }
    }
}

#[tokio::test]
async fn antigravity_chat_recovers_on_same_model_and_switch_survives_rebuild() {
    for transport in TRANSPORTS {
        let logs = ModelLog::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(move || writer.clone())
            .finish();
        let _logs_guard = tracing::subscriber::set_default(subscriber);
        let app = TestApp::new(transport).await;
        let chat = app.chat(Some(A)).await;
        app.fixture
            .queue(&chat, [Reply::Unavailable(1), Reply::Unavailable(1), Reply::Success]);
        let result = app.turn(&chat, Default::default()).await;
        let first = app.fixture.prompts(&chat);
        if retry_disabled() {
            assert_eq!(result.status, ConversationAgentTurnStatus::Failed);
            assert_eq!(first.len(), 1);
        } else {
            assert_eq!(
                result.status,
                ConversationAgentTurnStatus::Completed,
                "{transport:?}: {result:?}"
            );
            assert_eq!(first.len(), 3);
            assert!(first[1].at.duration_since(first[0].at) >= Duration::from_millis(500));
            assert!(first[2].at.duration_since(first[1].at) >= Duration::from_millis(1000));
            assert!(
                app.message_bodies(&chat)
                    .await
                    .iter()
                    .all(|body| !body.contains("HTTP 503"))
            );
        }
        assert!(first.iter().all(|attempt| attempt.model.as_deref() == Some(A)));
        if transport == Transport::Acp {
            assert!(first.iter().all(|attempt| attempt.process == first[0].process));
        }
        app.assert_seed(&chat, A, false).await;

        if transport == Transport::Acp {
            for rejected in [INVALID, UNKNOWN_503_MODEL] {
                let err = app
                    .request_error(
                        "PUT",
                        &format!("/api/conversations/{chat}/config-options/model"),
                        json!({"value":rejected}),
                        StatusCode::BAD_REQUEST,
                    )
                    .await;
                assert_eq!(err["code"], "USER_LLM_PROVIDER_MODEL_NOT_FOUND");
            }
            app.fixture.queue(&chat, [Reply::Success]);
            assert_eq!(
                app.turn(&chat, Default::default()).await.status,
                ConversationAgentTurnStatus::Completed
            );
            assert_eq!(app.fixture.prompts(&chat)[0].model.as_deref(), Some(A));
            app.assert_seed(&chat, A, false).await;
        }

        let model = app
            .request(
                "PUT",
                &format!("/api/conversations/{chat}/config-options/model"),
                json!({"value":B}),
                StatusCode::OK,
            )
            .await;
        assert!(matches!(
            model["confirmation"].as_str(),
            Some("observed" | "pending_next_turn")
        ));
        app.fixture.queue(&chat, [Reply::Success, Reply::Success]);
        assert_eq!(
            app.turn(&chat, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        app.services.worker_task_manager.kill_and_wait(&chat, None).await;
        assert_eq!(
            app.turn(&chat, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        assert!(
            app.fixture
                .prompts(&chat)
                .iter()
                .all(|attempt| attempt.model.as_deref() == Some(B))
        );
        app.assert_seed(&chat, B, true).await;
        let records = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        let requested = format!("requested_model=Some(\"{B}\")");
        let (verification, actual) = match transport {
            Transport::Acp => ("model_verification=Unverified", "actual_model=None".to_owned()),
            Transport::Legacy => ("model_verification=Verified", format!("actual_model=Some(\"{B}\")")),
        };
        assert!(
            records
                .lines()
                .any(|record| record.contains(&requested) && record.contains(verification) && record.contains(&actual)),
            "missing per-turn model evidence for {transport:?}"
        );
    }
}

async fn stored_anchor(app: &TestApp, conversation: &str) -> String {
    sqlx::query_scalar("SELECT session_id FROM acp_session WHERE conversation_id=?")
        .bind(conversation)
        .fetch_one(app.services.database.pool())
        .await
        .unwrap()
}

async fn assert_idle_resume(app: &TestApp, conversation: &str, anchor: &str) {
    let prompts = app.fixture.prompts(conversation);
    assert_eq!(prompts.len(), 2);
    assert_ne!(prompts[1].process, prompts[0].process);
    let opens = app.fixture.acp_opens(conversation);
    assert_eq!(opens.len(), 2);
    assert_eq!(opens[0].process, prompts[0].process);
    assert_eq!(opens[0].method, "session/new");
    assert_eq!(opens[0].anchor, None);
    assert_eq!(opens[1].process, prompts[1].process);
    assert_eq!(opens[1].method, "session/resume");
    assert_eq!(opens[1].anchor.as_deref(), Some(anchor));
    assert!(opens[1].at <= prompts[1].at, "resume must precede the new prompt");
    assert_eq!(stored_anchor(app, conversation).await, anchor);
    assert_eq!(
        app.message_bodies(conversation)
            .await
            .iter()
            .filter(|body| body.contains(REPLY))
            .count(),
        2
    );
    let failure_tips: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE conversation_id=? AND type='tips' AND json_extract(content, '$.type') = 'error'",
    )
    .bind(conversation)
    .fetch_one(app.services.database.pool())
    .await
    .unwrap();
    assert_eq!(failure_tips, 0);
}

#[tokio::test]
async fn antigravity_chat_resumes_on_next_send_after_idle_acp_exit() {
    let app = TestApp::new(Transport::Acp).await;
    let chat = app.chat(Some(A)).await;
    let detached = app.fixture.observe_next_detach(&chat);

    assert_eq!(
        app.turn(&chat, Default::default()).await.status,
        ConversationAgentTurnStatus::Completed
    );
    let anchor = stored_anchor(&app, &chat).await;
    assert_eq!(app.fixture.prompts(&chat).len(), 1);

    app.fixture.exit_acp_peer(&chat);
    timeout(WAIT, detached)
        .await
        .expect("the old peer must detach")
        .unwrap();
    let second = app.turn(&chat, Default::default()).await;
    assert_eq!(
        second.status,
        ConversationAgentTurnStatus::Completed,
        "next send after idle exit: {second:?}"
    );
    assert_idle_resume(&app, &chat, &anchor).await;
}

#[tokio::test]
async fn antigravity_team_lead_resumes_through_mailbox_after_idle_acp_exit() {
    let app = TestApp::new(Transport::Acp).await;
    let team = app
        .request(
            "POST",
            "/api/teams",
            json!({"name":"Fixture team","agents":[{"name":"Lead","role":"lead","model":A,"assistant_id":ASSISTANT}]}),
            StatusCode::CREATED,
        )
        .await;
    let team_id = team["id"].as_str().unwrap();
    let lead = &team["assistants"][0];
    let slot = lead["slot_id"].as_str().unwrap();
    let conversation = lead["conversation_id"].as_str().unwrap();
    let detached = app.fixture.observe_next_detach(conversation);
    let messages = format!("/api/teams/{team_id}/agents/{slot}/messages");
    let send_and_wait = async |prompt: &'static str, replies: usize| {
        app.request("POST", &messages, json!({"content":prompt}), StatusCode::OK)
            .await;
        timeout(WAIT, async {
            loop {
                let mailbox = app.team.list_team_mailbox(&app.user_id, team_id, 100).await.unwrap();
                if mailbox
                    .iter()
                    .any(|message| message.to_agent_id == slot && message.content == prompt && message.read)
                    && app
                        .message_bodies(conversation)
                        .await
                        .iter()
                        .filter(|body| body.contains(REPLY))
                        .count()
                        == replies
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("lead mailbox must settle with its persisted reply");
    };

    send_and_wait("Synthetic first mailbox turn", 1).await;
    let anchor = stored_anchor(&app, conversation).await;
    assert_eq!(app.fixture.prompts(conversation).len(), 1);
    app.fixture.exit_acp_peer(conversation);
    timeout(WAIT, detached)
        .await
        .expect("the old lead peer must detach")
        .unwrap();

    send_and_wait("Synthetic second mailbox turn", 2).await;
    assert_idle_resume(&app, conversation, &anchor).await;
    app.team.stop_session(&app.user_id, team_id).await.unwrap();
}

#[tokio::test]
async fn antigravity_chat_blocks_unsafe_replays_and_rejects_a_missing_explicit_model() {
    for transport in TRANSPORTS {
        let app = TestApp::new(transport).await;
        let chat = app.chat(Some(A)).await;
        let replies = [
            Reply::TextThen503,
            Reply::ToolThen503,
            Reply::UnknownAttempts,
            Reply::EarlyExit,
            Reply::AuthFailure,
            Reply::UnknownModelWith503,
            Reply::ModelRejectedWith503,
        ];
        let acp_only = if transport == Transport::Acp {
            vec![Reply::PlanThen503, Reply::AutoApprovedPermissionThen503]
        } else {
            Vec::new()
        };
        for reply in replies.into_iter().chain(acp_only) {
            let turn_chat = if matches!(reply, Reply::ModelRejectedWith503) {
                app.chat(Some(A)).await
            } else {
                chat.clone()
            };
            app.fixture.queue(&turn_chat, [reply]);
            let result = app.turn(&turn_chat, Default::default()).await;
            assert_eq!(
                result.status,
                ConversationAgentTurnStatus::Failed,
                "{transport:?} {reply:?}: {result:?}"
            );
            assert!(result.delivery_attempts.stop_delivery_replay);
            assert_eq!(app.fixture.prompts(&turn_chat).len(), 1, "{transport:?}: {reply:?}");
            if matches!(reply, Reply::ModelRejectedWith503) {
                assert!(
                    app.message_bodies(&turn_chat)
                        .await
                        .iter()
                        .any(|body| body.contains("USER_LLM_PROVIDER_MODEL_NOT_FOUND")),
                    "{transport:?} ModelRejectedWith503 must report USER_LLM_PROVIDER_MODEL_NOT_FOUND"
                );
            }
            app.assert_seed(&turn_chat, A, false).await;
        }
        for rejected_seed in [INVALID, UNKNOWN_503_MODEL] {
            let invalid = app.chat(Some(rejected_seed)).await;
            for _ in 0..2 {
                let result = app.turn(&invalid, Default::default()).await;
                assert_eq!(result.status, ConversationAgentTurnStatus::Failed);
                app.assert_seed(&invalid, rejected_seed, false).await;
            }
            assert!(
                app.message_bodies(&invalid)
                    .await
                    .iter()
                    .any(|body| body.contains("USER_LLM_PROVIDER_MODEL_NOT_FOUND")),
                "{transport:?} {rejected_seed} must report USER_LLM_PROVIDER_MODEL_NOT_FOUND"
            );
            if transport == Transport::Acp {
                assert!(app.fixture.prompts(&invalid).is_empty());
                assert_eq!(
                    app.fixture.scripts.lock().unwrap()[&invalid].model_requests,
                    [rejected_seed, rejected_seed]
                );
            } else {
                assert_eq!(app.fixture.prompts(&invalid).len(), 2);
            }
        }
        if transport == Transport::Legacy {
            for reply in [Reply::MissingModelSuccess, Reply::MissingModelTool, Reply::WrongModel] {
                let refused = app.chat(Some(A)).await;
                app.fixture.queue(&refused, [reply]);
                assert_eq!(
                    app.turn(&refused, Default::default()).await.status,
                    ConversationAgentTurnStatus::Failed
                );
                let bodies = app.message_bodies(&refused).await;
                assert!(
                    bodies
                        .iter()
                        .any(|body| body.contains("USER_LLM_PROVIDER_MODEL_NOT_FOUND"))
                );
                assert!(bodies.iter().all(|body| !body.contains(REPLY)
                    && !body.contains("Synthetic partial reply")
                    && !body.contains("step-1")));
            }
        }
    }
}

#[tokio::test]
async fn antigravity_empty_and_placeholder_seeds_send_without_selecting_a_model() {
    for transport in TRANSPORTS {
        let app = TestApp::new(transport).await;
        for seed in [None, Some(""), Some("  "), Some(" default ")] {
            let chat = app.chat(seed).await;
            assert_eq!(
                app.turn(&chat, Default::default()).await.status,
                ConversationAgentTurnStatus::Completed
            );
            let scripts = app.fixture.scripts.lock().unwrap();
            let script = &scripts[&chat];
            assert!(script.model_requests.is_empty());
            assert_eq!(script.prompts.len(), 1);
            let actual_default = (transport == Transport::Acp).then_some(TEMP_MODEL);
            assert_eq!(script.prompts[0].model.as_deref(), actual_default);
        }
    }
}

#[tokio::test]
async fn antigravity_mailbox_counts_inner_attempts_and_pauses_without_changing_the_slot() {
    for transport in TRANSPORTS {
        let app = TestApp::new(transport).await;
        let team = app
            .request(
                "POST",
                "/api/teams",
                json!({"name":"Fixture team","agents":[
                    {"name":"Lead","role":"lead","model":A,"assistant_id":ASSISTANT},
                    {"name":"Worker","role":"teammate","model":A,"assistant_id":ASSISTANT}
                ]}),
                StatusCode::CREATED,
            )
            .await;
        let team_id = team["id"].as_str().unwrap();
        let worker = &team["assistants"][1];
        let slot = worker["slot_id"].as_str().unwrap();
        let conversation = worker["conversation_id"].as_str().unwrap();
        let prompt = "Synthetic mailbox work";
        let first_inner_attempts = if retry_disabled() { 1 } else { 2 };
        app.fixture.queue(
            conversation,
            [Reply::Unavailable(first_inner_attempts), Reply::Unavailable(1)],
        );
        app.request(
            "POST",
            &format!("/api/teams/{team_id}/agents/{slot}/messages"),
            json!({"content":prompt}),
            StatusCode::OK,
        )
        .await;

        timeout(WAIT, async {
            loop {
                let mailbox = app.team.list_team_mailbox(&app.user_id, team_id, 100).await.unwrap();
                if mailbox
                    .iter()
                    .any(|message| message.to_agent_id == slot && message.content == prompt && message.read)
                    && mailbox
                        .iter()
                        .any(|message| message.summary.as_deref() == Some("Delivery stopped"))
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("mailbox must settle and notify its lead");
        let traces = app.fixture.prompts(conversation);
        assert_eq!(traces.len(), if retry_disabled() { 1 } else { 2 }, "{transport:?}");
        assert!(traces.iter().all(|attempt| attempt.model.as_deref() == Some(A)));
        if transport == Transport::Acp {
            assert!(traces.iter().all(|attempt| attempt.process == traces[0].process));
        }
        let status = app
            .request(
                "GET",
                &format!("/api/teams/{team_id}/run-state"),
                Value::Null,
                StatusCode::OK,
            )
            .await;
        assert!(
            status["slot_work"]
                .as_array()
                .unwrap()
                .iter()
                .any(|work| work["slot_id"] == slot && work["state"] == "paused"),
            "{status}"
        );
        app.assert_seed(conversation, A, false).await;
        let loaded = app
            .request("GET", &format!("/api/teams/{team_id}"), Value::Null, StatusCode::OK)
            .await;
        assert_eq!(loaded["assistants"][1]["model"], A);
        app.team.stop_session(&app.user_id, team_id).await.unwrap();

        // Simulate an older runtime observation and snapshot while retaining
        // the user's explicit roster choice across a team restart.
        sqlx::query("UPDATE conversations SET extra=json_set(extra,'$.current_model_id',?) WHERE id=?")
            .bind(TEMP_MODEL)
            .bind(conversation)
            .execute(app.services.database.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE conversation_assistant_snapshots SET resolved_model_id=? WHERE conversation_id=?")
            .bind(TEMP_MODEL)
            .bind(conversation)
            .execute(app.services.database.pool())
            .await
            .unwrap();
        app.team.ensure_session(&app.user_id, team_id).await.unwrap();
        app.assert_seed(conversation, A, false).await;
        app.fixture.queue(conversation, [Reply::Success]);
        assert_eq!(
            app.turn(conversation, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        assert_eq!(app.fixture.prompts(conversation)[0].model.as_deref(), Some(A));

        app.fixture.queue(conversation, [Reply::InvalidModel]);
        assert_eq!(
            app.turn(conversation, Default::default()).await.status,
            ConversationAgentTurnStatus::Failed
        );
        assert_eq!(app.fixture.prompts(conversation).len(), 1);
        app.assert_seed(conversation, A, false).await;
        let loaded = app
            .request("GET", &format!("/api/teams/{team_id}"), Value::Null, StatusCode::OK)
            .await;
        assert_eq!(loaded["assistants"][1]["model"], A);

        if transport == Transport::Acp {
            let patch_err = app
                .request_error(
                    "PATCH",
                    &format!("/api/teams/{team_id}/agents/{slot}/model"),
                    json!({"model_id":INVALID}),
                    StatusCode::BAD_REQUEST,
                )
                .await;
            assert_eq!(patch_err["code"], "USER_LLM_PROVIDER_MODEL_NOT_FOUND");
            let put_err = app
                .request_error(
                    "PUT",
                    &format!("/api/teams/{team_id}/conversations/{conversation}/config-options/model"),
                    json!({"value":UNKNOWN_503_MODEL}),
                    StatusCode::BAD_REQUEST,
                )
                .await;
            assert_eq!(put_err["code"], "USER_LLM_PROVIDER_MODEL_NOT_FOUND");
            app.assert_seed(conversation, A, false).await;
        }

        app.request(
            "PATCH",
            &format!("/api/teams/{team_id}/agents/{slot}/model"),
            json!({"model_id":B}),
            StatusCode::OK,
        )
        .await;
        app.assert_seed(conversation, B, true).await;
        app.fixture.queue(conversation, [Reply::Success, Reply::Success]);
        assert_eq!(
            app.turn(conversation, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        app.team.stop_session(&app.user_id, team_id).await.unwrap();
        app.team.ensure_session(&app.user_id, team_id).await.unwrap();
        assert_eq!(
            app.turn(conversation, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        assert!(
            app.fixture
                .prompts(conversation)
                .iter()
                .all(|attempt| attempt.model.as_deref() == Some(B))
        );
        app.assert_seed(conversation, B, true).await;
        let snapshot: String = sqlx::query_scalar(
            "SELECT resolved_model_id FROM conversation_assistant_snapshots WHERE conversation_id=?",
        )
        .bind(conversation)
        .fetch_one(app.services.database.pool())
        .await
        .unwrap();
        assert_eq!(snapshot, B);

        let response = app
            .request(
                "PUT",
                &format!("/api/teams/{team_id}/conversations/{conversation}/config-options/model"),
                json!({"value":A}),
                StatusCode::OK,
            )
            .await;
        assert!(matches!(
            response["confirmation"].as_str(),
            Some("observed" | "pending_next_turn")
        ));
        app.assert_seed(conversation, A, true).await;
        let loaded = app
            .request("GET", &format!("/api/teams/{team_id}"), Value::Null, StatusCode::OK)
            .await;
        assert_eq!(loaded["assistants"][1]["model"], A);
        app.team.stop_session(&app.user_id, team_id).await.unwrap();
    }
}

#[tokio::test]
async fn antigravity_upgrade_single_chat_whitespace_seed_and_unselected_default_drift() {
    for transport in TRANSPORTS {
        let app = TestApp::new(transport).await;

        // 1. Whitespace-padded explicit seeds and interactive switches normalize cleanly (`🔴 D`).
        let padded_seed = format!("  {A}  ");
        let padded_chat = app.chat(Some(&padded_seed)).await;
        app.fixture.queue(&padded_chat, [Reply::Success]);
        assert_eq!(
            app.turn(&padded_chat, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        assert_eq!(app.fixture.prompts(&padded_chat)[0].model.as_deref(), Some(A));

        let padded_switch = format!("  {B}  ");
        app.request(
            "PUT",
            &format!("/api/conversations/{padded_chat}/config-options/model"),
            json!({"value":padded_switch}),
            StatusCode::OK,
        )
        .await;
        app.assert_seed(&padded_chat, B, true).await;
        app.services.worker_task_manager.kill_and_wait(&padded_chat, None).await;
        app.fixture.queue(&padded_chat, [Reply::Success]);
        assert_eq!(
            app.turn(&padded_chat, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        assert_eq!(app.fixture.prompts(&padded_chat)[0].model.as_deref(), Some(B));

        // 2. Parent-version (`v2.2.2` / `0a7d30dd`) standalone single-chat SQLite shape:
        //    `conversations.extra.current_model_id = A`, `assistant_snapshot.resolved_model_id = B`,
        //    `acp_session.runtime.current_model_id = B`, NO `config_selections.model` (`🔴 B`).
        let upgraded = app
            .request(
                "POST",
                "/api/conversations",
                json!({
                    "type": "antigravity",
                    "name": "Upgraded Standalone Chat",
                    "extra": {
                        "agent_id": AGENT_ID,
                        "backend": "antigravity",
                        "preset_assistant_id": ASSISTANT,
                        "current_model_id": A
                    }
                }),
                StatusCode::CREATED,
            )
            .await["id"]
            .as_str()
            .unwrap()
            .to_owned();
        sqlx::query("UPDATE conversation_assistant_snapshots SET resolved_model_id=? WHERE conversation_id=?")
            .bind(B)
            .bind(&upgraded)
            .execute(app.services.database.pool())
            .await
            .unwrap();
        sqlx::query(
            "UPDATE acp_session SET session_config=json_set(COALESCE(session_config,'{}'),'$.runtime',json_object('current_model_id',?)) WHERE conversation_id=?",
        )
        .bind(B)
        .bind(&upgraded)
        .execute(app.services.database.pool())
        .await
        .unwrap();
        app.fixture.queue(&upgraded, [Reply::Success]);
        assert_eq!(
            app.turn(&upgraded, Default::default()).await.status,
            ConversationAgentTurnStatus::Completed
        );
        assert_eq!(app.fixture.prompts(&upgraded)[0].model.as_deref(), Some(B));

        // 3. Unselected ACP default model drift during 503 retry (`🔴 E`):
        //    if the server default model stays `TEMP_MODEL`, retry proceeds normally;
        //    if `config_option_update` drifts the default model to `B` after Attempt 1,
        //    auto-retry halts immediately without polluting `extra` or `config_selections`.
        if transport == Transport::Acp {
            let unselected_ok = app.chat(None).await;
            app.fixture
                .queue(&unselected_ok, [Reply::Unavailable(1), Reply::Success]);
            let ok_outcome = app.turn(&unselected_ok, Default::default()).await;
            if retry_disabled() {
                assert_eq!(ok_outcome.status, ConversationAgentTurnStatus::Failed);
                assert_eq!(app.fixture.prompts(&unselected_ok).len(), 1);
            } else {
                assert_eq!(ok_outcome.status, ConversationAgentTurnStatus::Completed);
                assert_eq!(app.fixture.prompts(&unselected_ok).len(), 2);
                assert!(
                    app.fixture
                        .prompts(&unselected_ok)
                        .iter()
                        .all(|p| p.model.as_deref() == Some(TEMP_MODEL))
                );
            }

            let unselected_drift = app.chat(None).await;
            app.fixture
                .queue(&unselected_drift, [Reply::DefaultDrift503, Reply::Success]);
            let drift_outcome = app.turn(&unselected_drift, Default::default()).await;
            assert_eq!(drift_outcome.status, ConversationAgentTurnStatus::Failed);
            assert!(drift_outcome.delivery_attempts.stop_delivery_replay);
            assert_eq!(app.fixture.prompts(&unselected_drift).len(), 1);
            let seed: Option<String> =
                sqlx::query_scalar("SELECT json_extract(extra,'$.current_model_id') FROM conversations WHERE id=?")
                    .bind(&unselected_drift)
                    .fetch_one(app.services.database.pool())
                    .await
                    .unwrap();
            assert_eq!(seed, None);
            let explicit_sel: Option<String> = sqlx::query_scalar(
                "SELECT json_extract(session_config,'$.runtime.config_selections.model') FROM acp_session WHERE conversation_id=?",
            )
            .bind(&unselected_drift)
            .fetch_one(app.services.database.pool())
            .await
            .unwrap();
            assert_eq!(explicit_sel, None);
        }
    }
}
