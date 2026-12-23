//! Local, in-process HTTP and SQLite acceptance with a scripted session backend.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aionui_ai_agent::session_agent::{SessionAgentTask, SessionAnchorOrigin};
use aionui_ai_agent::task_manager::AgentFactory;
use aionui_ai_agent::{AgentError, AgentInstance, IWorkerTaskManager, RuntimeTokenScope, WorkerTaskManagerImpl};
use aionui_app::{AppConfig, AppServices, IdentityMode, build_module_states, create_router_with_states};
use aionui_common::{AgentKillReason, AgentType, CommandSpec};
use aionui_conversation::runtime_state::ConversationRuntimeStateService;
use aionui_db::models::UpsertConversationAssistantSnapshotParams;
use aionui_db::{
    AcpAnchorControl, AcpAnchorWrite, CreateAcpSessionParams, IAcpSessionRepository, SqliteAcpSessionRepository,
    lock_acp_session_anchor,
};
use aionui_process::{ManagedProcess, ProcessError, Spawner};
use aionui_session::{
    Admission, BackendError, Capabilities, Command, CommandReceipt, SessionBackend, SessionEnvelope, SessionEvent,
    ToolResultContent, TurnOutcome,
};
use aionui_session_message::drainer::{DeliveryOutcome, DeliverySink};
use aionui_session_message::queue::PendingDelivery;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tower::ServiceExt;

#[path = "cases/team_context_reset.rs"]
mod team_context_reset_cases;

const WAIT: Duration = Duration::from_secs(15);
const APP_TEST_TIMEOUT: Duration = Duration::from_secs(60);
const LOCAL_USER: &str = "system_default_user";
const OLD_ID: &str = "original-session";

struct VersionProbe(&'static str);

#[async_trait::async_trait]
impl Spawner for VersionProbe {
    async fn spawn(
        &self,
        spec: CommandSpec,
        _extra_env: &[(String, String)],
        _owner_tag: &str,
    ) -> Result<Arc<ManagedProcess>, ProcessError> {
        assert_eq!(spec.args, ["--version"]);
        let line = format!("echo {}", self.0);
        let (command, args) = if cfg!(windows) {
            ("cmd.exe", vec!["/d".into(), "/c".into(), line])
        } else {
            ("sh", vec!["-c".into(), line])
        };
        ManagedProcess::spawn(
            CommandSpec {
                command: command.into(),
                args,
                ..Default::default()
            },
            &[],
        )
        .await
        .map(Arc::new)
    }
}

enum Reply {
    Text,
    Confirmation(String),
    CompactThenText(usize),
    Read(PathBuf),
    Deny(PathBuf),
    Change(PathBuf),
    CancelAfterRead(PathBuf),
    Disconnect,
    Pause(Option<PathBuf>, oneshot::Sender<()>, oneshot::Receiver<()>),
}

struct TeamBuild {
    token: Option<String>,
    mcp: Option<aionui_api_types::TeamMcpStdioConfig>,
}

#[derive(Default)]
struct Script {
    fail_next_build: AtomicBool,
    team_builds: Mutex<std::collections::HashMap<String, TeamBuild>>,
    corrupt_rule_on_build: Mutex<Option<PathBuf>>,
    replies: Mutex<VecDeque<Reply>>,
    replies_by_conv: Mutex<std::collections::HashMap<String, VecDeque<Reply>>>,
    senders_by_conv: Mutex<std::collections::HashMap<String, mpsc::UnboundedSender<SessionEnvelope>>>,
    prompts: Mutex<Vec<(String, String)>>,
    builds: Mutex<Vec<(Option<String>, Option<String>)>>,
    modes: Mutex<Vec<String>>,
    team_build_pause: Mutex<Option<TeamBuildPause>>,
}

struct TeamBuildPause {
    conversation_id: String,
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

struct ScriptedBackend {
    conversation_id: String,
    initial_id: Option<String>,
    session_id: String,
    script: Arc<Script>,
    sender: mpsc::UnboundedSender<SessionEnvelope>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<SessionEnvelope>>>,
}

impl ScriptedBackend {
    fn new(conversation_id: String, initial_id: Option<String>, session_id: String, script: Arc<Script>) -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        script
            .senders_by_conv
            .lock()
            .unwrap()
            .insert(conversation_id.clone(), sender.clone());
        Self {
            conversation_id,
            initial_id,
            session_id,
            script,
            sender,
            receiver: Mutex::new(Some(receiver)),
        }
    }

    fn emit(&self, event: SessionEvent) {
        self.sender
            .send(SessionEnvelope {
                session_id: self.conversation_id.clone(),
                turn_gen: 1,
                event,
            })
            .unwrap();
    }

    fn read_file(&self, path: &Path, deny: bool, change: bool) {
        self.emit(SessionEvent::ToolCall {
            tool_use_id: "file-read".into(),
            name: "Read file".into(),
            // Completion locations provide the only path in this fixture.
            input: Value::Null,
            subagent: Default::default(),
            parent_tool_use_id: None,
        });
        let output = if deny {
            "permission denied".to_owned()
        } else {
            std::fs::read_to_string(path).unwrap()
        };
        if change {
            std::fs::write(path, "different file contents").unwrap();
        }
        self.emit(SessionEvent::ToolResult {
            tool_use_id: "file-read".into(),
            is_error: deny,
            content: vec![
                ToolResultContent::Text(output),
                ToolResultContent::FilePath {
                    path: path.to_string_lossy().into_owned(),
                    mime: None,
                    old_text: None,
                    new_text: None,
                },
            ],
            parent_tool_use_id: None,
        });
    }
}

#[async_trait::async_trait]
impl SessionBackend for ScriptedBackend {
    fn events(&self) -> futures_util::stream::BoxStream<'static, SessionEnvelope> {
        let rx = self.receiver.lock().unwrap().take().unwrap();
        stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|frame| (frame, rx)) }).boxed()
    }

    fn current_backend_session_id(&self) -> Option<String> {
        self.initial_id.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_midturn_delivery: true,
            slash_commands: vec![aionui_session::SlashCommandInfo {
                name: "compact".into(),
                description: Some("Compact conversation history".into()),
            }],
            ..Default::default()
        }
    }

    async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
        match command {
            Command::Send { content, .. } => {
                let prompt = content
                    .into_iter()
                    .filter_map(|block| match block {
                        aionui_session::ContentBlock::Text(text) => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.script
                    .prompts
                    .lock()
                    .unwrap()
                    .push((self.session_id.clone(), prompt));
                self.emit(SessionEvent::TurnStarted { epoch: 1 });
                self.emit(SessionEvent::BackendBound {
                    backend_session_id: Some(self.session_id.clone()),
                });
                let reply = self
                    .script
                    .replies_by_conv
                    .lock()
                    .unwrap()
                    .get_mut(&self.conversation_id)
                    .and_then(VecDeque::pop_front)
                    .or_else(|| self.script.replies.lock().unwrap().pop_front())
                    .unwrap_or(Reply::Text);
                let cancelled = matches!(reply, Reply::CancelAfterRead(_));
                match reply {
                    Reply::Text => self.emit(SessionEvent::MessageDelta {
                        item_id: "reply".into(),
                        text: "I read the handoff.".into(),
                    }),
                    Reply::Confirmation(line) => self.emit(SessionEvent::MessageDelta {
                        item_id: "reply".into(),
                        text: format!("HANDOFF_CONFIRMATION: {}", json!(line)),
                    }),
                    Reply::CompactThenText(count) => {
                        for _ in 0..count {
                            self.emit(SessionEvent::ContextCompacted {
                                trigger: Some("auto".into()),
                                pre_tokens: Some(150_000),
                                post_tokens: Some(20_000),
                            });
                        }
                        self.emit(SessionEvent::MessageDelta {
                            item_id: "reply".into(),
                            text: "Compaction turn finished.".into(),
                        });
                    }
                    Reply::Read(path) | Reply::CancelAfterRead(path) => self.read_file(&path, false, false),
                    Reply::Deny(path) => self.read_file(&path, true, false),
                    Reply::Change(path) => self.read_file(&path, false, true),
                    Reply::Disconnect => {
                        self.emit(SessionEvent::Detached {
                            exit: None,
                            redacted_summary: None,
                        });
                        return Ok(CommandReceipt {
                            accepted: true,
                            admission: Admission::Started,
                            turn_gen: 1,
                        });
                    }
                    Reply::Pause(path, entered, release) => {
                        entered.send(()).unwrap();
                        timeout(WAIT, release).await.unwrap().unwrap();
                        if let Some(path) = path {
                            self.read_file(&path, false, false);
                        }
                    }
                }
                self.emit(SessionEvent::SessionTitle {
                    title: "New session title".into(),
                });
                self.emit(SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: "done".into(),
                    epoch: 1,
                    outcome: if cancelled {
                        TurnOutcome::Cancelled {
                            reason: aionui_session::CancelReason::ToolDenyChain,
                        }
                    } else {
                        TurnOutcome::EndTurn
                    },
                });
            }
            Command::SetMode { mode } => self.script.modes.lock().unwrap().push(mode),
            _ => {}
        }
        Ok(CommandReceipt {
            accepted: true,
            admission: Admission::Started,
            turn_gen: 1,
        })
    }
}

struct App {
    team: Arc<aionui_team::TeamSessionService>,
    services: AppServices,
    router: axum::Router,
    script: Arc<Script>,
    anchors: Arc<SqliteAcpSessionRepository>,
    probe: Arc<dyn Spawner>,
    dir: tempfile::TempDir,
}

impl App {
    async fn new(mode: IdentityMode, legacy: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = AppConfig {
            identity_mode: mode,
            data_dir: dir.path().join("aionui"),
            work_dir: dir.path().join("work"),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.work_dir).unwrap();
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let database = aionui_db::init_database_memory().await.unwrap();
        // Keep bootstrap discovery offline and independent of the host's installed agents.
        sqlx::query("UPDATE agent_metadata SET enabled = 0, command = NULL")
            .execute(database.pool())
            .await
            .unwrap();
        let anchors = Arc::new(SqliteAcpSessionRepository::new(database.pool().clone()));
        let script = Arc::new(Script::default());
        let manager = worker(script.clone(), anchors.clone(), legacy);
        let probe: Arc<dyn Spawner> = Arc::new(VersionProbe(if legacy { "1.1.13" } else { "1.5.8" }));
        let services = AppServices::from_config(database, &config)
            .await
            .unwrap()
            .with_worker_task_manager(manager)
            .with_session_spawner(probe.clone());
        let (states, _) = build_module_states(&services).await.unwrap();
        let team = states.team.service.clone();
        let router = create_router_with_states(&services, states);
        Self {
            team,
            services,
            router,
            script,
            anchors,
            probe,
            dir,
        }
    }

    async fn rebuilt_router(&self) -> axum::Router {
        let (mut states, _) = build_module_states(&self.services).await.unwrap();
        states.conversation.service = states
            .conversation
            .service
            .with_session_spawner(self.probe.clone())
            .with_runtime_state(Arc::new(ConversationRuntimeStateService::default()));
        create_router_with_states(&self.services, states)
    }

    async fn seed(&self, user: &str, id: &str, kind: &str, extra: Value) {
        sqlx::query("INSERT INTO conversations (id, user_id, name, type, extra, status, created_at, updated_at) VALUES (?, ?, 'Original title', ?, ?, 'finished', 1, 1)")
            .bind(id).bind(user).bind(kind).bind(extra.to_string())
            .execute(self.services.database.pool()).await.unwrap();
        if kind == "antigravity" {
            self.anchors
                .create(&CreateAcpSessionParams {
                    user_id: user,
                    conversation_id: id,
                    agent_source: "builtin",
                    agent_id: "antigravity",
                })
                .await
                .unwrap();
            assert!(self.anchors.update_session_id_for_user(user, id, OLD_ID).await.unwrap());
        }
    }

    async fn anchor(&self, user: &str, id: &str) -> aionui_db::models::AcpSessionRow {
        self.anchors.get_for_user(user, id).await.unwrap().unwrap()
    }

    fn file(&self, root: &Path, leaf: &str) -> PathBuf {
        let path = root.join(leaf);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "original handoff").unwrap();
        path
    }
}

fn worker(script: Arc<Script>, repo: Arc<SqliteAcpSessionRepository>, legacy: bool) -> Arc<dyn IWorkerTaskManager> {
    let factory: AgentFactory = Arc::new(move |options| {
        let script = script.clone();
        let repo = repo.clone();
        Box::pin(async move {
            let build_pause = {
                let mut pause = script.team_build_pause.lock().unwrap();
                if pause
                    .as_ref()
                    .is_some_and(|pause| pause.conversation_id == options.conversation_id())
                {
                    pause.take()
                } else {
                    None
                }
            };
            if let Some(pause) = build_pause {
                pause.entered.send(()).unwrap();
                timeout(WAIT, pause.release).await.unwrap().unwrap();
            }
            if script.fail_next_build.swap(false, Ordering::Relaxed) {
                return Err(AgentError::BadGateway("test attach failure".into()));
            }
            if let Some(rule) = script.corrupt_rule_on_build.lock().unwrap().take() {
                std::fs::write(rule, [0xff, 0xfe, 0x80]).unwrap();
            }
            let id = options.conversation_id().to_owned();
            match &options.context.kind {
                aionui_ai_agent::AgentSessionKind::Antigravity(ctx) => {
                    if options.context.team.is_some() {
                        let token = options
                            .context
                            .runtime_env
                            .iter()
                            .find(|(key, _)| key == "AIONUI_RUNTIME_TOKEN")
                            .map(|(_, value)| value.clone());
                        script.team_builds.lock().unwrap().insert(
                            id.clone(),
                            TeamBuild {
                                token,
                                mcp: ctx.config.team_mcp_stdio_config.clone(),
                            },
                        );
                    }
                    let ticket = options.context.anchor_ticket().unwrap().clone();
                    let resume = ticket.expected_prev_session_id.clone();
                    let sid = resume.clone().unwrap_or_else(|| {
                        if ticket.anchor_epoch > 0 && ticket.request_id.is_none() {
                            format!("{id}-healed-{}", ticket.anchor_epoch)
                        } else {
                            format!("{id}-epoch-{}", ticket.anchor_epoch)
                        }
                    });
                    let initial_id = if legacy { resume.clone() } else { Some(sid.clone()) };
                    let mode = ctx
                        .session_snapshot
                        .as_ref()
                        .and_then(|snap| snap.current_mode_id.as_ref())
                        .map(ToString::to_string);
                    script.builds.lock().unwrap().push((resume.clone(), mode));
                    let backend = Arc::new(ScriptedBackend::new(id.clone(), initial_id, sid, script));
                    Ok(AgentInstance::Session(SessionAgentTask::new_with_preload_and_origin(
                        AgentType::Antigravity,
                        id,
                        options.context.conversation.user_id,
                        options.context.workspace.path,
                        backend,
                        Some(repo),
                        &Default::default(),
                        None,
                        None,
                        SessionAnchorOrigin::Captured {
                            requires_first_turn: legacy && resume.is_none(),
                            resume_session_id: resume,
                            ticket,
                        },
                    )))
                }
                aionui_ai_agent::AgentSessionKind::Aionrs(ctx) => {
                    let ticket = ctx.anchor_ticket.clone().unwrap_or_default();
                    let sid = format!("aionrs:{id}:e{}", ticket.anchor_epoch);
                    script
                        .builds
                        .lock()
                        .unwrap()
                        .push((ticket.expected_prev_session_id.clone(), ctx.config.session_mode.clone()));
                    let backend = Arc::new(ScriptedBackend::new(id.clone(), Some(sid.clone()), sid, script));
                    Ok(AgentInstance::Session(SessionAgentTask::new_with_preload_and_origin(
                        AgentType::Aionrs,
                        id,
                        options.context.conversation.user_id,
                        options.context.workspace.path,
                        backend,
                        None,
                        &Default::default(),
                        None,
                        None,
                        SessionAnchorOrigin::Captured {
                            requires_first_turn: false,
                            resume_session_id: None,
                            ticket,
                        },
                    )))
                }
                _ => panic!("expected Antigravity or Aionrs"),
            }
        })
    });
    Arc::new(WorkerTaskManagerImpl::new(factory))
}

fn request(method: &str, path: &str, body: &str, bearer: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("x-csrf-token", "test-csrf")
        .header("cookie", "aionui-csrf-token=test-csrf");
    if let Some(bearer) = bearer {
        builder = builder.header("authorization", format!("Bearer {bearer}"));
    }
    if !body.is_empty() {
        builder = builder.header("content-type", "application/json");
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}

async fn assert_response(router: &axum::Router, request: Request<Body>, status: StatusCode) -> Value {
    timeout(WAIT, async {
        let response = router.clone().oneshot(request).await.unwrap();
        let actual = response.status();
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(actual, status, "{json}");
        json
    })
    .await
    .expect("HTTP request timed out")
}

async fn context(app: &App, id: &str, operation: &str, body: Value, status: StatusCode) -> Value {
    context_on(&app.router, id, operation, body, status).await
}

async fn context_on(router: &axum::Router, id: &str, operation: &str, body: Value, status: StatusCode) -> Value {
    assert_response(
        router,
        request(
            "POST",
            &format!("/api/conversations/{id}/context/{operation}"),
            &body.to_string(),
            None,
        ),
        status,
    )
    .await
}

async fn status(router: &axum::Router, id: &str) -> Value {
    assert_response(
        router,
        request(
            "GET",
            &format!("/api/conversations/{id}/context/reset-status"),
            "",
            None,
        ),
        StatusCode::OK,
    )
    .await["data"]
        .clone()
}

async fn send(app: &App, id: &str, status: StatusCode) -> Value {
    assert_response(
        &app.router,
        request(
            "POST",
            &format!("/api/conversations/{id}/messages"),
            r#"{"content":"ordinary turn"}"#,
            None,
        ),
        status,
    )
    .await
}

#[tokio::test]
async fn single_handoff_confirms_long_line_and_keeps_prompt_and_reply_in_separate_rows() {
    timeout(APP_TEST_TIMEOUT, async {
        let id = "handoff-proof";
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("proof-workspace");
        let file = app.file(&workspace, "handoff.md");
        let line = "交接文件末行内容".repeat(17);
        std::fs::write(&file, format!("# Handoff\n{line}\n")).unwrap();
        app.seed(LOCAL_USER, id, "antigravity", json!({"workspace": workspace, "backend": "antigravity"})).await;
        app.script.replies.lock().unwrap().push_back(Reply::Confirmation(line.clone()));
        let result = context(&app, id, "reset", json!({"handoff_path":file}), StatusCode::OK).await;

        let rows: Vec<(String, String, bool, String)> = sqlx::query_as(
            "SELECT id, position, hidden, content FROM messages WHERE conversation_id = ? AND type = 'text' ORDER BY hidden DESC",
        )
        .bind(id)
        .fetch_all(app.services.database.pool())
        .await
        .unwrap();
        let [prompt, reply] = rows.as_slice() else {
            panic!("expected two text rows, got {}", rows.len());
        };
        assert_ne!(prompt.0, reply.0);
        assert_eq!((prompt.1.as_str(), prompt.2), ("right", true));
        assert_eq!((reply.1.as_str(), reply.2), ("left", false));
        assert!(reply.3.contains(&line));
        assert!(prompt.3.contains("Context handoff."));
        assert!(prompt.3.contains("HANDOFF_CONFIRMATION:"));
        assert!(!prompt.3.contains(&line));
        assert_eq!(result["data"]["handoff_state"], "version_read");
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("single handoff confirmation and message persistence");
}

#[tokio::test]
async fn acp_cold_reset_rebinds_and_preserves_history_whole() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = app.dir.path().join("custom");
        let file = app.file(&workspace, "handoff.md");
        for id in ["new", "reaped"] {
            let extra = json!({"workspace":workspace, "backend":"antigravity", "current_model_id":"picked-model", "session_mode":"plan"});
            app.seed(LOCAL_USER, id, "antigravity", extra.clone()).await;
            let pool = app.services.database.pool();
            sqlx::query("INSERT INTO messages (id, conversation_id, type, content, created_at) VALUES (?, ?, 'text', 'original text', 1)")
                .bind(format!("msg-{id}")).bind(id).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO conversation_artifacts (id, conversation_id, kind, created_at, updated_at) VALUES (?, ?, 'skill_suggest', 1, 1)")
                .bind(format!("art-{id}")).bind(id).execute(pool).await.unwrap();
            sqlx::query("INSERT INTO user_order VALUES (?, 'pinned', 'conversation', ?, 91, 1, 1)")
                .bind(LOCAL_USER).bind(id).execute(pool).await.unwrap();
            if id == "reaped" {
                assert_response(&app.router, request("POST", &format!("/api/conversations/{id}/runtime/ensure"), "", None), StatusCode::OK).await;
                app.services.worker_task_manager.kill_and_wait_checked(id, Some(AgentKillReason::IdleTimeout)).await.unwrap();
            }
            assert!(app.services.worker_task_manager.get_task(id).is_none());
            assert!(status(&app.router, id).await.is_null());
            let handoff = (id == "new").then_some(&file);
            let mut events = app.services.event_bus.subscribe();
            if let Some(file) = handoff {
                app.script.replies.lock().unwrap().push_back(Reply::Read(file.clone()));
            }
            let before_prompts = app.script.prompts.lock().unwrap().len();
            let result = context(&app, id, "reset", json!({"handoff_path": handoff, "idempotency_key": format!("reset-{id}")}), StatusCode::OK).await;
            let receipt = &result["data"];
            assert_eq!(receipt["handoff_state"], if handoff.is_some() { "version_read" } else { "none" });
            assert_eq!(receipt["binding_state"], "backend_bound");
            assert_eq!(receipt["state_version"], if handoff.is_some() { 4 } else { 2 });
            assert_eq!(app.script.prompts.lock().unwrap().len(), before_prompts + usize::from(handoff.is_some()));
            if handoff.is_some() {
                let completion = timeout(WAIT, async {
                    loop {
                        let event = events.recv().await.unwrap();
                        if event.name == "turn.completed" && event.data["conversation_id"] == id {
                            break event;
                        }
                    }
                }).await.unwrap();
                assert_eq!(completion.data["runtime"]["can_send_message"], true);
            }
            let row = app.anchor(LOCAL_USER, id).await;
            assert_ne!(row.session_id.as_deref(), Some(OLD_ID));
            assert_eq!(row.session_id.as_deref(), receipt["new_backend_session_id"].as_str());
            let state = aionui_db::PersistedSessionState::decode(&row.session_config).unwrap();
            assert_eq!(state.current_model_id.as_deref(), Some("picked-model"));
            assert_eq!(state.current_mode_id.as_deref(), Some("plan"));
            let (name, stored_extra): (String, String) = sqlx::query_as("SELECT name, extra FROM conversations WHERE id = ?")
                .bind(id).fetch_one(pool).await.unwrap();
            assert_eq!(name, "Original title");
            assert_eq!(serde_json::from_str::<Value>(&stored_extra).unwrap(), extra);
            let text: String = sqlx::query_scalar("SELECT content FROM messages WHERE id = ?")
                .bind(format!("msg-{id}")).fetch_one(pool).await.unwrap();
            assert_eq!(text, "original text");
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM conversation_artifacts WHERE id = ?")
                .bind(format!("art-{id}")).fetch_one(pool).await.unwrap();
            assert_eq!(count, 1);
            let order: i64 = sqlx::query_scalar("SELECT order_key FROM user_order WHERE item_id = ?")
                .bind(id).fetch_one(pool).await.unwrap();
            assert_eq!(order, 91);
            let replay = context(&app, id, "reset", json!({"idempotency_key":format!("reset-{id}")}), StatusCode::OK).await;
            assert_eq!(&replay["data"], receipt);
            send(&app, id, StatusCode::ACCEPTED).await;
            app.services.conversation_runtime_state.wait_until_unclaimed(id).await;
        }
        assert!(app.script.modes.lock().unwrap().is_empty());
        app.services.worker_task_manager.clear().await;
    }).await.expect("cold ACP reset and preservation");
}

#[tokio::test]
async fn legacy_cold_reset_waits_for_first_real_turn_and_then_observes_binding() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, true).await;
        app.seed(LOCAL_USER, "legacy", "antigravity", json!({"backend":"antigravity"}))
            .await;
        let first = assert_response(
            &app.router,
            request("POST", "/api/conversations/legacy/context/reset", "", None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(first["data"]["binding_state"], "anchor_cleared_awaiting_first_turn");
        assert!(first["data"]["new_backend_session_id"].is_null());
        assert_eq!(first["data"]["state_version"], 1);
        assert_eq!(app.anchor(LOCAL_USER, "legacy").await.session_id, None);
        assert!(app.script.prompts.lock().unwrap().is_empty());
        let same_key = first["data"]["request_id"].as_str().unwrap();
        let repeated = context(
            &app,
            "legacy",
            "reset",
            json!({"idempotency_key":same_key}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(repeated, first);
        let control = AcpAnchorControl::decode(&app.anchor(LOCAL_USER, "legacy").await.session_config).unwrap();
        assert_eq!(control.anchor_epoch, 1);
        assert_eq!(control.active_attach_attempt, 2);
        assert!(app.script.prompts.lock().unwrap().is_empty());
        send(&app, "legacy", StatusCode::ACCEPTED).await;
        app.services
            .conversation_runtime_state
            .wait_until_unclaimed("legacy")
            .await;
        let bound = status(&app.router, "legacy").await;
        assert_eq!(bound["binding_state"], "backend_bound");
        assert_eq!(bound["state_version"], 2);
        assert_eq!(bound["new_backend_session_id"], "legacy-epoch-1");
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("cold legacy reset");
}

#[tokio::test]
async fn pending_handoff_excludes_ordinary_work_and_retries_on_the_same_anchor() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let workspace = &app.services.work_dir;
        let file = app.file(workspace, "handoff.md");
        let replacement = app.file(workspace, "replacement.md");
        app.seed(
            LOCAL_USER,
            "probe",
            "antigravity",
            json!({"workspace":workspace,"session_mode":"plan"}),
        )
        .await;
        let pending = context(
            &app,
            "probe",
            "reset",
            json!({"handoff_path":file,"idempotency_key":"probe"}),
            StatusCode::OK,
        )
        .await;
        let sid = pending["data"]["new_backend_session_id"].clone();
        assert_eq!(pending["data"]["handoff_state"], "pending_probe_confirmation");
        assert_eq!(send(&app, "probe", StatusCode::CONFLICT).await["code"], "CONFLICT");
        let queued = PendingDelivery {
            to: "probe".into(),
            user_id: LOCAL_USER.into(),
            from_conversation_id: "sender".into(),
            message: "queued work".into(),
            expires_at_ms: aionui_common::now_ms() + 60_000,
        };
        assert!(matches!(
            app.services.session_message_service.deliver(&queued).await,
            DeliveryOutcome::Busy
        ));

        for reply in [
            Reply::Deny(file.clone()),
            Reply::Change(replacement.clone()),
            Reply::CancelAfterRead(file.clone()),
        ] {
            let path = match &reply {
                Reply::Change(path) => path,
                _ => &file,
            };
            let request = json!({"handoff_path":path});
            app.script.replies.lock().unwrap().push_back(reply);
            let failed = context(&app, "probe", "handoff/retry", request, StatusCode::OK).await;
            assert_eq!(failed["data"]["handoff_state"], "failed_awaiting_retry");
            assert!(
                failed["data"]["failure_reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.is_empty())
            );
            assert_eq!(failed["data"]["new_backend_session_id"], sid);
            assert_eq!(send(&app, "probe", StatusCode::CONFLICT).await["code"], "CONFLICT");
        }

        app.services
            .worker_task_manager
            .kill_and_wait_checked("probe", Some(AgentKillReason::IdleTimeout))
            .await
            .unwrap();
        let (started, start) = oneshot::channel();
        let (release, finish) = oneshot::channel();
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Pause(Some(replacement.clone()), started, finish));
        let retry_body = json!({"handoff_path":replacement, "idempotency_key":"retry-key"});
        let retry_request = request(
            "POST",
            "/api/conversations/probe/context/handoff/retry",
            &retry_body.to_string(),
            None,
        );
        let router = app.router.clone();
        let in_flight = tokio::spawn(async move { assert_response(&router, retry_request, StatusCode::OK).await });
        timeout(WAIT, start).await.unwrap().unwrap();
        let observed = status(&app.router, "probe").await;
        assert_eq!(observed["handoff_state"], "dispatched");
        assert!(observed.get("failure_reason").is_none());
        assert_eq!(
            context(&app, "probe", "handoff/retry", retry_body.clone(), StatusCode::CONFLICT).await["code"],
            "idempotency_in_flight"
        );
        assert_eq!(
            context(
                &app,
                "probe",
                "reset",
                json!({"idempotency_key":"different"}),
                StatusCode::CONFLICT
            )
            .await["code"],
            "CONVERSATION_BUSY"
        );
        assert_eq!(send(&app, "probe", StatusCode::CONFLICT).await["code"], "CONFLICT");
        for endpoint in ["runtime/ensure", "runtime/restart", "reset"] {
            let rejected = assert_response(
                &app.router,
                request("POST", &format!("/api/conversations/probe/{endpoint}"), "", None),
                StatusCode::CONFLICT,
            )
            .await;
            assert_eq!(rejected["code"], "CONVERSATION_BUSY");
        }
        let config = assert_response(
            &app.router,
            request(
                "PUT",
                "/api/conversations/probe/config-options/mode",
                r#"{"value":"default"}"#,
                None,
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(config["code"], "CONVERSATION_BUSY");
        assert!(matches!(
            app.services
                .conversation_service
                .get_config_options(LOCAL_USER, "probe")
                .await,
            Err(aionui_conversation::ConversationError::ConversationBusy { .. })
        ));
        let update = assert_response(
            &app.router,
            request(
                "PATCH",
                "/api/conversations/probe",
                r#"{"extra":{"session_mode":"default"}}"#,
                None,
            ),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(update["code"], "CONVERSATION_BUSY");
        release.send(()).unwrap();
        let read = timeout(WAIT, in_flight).await.unwrap().unwrap();
        assert_eq!(read["data"]["handoff_state"], "version_read");
        assert_eq!(read["data"]["new_backend_session_id"], sid);
        assert_eq!(
            read["data"]["state_version"].as_u64().unwrap(),
            observed["state_version"].as_u64().unwrap() + 1
        );
        let repeated = context(&app, "probe", "handoff/retry", retry_body, StatusCode::OK).await;
        assert_eq!(repeated, read);
        let row = app.anchor(LOCAL_USER, "probe").await;
        assert_eq!(AcpAnchorControl::decode(&row.session_config).unwrap().anchor_epoch, 1);
        assert!(app.script.modes.lock().unwrap().is_empty());
        assert!(
            app.script
                .builds
                .lock()
                .unwrap()
                .iter()
                .all(|(_, mode)| mode.as_deref() == Some("plan"))
        );
        assert!(
            app.script
                .prompts
                .lock()
                .unwrap()
                .iter()
                .all(|(id, _)| Some(id.as_str()) == sid.as_str())
        );
        send(&app, "probe", StatusCode::ACCEPTED).await;
        app.services
            .conversation_runtime_state
            .wait_until_unclaimed("probe")
            .await;
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("exclusive handoff and same-session retry");
}

#[tokio::test]
async fn no_workspace_file_ownership_guards_reset_and_retry_and_skip_releases_gate() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let file = app.file(&app.dir.path().join("tmp/handoffs"), "owned.md");
        let owned_b = app.file(&app.services.data_dir.join("tmp/handoffs"), "other.md");
        let outside = app.file(app.dir.path(), "outside.md");
        let other_root = app.file(&app.services.work_dir.join("tmp/handoffs"), "outside-instance.md");
        let env = app.file(&app.services.data_dir.join("tmp/handoffs"), ".env");
        let multi = app.file(&app.services.data_dir.join("tmp/handoffs"), "multiple.md");
        std::fs::hard_link(&multi, multi.with_file_name("alias.md")).unwrap();
        for id in ["a", "b"] {
            app.seed(LOCAL_USER, id, "antigravity", json!({"backend":"antigravity"}))
                .await;
        }
        let a = context(&app, "a", "reset", json!({"handoff_path":file}), StatusCode::OK).await;
        assert_eq!(a["data"]["handoff_state"], "pending_probe_confirmation");
        for (path, code) in [
            (file.clone(), "handoff_file_owned_by_another_conversation"),
            (PathBuf::from("owned.md"), "handoff_file_owned_by_another_conversation"),
            (outside, "handoff_path_outside_allowed_roots"),
            (other_root, "handoff_path_outside_allowed_roots"),
            (env, "handoff_sensitive_path"),
            (multi, "handoff_multiple_links"),
        ] {
            let rejected = context(
                &app,
                "b",
                "reset",
                json!({"handoff_path":path}),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
            assert_eq!(rejected["code"], code);
            assert_eq!(app.anchor(LOCAL_USER, "b").await.session_id.as_deref(), Some(OLD_ID));
        }
        let b = context(&app, "b", "reset", json!({"handoff_path":owned_b}), StatusCode::OK).await;
        let rejected = context(
            &app,
            "b",
            "handoff/retry",
            json!({"handoff_path":file}),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert_eq!(rejected["code"], "handoff_file_owned_by_another_conversation");
        assert_eq!(status(&app.router, "b").await, b["data"]);
        let skipped = context(
            &app,
            "b",
            "handoff/skip",
            json!({"idempotency_key":"skip-b"}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(skipped["data"]["handoff_state"], "skipped");
        assert_eq!(
            skipped["data"]["new_backend_session_id"],
            b["data"]["new_backend_session_id"]
        );
        assert_eq!(
            skipped["data"]["state_version"].as_u64().unwrap(),
            b["data"]["state_version"].as_u64().unwrap() + 1
        );
        send(&app, "b", StatusCode::ACCEPTED).await;
        timeout(WAIT, app.services.conversation_runtime_state.wait_until_unclaimed("b"))
            .await
            .unwrap();

        assert_response(
            &app.router,
            request("POST", "/api/conversations/a/reset", "", None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(status(&app.router, "a").await["handoff_state"], "skipped");
        let reused = context(&app, "b", "reset", json!({"handoff_path":file}), StatusCode::OK).await;
        assert_eq!(reused["data"]["handoff_state"], "pending_probe_confirmation");
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("handoff path admission and skip");
}

#[tokio::test]
async fn interrupted_handoff_hydrates_before_first_send_in_new_boot() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let file = app.file(&app.services.work_dir, "handoff.md");
        app.seed(LOCAL_USER, "interrupted", "antigravity", json!({"workspace":app.services.work_dir})).await;
        let prior = context(&app, "interrupted", "reset", json!({"handoff_path":file}), StatusCode::OK).await;
        // Represent the exact persisted state of a process interrupted mid-dispatch.
        sqlx::query("UPDATE acp_session SET session_config = json_set(session_config, '$.context_reset_receipt.handoff_state', 'dispatched', '$.context_reset_receipt.retry_key_in_flight', 'interrupted-retry') WHERE conversation_id = 'interrupted'")
            .execute(app.services.database.pool()).await.unwrap();
        app.services.worker_task_manager.clear().await;
        let router = app.rebuilt_router().await;
        let blocked = assert_response(&router, request("POST", "/api/conversations/interrupted/messages", r#"{"content":"first after restart"}"#, None), StatusCode::CONFLICT).await;
        assert_eq!(blocked["code"], "CONFLICT");
        let recovered = status(&router, "interrupted").await;
        assert_eq!(recovered["handoff_state"], "failed_awaiting_retry");
        assert_eq!(recovered["failure_reason"], "The handoff was interrupted.");
        assert_eq!(recovered["new_backend_session_id"], prior["data"]["new_backend_session_id"]);
        assert!(generation(&recovered) > generation(&prior["data"]));
        assert_eq!(recovered["state_version"].as_u64().unwrap(), prior["data"]["state_version"].as_u64().unwrap() + 1);
        assert_eq!(status(&router, "interrupted").await, recovered);
        let replay = context_on(&router, "interrupted", "handoff/retry", json!({"idempotency_key":"interrupted-retry"}), StatusCode::OK).await;
        assert_eq!(replay["data"], recovered);
    }).await.expect("interrupted handoff recovery");
}

#[tokio::test]
async fn initial_reset_is_idempotent_in_flight_and_delete_preempts_handoff() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let file = app.file(&app.services.data_dir.join("tmp/handoffs"), "handoff.md");
        let id = "delete-active";
        app.seed(LOCAL_USER, id, "antigravity", json!({"backend":"antigravity"}))
            .await;

        let body = json!({"handoff_path":file, "idempotency_key":"delete-key"});
        let claim = app
            .services
            .conversation_runtime_state
            .try_claim_turn(id, "ordinary")
            .unwrap();
        let rejected = context(&app, id, "reset", body.clone(), StatusCode::CONFLICT).await;
        assert_eq!(rejected["code"], "CONVERSATION_BUSY");
        assert_eq!(app.anchor(LOCAL_USER, id).await.session_id.as_deref(), Some(OLD_ID));
        drop(claim);

        let (started, start) = oneshot::channel();
        let (_release, finish) = oneshot::channel();
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Pause(Some(file.clone()), started, finish));
        let router = app.router.clone();
        let reset_req = request(
            "POST",
            "/api/conversations/delete-active/context/reset",
            &body.to_string(),
            None,
        );
        let in_flight = tokio::spawn(async move { assert_response(&router, reset_req, StatusCode::CONFLICT).await });
        timeout(WAIT, start).await.unwrap().unwrap();
        assert_eq!(
            context(&app, id, "reset", body, StatusCode::CONFLICT).await["code"],
            "idempotency_in_flight"
        );
        assert_response(
            &app.router,
            request("DELETE", "/api/conversations/delete-active", "", None),
            StatusCode::OK,
        )
        .await;
        assert_eq!(timeout(WAIT, in_flight).await.unwrap().unwrap()["code"], "CONFLICT");
        assert!(app.services.worker_task_manager.get_task(id).is_none());
        assert_response(
            &app.router,
            request("GET", "/api/conversations/delete-active/context/reset-status", "", None),
            StatusCode::NOT_FOUND,
        )
        .await;

        app.seed(LOCAL_USER, "new-owner", "antigravity", json!({"backend":"antigravity"}))
            .await;
        let taken = context(&app, "new-owner", "reset", json!({"handoff_path":file}), StatusCode::OK).await;
        assert_eq!(taken["data"]["handoff_state"], "pending_probe_confirmation");
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("delete preempts pending handoff");
}

fn generation(snapshot: &Value) -> u64 {
    snapshot["boot_generation"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn local_listener_passes_connect_info_and_rejects_non_loopback_before_json() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let id = "local-peer";
        app.seed(LOCAL_USER, id, "antigravity", json!({})).await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, stopped) = oneshot::channel();
        let router = app.router.clone().layer(axum::middleware::from_fn(
            |req: Request<Body>, next: axum::middleware::Next| async move {
                let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().unwrap();
                assert!(peer.0.ip().is_loopback());
                next.run(req).await
            },
        ));
        let served = tokio::spawn(async move {
            axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().timeout(WAIT).build().unwrap();
        let local = client
            .get(format!("http://{addr}/api/conversations/{id}/context/reset-status"))
            .send()
            .await
            .unwrap();
        assert_eq!(local.status().as_u16(), 200);
        assert_eq!(
            local.json::<Value>().await.unwrap(),
            json!({"success":true,"data":null})
        );
        let local_reset = client
            .post(format!("http://{addr}/api/conversations/{id}/context/reset"))
            .header("x-csrf-token", "test-csrf")
            .header("cookie", "aionui-csrf-token=test-csrf")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(local_reset.status().as_u16(), 200);
        let receipt = local_reset.json::<Value>().await.unwrap();
        assert_eq!(receipt["data"]["binding_state"], "backend_bound");
        shutdown.send(()).unwrap();
        timeout(WAIT, served).await.unwrap().unwrap();

        let local_user_jwt = app.services.jwt_service.sign(LOCAL_USER, "fixture").unwrap();
        for owner_header in [None, Some(local_user_jwt.as_str())] {
            let mut remote = request(
                "POST",
                &format!("/api/conversations/{id}/context/reset"),
                "{}",
                owner_header,
            );
            remote
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 54321))));
            assert_eq!(
                assert_response(&app.router, remote, StatusCode::FORBIDDEN).await["code"],
                "helper_forbidden_on_owner_route"
            );
        }
        assert_eq!(
            app.anchor(LOCAL_USER, id).await.session_id.as_deref(),
            receipt["data"]["new_backend_session_id"].as_str()
        );
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("real loopback listener and non-loopback context guard");
}

#[tokio::test]
async fn pending_handoff_preserves_its_round_and_rejects_stale_operation_keys() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let id = "handoff-keys";
        let file = app.file(&app.services.work_dir, "keys.md");
        app.seed(
            LOCAL_USER,
            id,
            "antigravity",
            json!({"workspace":app.services.work_dir}),
        )
        .await;
        let first = context(
            &app,
            id,
            "reset",
            json!({"handoff_path":file, "idempotency_key":"round-one"}),
            StatusCode::OK,
        )
        .await;
        for body in [json!({"idempotency_key":"new-while-pending"}), json!({})] {
            let busy = context(&app, id, "reset", body, StatusCode::CONFLICT).await;
            assert_eq!(busy["code"], "CONVERSATION_BUSY");
            assert_eq!(status(&app.router, id).await, first["data"]);
        }
        assert_eq!(send(&app, id, StatusCode::CONFLICT).await["code"], "CONFLICT");

        let (started, start) = oneshot::channel();
        let (release, finish) = oneshot::channel();
        app.script
            .replies
            .lock()
            .unwrap()
            .push_back(Reply::Pause(None, started, finish));
        let retry = json!({"idempotency_key":"first-retry"});
        let router = app.router.clone();
        let retry_body = retry.clone();
        let in_flight =
            tokio::spawn(async move { context_on(&router, id, "handoff/retry", retry_body, StatusCode::OK).await });
        timeout(WAIT, start).await.unwrap().unwrap();
        let row = app.anchor(LOCAL_USER, id).await;
        let stored: Value = serde_json::from_str(&row.session_config).unwrap();
        assert_eq!(stored["context_reset_receipt"]["handoff_state"], "dispatched");
        assert!(stored["context_reset_receipt"].get("retry_keys").is_none());
        assert_eq!(
            context(&app, id, "handoff/retry", retry.clone(), StatusCode::CONFLICT).await["code"],
            "idempotency_in_flight"
        );
        release.send(()).unwrap();
        let settled = timeout(WAIT, in_flight).await.unwrap().unwrap();
        assert_eq!(settled["data"]["handoff_state"], "pending_probe_confirmation");
        assert_eq!(
            context(&app, id, "handoff/retry", retry.clone(), StatusCode::OK).await,
            settled
        );

        let skip = json!({"idempotency_key":"first-skip"});
        let skipped = context(&app, id, "handoff/skip", skip.clone(), StatusCode::OK).await;
        assert_eq!(
            skipped["data"]["new_backend_session_id"],
            first["data"]["new_backend_session_id"]
        );
        assert_eq!(
            context(&app, id, "handoff/skip", skip.clone(), StatusCode::OK).await,
            skipped
        );
        for body in [json!({"idempotency_key":"different-skip"}), json!({})] {
            assert_eq!(
                context(&app, id, "handoff/skip", body, StatusCode::CONFLICT).await["code"],
                "CONFLICT"
            );
        }

        let second = context(
            &app,
            id,
            "reset",
            json!({"handoff_path":file, "idempotency_key":"round-two"}),
            StatusCode::OK,
        )
        .await;
        assert_ne!(
            second["data"]["new_backend_session_id"],
            first["data"]["new_backend_session_id"]
        );
        for (operation, body) in [
            ("handoff/retry", retry),
            ("handoff/skip", skip),
            ("handoff/skip", json!({"idempotency_key":"round-one"})),
            ("handoff/retry", json!({"idempotency_key":"round-two"})),
        ] {
            assert_eq!(
                context(&app, id, operation, body, StatusCode::CONFLICT).await["code"],
                "CONFLICT"
            );
            assert_eq!(status(&app.router, id).await, second["data"]);
        }
        assert_eq!(send(&app, id, StatusCode::CONFLICT).await["code"], "CONFLICT");
        let settled = context(&app, id, "handoff/skip", json!({}), StatusCode::OK).await;
        let stale_reset = context(
            &app,
            id,
            "reset",
            json!({"idempotency_key":"round-one"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(stale_reset["code"], "CONFLICT");
        assert_eq!(status(&app.router, id).await, settled["data"]);
        assert_eq!(
            AcpAnchorControl::decode(&app.anchor(LOCAL_USER, id).await.session_config)
                .unwrap()
                .anchor_epoch,
            2
        );
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("handoff key settlement and round isolation");
}

#[tokio::test]
async fn handoff_ownership_restores_before_first_lookup_and_releases_on_replacement_or_settlement() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let root = app.services.data_dir.join("tmp/handoffs");
        let first_file = app.file(&root, "first.md");
        let second_file = app.file(&root, "second.md");
        for id in ["a", "b", "c", "d"] {
            app.seed(LOCAL_USER, id, "antigravity", json!({})).await;
        }
        let a = context(&app, "a", "reset", json!({"handoff_path":first_file}), StatusCode::OK).await;
        let future_generation = generation(&a["data"]) + 1_000_000_000_000;
        sqlx::query("UPDATE acp_session SET session_config = json_set(session_config, '$.context_reset_receipt.boot_generation', ?) WHERE conversation_id = 'a'")
            .bind(i64::try_from(future_generation).unwrap())
            .execute(app.services.database.pool()).await.unwrap();
        app.services.worker_task_manager.clear().await;

        let router = app.rebuilt_router().await;
        let denied = context_on(&router, "b", "reset", json!({"handoff_path":"first.md"}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(denied["code"], "handoff_file_owned_by_another_conversation");
        assert_eq!(app.anchor(LOCAL_USER, "b").await.session_id.as_deref(), Some(OLD_ID));
        let recovered = status(&router, "a").await;
        assert!(generation(&recovered) > future_generation);
        assert_eq!(recovered["state_version"], a["data"]["state_version"]);
        let row = app.anchor(LOCAL_USER, "a").await;
        let stored: Value = serde_json::from_str(&row.session_config).unwrap();
        assert_eq!(stored["context_reset_receipt"]["boot_generation"], generation(&recovered));

        let invalid = context_on(&router, "a", "handoff/retry", json!({"handoff_path":"missing.md"}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(invalid["code"], "handoff_path_unavailable");
        app.script.fail_next_build.store(true, Ordering::Relaxed);
        let stopped = context_on(&router, "a", "handoff/retry", json!({"handoff_path":second_file}), StatusCode::BAD_GATEWAY).await;
        assert_eq!(stopped["code"], "BAD_GATEWAY");
        assert_eq!(status(&router, "a").await, recovered);
        let denied = context_on(&router, "b", "reset", json!({"handoff_path":first_file}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(denied["code"], "handoff_file_owned_by_another_conversation");
        context_on(&router, "c", "reset", json!({"handoff_path":second_file}), StatusCode::OK).await;
        context_on(&router, "c", "handoff/skip", json!({}), StatusCode::OK).await;

        let retried = context_on(&router, "a", "handoff/retry", json!({"handoff_path":second_file}), StatusCode::OK).await;
        assert_eq!(retried["data"]["new_backend_session_id"], a["data"]["new_backend_session_id"]);
        let b = context_on(&router, "b", "reset", json!({"handoff_path":first_file}), StatusCode::OK).await;
        assert_eq!(b["data"]["handoff_state"], "pending_probe_confirmation");
        let denied = context_on(&router, "c", "reset", json!({"handoff_path":second_file}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(denied["code"], "handoff_file_owned_by_another_conversation");

        context_on(&router, "a", "handoff/skip", json!({}), StatusCode::OK).await;
        app.script.replies.lock().unwrap().push_back(Reply::Read(second_file.clone()));
        let c = context_on(&router, "c", "reset", json!({"handoff_path":second_file}), StatusCode::OK).await;
        assert_eq!(c["data"]["handoff_state"], "version_read");
        let d = context_on(&router, "d", "reset", json!({"handoff_path":second_file}), StatusCode::OK).await;
        assert_eq!(d["data"]["handoff_state"], "pending_probe_confirmation");
        app.services.worker_task_manager.clear().await;
    }).await.expect("handoff ownership and boot generation across restart");
}

#[tokio::test]
async fn reattaching_a_cleared_context_detects_the_original_file_changing_or_disappearing() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let root = app.services.data_dir.join("tmp/handoffs");
        for id in ["content-changed", "file-replaced", "file-unavailable"] {
            let file = app.file(&root, &format!("{id}.md"));
            app.seed(LOCAL_USER, id, "antigravity", json!({})).await;
            app.script.fail_next_build.store(true, Ordering::Relaxed);
            let reset = json!({"handoff_path":file, "idempotency_key":id});
            let failed = context(&app, id, "reset", reset.clone(), StatusCode::BAD_GATEWAY).await;
            assert_eq!(failed["code"], "BAD_GATEWAY");
            let cleared = app.anchor(LOCAL_USER, id).await;
            assert!(cleared.session_id.is_none());
            let original: Value = serde_json::from_str(&cleared.session_config).unwrap();
            let original = &original["context_reset_receipt"];
            assert_eq!(original["handoff_sha256"].as_str().unwrap().len(), 64);
            assert!(original["handoff_identity"].is_object());
            if id == "content-changed" {
                std::fs::write(&file, "altered handoff").unwrap();
            } else {
                std::fs::rename(&file, file.with_extension("original")).unwrap();
                if id == "file-replaced" {
                    std::fs::write(&file, "original handoff").unwrap();
                }
            }
            let changed = context(&app, id, "reset", reset, StatusCode::OK).await;
            assert_eq!(changed["data"]["binding_state"], "backend_bound");
            assert_eq!(changed["data"]["handoff_state"], "failed_awaiting_retry");
            assert_eq!(
                changed["data"]["failure_reason"],
                "The handoff file changed or became unavailable."
            );
            let bound = app.anchor(LOCAL_USER, id).await;
            assert_eq!(
                bound.session_id.as_deref(),
                changed["data"]["new_backend_session_id"].as_str()
            );
            assert_eq!(AcpAnchorControl::decode(&bound.session_config).unwrap().anchor_epoch, 1);
            assert_eq!(send(&app, id, StatusCode::CONFLICT).await["code"], "CONFLICT");
            let skipped = context(
                &app,
                id,
                "handoff/skip",
                json!({"idempotency_key":"cleanup"}),
                StatusCode::OK,
            )
            .await;
            assert_eq!(
                skipped["data"]["new_backend_session_id"],
                changed["data"]["new_backend_session_id"]
            );
        }
        assert!(app.script.prompts.lock().unwrap().is_empty());
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("same-key reattach rechecks the persisted handoff identity and hash");
}

#[tokio::test]
async fn user_workspace_with_temp_in_its_name_uses_its_own_handoff_scope() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let outside = app.file(&app.services.data_dir.join("tmp/handoffs"), "outside.md");
        for id in ["api-temp-v2", "team-temp-tools"] {
            let workspace = app.services.work_dir.join(id);
            let file = app.file(&workspace, "handoff.md");
            app.seed(LOCAL_USER, id, "antigravity", json!({"workspace":workspace}))
                .await;
            let denied = context(
                &app,
                id,
                "reset",
                json!({"handoff_path":outside}),
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
            assert_eq!(denied["code"], "handoff_path_outside_allowed_roots");
            app.script.replies.lock().unwrap().push_back(Reply::Read(file.clone()));
            let receipt = context(&app, id, "reset", json!({"handoff_path":file}), StatusCode::OK).await;
            assert_eq!(receipt["data"]["handoff_state"], "version_read");
        }
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("real workspace with a temp-like name");
}

#[tokio::test]
async fn corrupt_assistant_rule_is_rejected_before_clearing_the_anchor() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let id = "disk-rules";
        app.seed(LOCAL_USER, id, "antigravity", json!({})).await;
        sqlx::query("INSERT INTO assistant_definitions (id, user_id, assistant_id, source, owner_type, name, agent_id, rule_resource_type, default_model_mode, default_permission_mode, default_skills_mode, default_mcps_mode, created_at, updated_at) VALUES ('rule-definition', ?, 'disk-rules', 'user', 'user', 'Disk rules', 'antigravity', 'user_file', 'auto', 'auto', 'auto', 'auto', 1, 1)")
            .bind(LOCAL_USER).execute(app.services.database.pool()).await.unwrap();
        app.services.conversation_repo.upsert_assistant_snapshot(LOCAL_USER, &UpsertConversationAssistantSnapshotParams {
            conversation_id: id,
            assistant_definition_id: "rule-definition",
            assistant_id: "disk-rules",
            assistant_source: "user",
            agent_id: "antigravity",
            rules_content: "frozen rule",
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
        let rules_dir = app.services.data_dir.join("assistant-rules/users").join(LOCAL_USER);
        let rule = app.file(&rules_dir, "disk-rules.md");
        std::fs::write(&rule, [0xff, 0xfe, 0x80]).unwrap();
        let old = app.anchor(LOCAL_USER, id).await;
        let failure = context(&app, id, "reset", json!({}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(failure["code"], "guard_failed_rules_unavailable");
        let current = app.anchor(LOCAL_USER, id).await;
        assert_eq!(current.session_id, old.session_id);
        assert_eq!(current.session_config, old.session_config);
        assert!(app.script.builds.lock().unwrap().is_empty());
        std::fs::write(&rule, "").unwrap();
        *app.script.corrupt_rule_on_build.lock().unwrap() = Some(rule.clone());
        let file = app.file(&app.services.data_dir.join("tmp/handoffs"), "rules-handoff.md");
        let success = context(&app, id, "reset", json!({"handoff_path":file}), StatusCode::OK).await;
        assert_eq!(success["data"]["binding_state"], "backend_bound");
        assert_eq!(success["data"]["handoff_state"], "pending_probe_confirmation");
        assert!(std::fs::read_to_string(rule).is_err());
        let retry = context(&app, id, "handoff/retry", json!({}), StatusCode::OK).await;
        assert_eq!(retry["data"]["new_backend_session_id"], success["data"]["new_backend_session_id"]);
        app.services.worker_task_manager.clear().await;
    }).await.expect("invalid UTF-8 in a real persisted assistant rule");
}

#[tokio::test]
async fn cleared_context_errors_keep_the_key_for_reattachment() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let id = "workspace-moved";
        let workspace = app.services.work_dir.join(id);
        let moved = app.services.work_dir.join("moved");
        std::fs::create_dir(&workspace).unwrap();
        app.seed(LOCAL_USER, id, "antigravity", json!({"workspace":workspace}))
            .await;
        std::fs::rename(&workspace, &moved).unwrap();

        let body = json!({"idempotency_key":"resume-this-reset"});
        let failed = context(&app, id, "reset", body.clone(), StatusCode::BAD_GATEWAY).await;
        assert_eq!(failed["code"], "BAD_GATEWAY");
        let cleared = app.anchor(LOCAL_USER, id).await;
        assert_eq!(cleared.session_id, None);
        let receipt = status(&app.router, id).await;
        assert_eq!(receipt["request_id"], "resume-this-reset");
        assert_eq!(receipt["binding_state"], "anchor_cleared_awaiting_first_turn");

        let claim = app
            .services
            .conversation_runtime_state
            .try_claim_turn(id, "ordinary")
            .unwrap();
        let busy = context(&app, id, "reset", body.clone(), StatusCode::CONFLICT).await;
        assert_eq!(busy["code"], "CONFLICT");
        drop(claim);
        std::fs::rename(&moved, &workspace).unwrap();

        let resumed = context(&app, id, "reset", body, StatusCode::OK).await;
        assert_eq!(resumed["data"]["request_id"], receipt["request_id"]);
        assert_eq!(resumed["data"]["binding_state"], "backend_bound");
        let bound = app.anchor(LOCAL_USER, id).await;
        assert_eq!(
            bound.session_id.as_deref(),
            resumed["data"]["new_backend_session_id"].as_str()
        );
        assert_eq!(AcpAnchorControl::decode(&bound.session_config).unwrap().anchor_epoch, 1);
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("reattachment errors and replay after a workspace moved");
}

#[tokio::test]
async fn ordinary_dead_anchor_recovery_retires_the_finished_reset_status() {
    timeout(APP_TEST_TIMEOUT, async {
        let app = App::new(IdentityMode::Local, false).await;
        let id = "ordinary-recovery";
        app.seed(LOCAL_USER, id, "antigravity", json!({})).await;
        let file = app.file(&app.services.data_dir.join("tmp/handoffs"), "ordinary-recovery.md");
        app.script.replies.lock().unwrap().push_back(Reply::Read(file.clone()));
        let finished = context(
            &app,
            id,
            "reset",
            json!({"idempotency_key":"finished","handoff_path":file}),
            StatusCode::OK,
        )
        .await;
        assert_eq!(finished["data"]["binding_state"], "backend_bound");
        assert_eq!(finished["data"]["handoff_state"], "version_read");
        app.services
            .worker_task_manager
            .kill_and_wait_checked(id, Some(AgentKillReason::RuntimeRestart))
            .await
            .unwrap();
        let bound = app.anchor(LOCAL_USER, id).await;
        let control = AcpAnchorControl::decode(&bound.session_config).unwrap();
        {
            let _guard = lock_acp_session_anchor(id).await;
            let ticket = control.ticket(bound.session_id.clone());
            assert!(
                app.anchors
                    .compare_and_swap_anchor_for_user(LOCAL_USER, id, &ticket, AcpAnchorWrite::ClearDeadAnchor)
                    .await
                    .unwrap()
            );
        }
        assert!(status(&app.router, id).await.is_null());

        // Older Core versions left a finished receipt without a binding when healing the anchor.
        let mut legacy: Value = serde_json::from_str(&bound.session_config).unwrap();
        let receipt = &mut legacy["context_reset_receipt"];
        receipt["backend_session_id"] = Value::Null;
        {
            let _guard = lock_acp_session_anchor(id).await;
            let row = app.anchor(LOCAL_USER, id).await;
            let ticket = AcpAnchorControl::decode(&row.session_config).unwrap().ticket(None);
            assert!(
                app.anchors
                    .compare_and_swap_anchor_for_user(
                        LOCAL_USER,
                        id,
                        &ticket,
                        AcpAnchorWrite::SaveContextResetReceipt(receipt)
                    )
                    .await
                    .unwrap()
            );
        }
        assert!(status(&app.router, id).await.is_null());
        send(&app, id, StatusCode::ACCEPTED).await;
        timeout(WAIT, app.services.conversation_runtime_state.wait_until_unclaimed(id))
            .await
            .unwrap();
        let healed = app.anchor(LOCAL_USER, id).await;
        assert!(healed.session_id.is_some());
        assert_ne!(healed.session_id, bound.session_id);
        assert_eq!(
            AcpAnchorControl::decode(&healed.session_config).unwrap().anchor_epoch,
            control.anchor_epoch
        );
        assert!(status(&app.router, id).await.is_null());
        let stale = context(
            &app,
            id,
            "reset",
            json!({"idempotency_key":"finished"}),
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(stale["code"], "CONFLICT");
        assert_eq!(app.anchor(LOCAL_USER, id).await.session_id, healed.session_id);

        let fresh = context(&app, id, "reset", json!({"idempotency_key":"next"}), StatusCode::OK).await;
        assert_eq!(generation(&fresh["data"]), generation(&finished["data"]));
        assert!(fresh["data"]["state_version"].as_u64().unwrap() > finished["data"]["state_version"].as_u64().unwrap());
        app.services.worker_task_manager.clear().await;
    })
    .await
    .expect("dead anchor recovery supersedes a historical reset");
}

#[tokio::test]
async fn owner_only_routes_reject_helper_before_json_in_both_remote_modes() {
    timeout(APP_TEST_TIMEOUT, async {
        for mode in [IdentityMode::WebUi, IdentityMode::AionPro] {
            let app = App::new(mode, false).await;
            let create_user = |name: &'static str| async {
                if mode == IdentityMode::AionPro {
                    app.services
                        .user_repo
                        .ensure_external_user(aionui_db::models::UserType::Aionpro, name, Default::default())
                        .await
                        .unwrap()
                } else {
                    app.services
                        .user_repo
                        .create_user(name, "test-fake-hash")
                        .await
                        .unwrap()
                }
            };
            let user = create_user("owner").await;
            let other = create_user("another").await;
            let jwt = app.services.jwt_service.sign(&user.id, "owner").unwrap();
            let other_jwt = app.services.jwt_service.sign(&other.id, "another").unwrap();
            app.seed(
                &user.id,
                "remote",
                "antigravity",
                json!({"workspace":app.services.work_dir}),
            )
            .await;
            app.seed(&user.id, "unsupported", "acp", json!({"backend":"codex"}))
                .await;
            app.seed(
                &user.id,
                "acp-backend-label",
                "acp",
                json!({"backend":"antigravity","agent_id":"codex"}),
            )
            .await;
            app.anchors
                .create(&CreateAcpSessionParams {
                    user_id: &user.id,
                    conversation_id: "acp-backend-label",
                    agent_source: "builtin",
                    agent_id: "codex",
                })
                .await
                .unwrap();
            assert!(
                app.anchors
                    .update_session_id_for_user(&user.id, "acp-backend-label", OLD_ID)
                    .await
                    .unwrap()
            );
            app.seed(&user.id, "member", "antigravity", json!({"teamId":"team"}))
                .await;
            let issue = app.services.runtime_token_service.issue(
                &user.id,
                "remote",
                aionui_ai_agent::TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
                [RuntimeTokenScope::ConversationHelper],
            );
            for (method, operation) in [
                ("POST", "reset"),
                ("GET", "reset-status"),
                ("POST", "handoff/retry"),
                ("POST", "handoff/skip"),
            ] {
                let path = format!("/api/conversations/remote/context/{operation}");
                let helper_request = |token: &str| {
                    Request::builder()
                        .method(method)
                        .uri(&path)
                        .header("x-aionui-runtime-token", token)
                        .header("x-aionui-user-id", &user.id)
                        .header("x-aionui-conversation-id", "remote")
                        .header("content-type", "application/json")
                        .body(Body::from("{invalid"))
                        .unwrap()
                };
                let forbidden = assert_response(&app.router, helper_request(&issue.token), StatusCode::FORBIDDEN).await;
                assert_eq!(forbidden["code"], "helper_forbidden_on_owner_route");
                assert_eq!(
                    assert_response(&app.router, helper_request("invalid"), StatusCode::UNAUTHORIZED).await["code"],
                    "UNAUTHORIZED"
                );
                for (header, value) in [
                    ("cookie", format!("aionui-session={jwt}")),
                    ("authorization", format!("Bearer {jwt}")),
                ] {
                    let mixed = Request::builder()
                        .method(method)
                        .uri(&path)
                        .header(header, value)
                        .header("x-aionui-runtime-token", "mixed-request-header")
                        .header("content-type", "application/json")
                        .body(Body::from("{invalid"))
                        .unwrap();
                    assert_eq!(
                        assert_response(&app.router, mixed, StatusCode::FORBIDDEN).await["code"],
                        "helper_forbidden_on_owner_route"
                    );
                }
                let foreign = assert_response(
                    &app.router,
                    request(method, &path, "{}", Some(&other_jwt)),
                    StatusCode::NOT_FOUND,
                )
                .await;
                assert_eq!(foreign["code"], "NOT_FOUND");
            }
            let reset = "/api/conversations/remote/context/reset";
            let unauthenticated = assert_response(
                &app.router,
                request("POST", reset, "{}", None),
                StatusCode::UNAUTHORIZED,
            )
            .await;
            assert_eq!(unauthenticated["code"], "UNAUTHORIZED");
            let no_csrf = Request::builder()
                .method("POST")
                .uri(reset)
                .header("authorization", format!("Bearer {jwt}"))
                .body(Body::empty())
                .unwrap();
            assert_eq!(
                assert_response(&app.router, no_csrf, StatusCode::FORBIDDEN).await["code"],
                "CSRF_INVALID"
            );
            for body in [
                "{invalid",
                r#"{"unknown":true}"#,
                "null",
                "[]",
                &json!({"idempotency_key":"x".repeat(257)}).to_string(),
                &json!({"idempotency_key":format!("{}x{}", " ".repeat(128), " ".repeat(128))}).to_string(),
                &json!({"idempotency_key":" ".repeat(257)}).to_string(),
            ] {
                assert_eq!(
                    assert_response(
                        &app.router,
                        request("POST", reset, body, Some(&jwt)),
                        StatusCode::BAD_REQUEST
                    )
                    .await["code"],
                    "BAD_REQUEST"
                );
            }
            for id in ["unsupported", "acp-backend-label"] {
                let unsupported = assert_response(
                    &app.router,
                    request(
                        "POST",
                        &format!("/api/conversations/{id}/context/reset"),
                        "",
                        Some(&jwt),
                    ),
                    StatusCode::UNPROCESSABLE_ENTITY,
                )
                .await;
                assert_eq!(unsupported["code"], "unsupported_agent_type");
            }
            assert_eq!(
                app.anchor(&user.id, "acp-backend-label").await.session_id.as_deref(),
                Some(OLD_ID)
            );
            let team = assert_response(
                &app.router,
                request("POST", "/api/conversations/member/context/reset", "{}", Some(&jwt)),
                StatusCode::FORBIDDEN,
            )
            .await;
            assert_eq!(team["code"], "TEAM_RUNTIME_REQUIRED");
            let mut cookie_status = Request::builder()
                .uri("/api/conversations/remote/context/reset-status")
                .header("cookie", format!("aionui-session={jwt}"))
                .body(Body::empty())
                .unwrap();
            cookie_status
                .extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 50], 54321))));
            assert_eq!(
                assert_response(&app.router, cookie_status, StatusCode::OK).await,
                json!({"success":true,"data":null})
            );
            let file = app.file(&app.services.work_dir, "remote.md");
            let body = json!({"handoff_path":file}).to_string();
            let receipt = assert_response(&app.router, request("POST", reset, &body, Some(&jwt)), StatusCode::OK).await;
            assert_eq!(receipt["data"]["handoff_state"], "pending_probe_confirmation");
            let retry = assert_response(
                &app.router,
                request(
                    "POST",
                    "/api/conversations/remote/context/handoff/retry",
                    "",
                    Some(&jwt),
                ),
                StatusCode::OK,
            )
            .await;
            assert_eq!(
                retry["data"]["new_backend_session_id"],
                receipt["data"]["new_backend_session_id"]
            );
            let skip = assert_response(
                &app.router,
                request(
                    "POST",
                    "/api/conversations/remote/context/handoff/skip",
                    "{}",
                    Some(&jwt),
                ),
                StatusCode::OK,
            )
            .await;
            assert_eq!(skip["data"]["handoff_state"], "skipped");
            app.services.worker_task_manager.clear().await;
        }
    })
    .await
    .expect("owner JWT/cookie and helper route isolation");
}
