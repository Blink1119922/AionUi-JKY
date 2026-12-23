//! Issue 018: exercise session detach through the conversation service's
//! background watcher and user-turn relay, with only the backend transport scripted.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aionui_ai_agent::{
    AgentInstance, IWorkerTaskManager, WorkerTaskManagerImpl, protocol::events::AgentStreamEvent,
    session_agent::SessionAgentTask, types::BuildTaskOptions,
};
use aionui_api_types::{
    ConversationRuntimeStateKind, ListMessagesQuery, MessageResponse, SendMessageRequest, SendMessageResponse,
    WebSocketMessage,
};
use aionui_common::{AgentType, MessagePosition, MessageStatus, MessageType, now_ms};
use aionui_conversation::{ConversationService, skill_resolver::SkillResolver};
use aionui_db::{
    IConversationRepository, SqliteAcpSessionRepository, SqliteAgentMetadataRepository, SqliteConversationRepository,
    init_database_memory, models::ConversationRow,
};
use aionui_realtime::BroadcastEventBus;
use aionui_session::{
    Admission, BackendError, Capabilities, Command, CommandReceipt, ExitStatusLite, SessionBackend, SessionEnvelope,
    SessionEvent, TurnOutcome,
};
use futures_util::{StreamExt, stream::BoxStream};
use serde_json::{Value, json};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::time::timeout;

const USER_ID: &str = "system_default_user";
const CONVERSATION_ID: &str = "idle-detach-guard";
const WAIT_LIMIT: Duration = Duration::from_secs(5);

struct EmptySkillResolver;

#[async_trait::async_trait]
impl SkillResolver for EmptySkillResolver {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }

    async fn resolve_skills(&self, _: &[String]) -> Vec<aionui_extension::ResolvedAgentSkill> {
        Vec::new()
    }
}

struct ScriptedBackend {
    events: Mutex<Option<mpsc::UnboundedReceiver<SessionEnvelope>>>,
    send_dispatched: Arc<Notify>,
    detached: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl SessionBackend for ScriptedBackend {
    async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
        let (admission, turn_gen) = if matches!(command, Command::Send { .. }) {
            if self.detached.load(Ordering::SeqCst) {
                return Err(BackendError::HandshakeTimeout(
                    "codex threadId not bound within 15s (thread/start or resume pending)".into(),
                ));
            }
            self.send_dispatched.notify_one();
            (Admission::Started, 1)
        } else {
            (Admission::NoTurn, 0)
        };
        Ok(CommandReceipt {
            accepted: true,
            admission,
            turn_gen,
        })
    }

    fn events(&self) -> BoxStream<'static, SessionEnvelope> {
        let rx = self.events.lock().unwrap().take().expect("one pump per backend");
        futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|event| (event, rx)) }).boxed()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
}

struct BackendDriver {
    events: mpsc::UnboundedSender<SessionEnvelope>,
    send_dispatched: Arc<Notify>,
    detached: Arc<AtomicBool>,
}

impl BackendDriver {
    fn new() -> (Self, ScriptedBackend) {
        let (tx, rx) = mpsc::unbounded_channel();
        let send_dispatched = Arc::new(Notify::new());
        let detached = Arc::new(AtomicBool::new(false));
        (
            Self {
                events: tx,
                send_dispatched: send_dispatched.clone(),
                detached: detached.clone(),
            },
            ScriptedBackend {
                events: Mutex::new(Some(rx)),
                send_dispatched,
                detached,
            },
        )
    }

    async fn wait_for_send(&self) {
        timeout(WAIT_LIMIT, self.send_dispatched.notified())
            .await
            .expect("user prompt dispatched to the backend");
    }

    fn emit(&self, turn_gen: u64, event: SessionEvent) {
        self.events
            .send(SessionEnvelope {
                session_id: CONVERSATION_ID.into(),
                turn_gen,
                event,
            })
            .expect("backend event pump is listening");
    }

    fn detach(&self, turn_gen: u64) {
        self.detached.store(true, Ordering::SeqCst);
        self.emit(
            turn_gen,
            SessionEvent::Detached {
                exit: Some(ExitStatusLite {
                    code: Some(1),
                    signal: None,
                }),
                redacted_summary: None,
            },
        );
    }
}

struct Fixture {
    service: ConversationService,
    tasks: Arc<dyn IWorkerTaskManager>,
    wire: broadcast::Receiver<WebSocketMessage<Value>>,
    _workspace: tempfile::TempDir,
}

impl Fixture {
    async fn new(backends: [ScriptedBackend; 2]) -> Self {
        let db = init_database_memory().await.unwrap();
        let pool = db.pool();
        let repo = Arc::new(SqliteConversationRepository::new(pool.clone()));
        let workspace = tempfile::tempdir().unwrap();
        let workspace_path = workspace.path().to_string_lossy().into_owned();
        let now = now_ms();
        repo.create(&ConversationRow {
            id: CONVERSATION_ID.into(),
            user_id: USER_ID.into(),
            name: "Idle detach".into(),
            r#type: "acp".into(),
            extra: json!({ "backend": "codex", "workspace": workspace_path, "custom_workspace": true }).to_string(),
            model: None,
            status: Some("pending".into()),
            source: Some("aionui".into()),
            channel_chat_id: None,
            pinned: false,
            pinned_at: None,
            created_at: now,
            updated_at: now,
            project_id: None,
            folder_id: None,
            name_source: None,
        })
        .await
        .unwrap();

        let backends = Mutex::new(backends.into_iter());
        let tasks: Arc<dyn IWorkerTaskManager> = Arc::new(WorkerTaskManagerImpl::new(Arc::new(
            move |options: BuildTaskOptions| {
                let backend = backends.lock().unwrap().next().expect("unexpected session rebuild");
                let task = SessionAgentTask::new(
                    AgentType::Acp,
                    options.conversation_id().to_owned(),
                    USER_ID.into(),
                    workspace_path.clone(),
                    Arc::new(backend),
                    None,
                );
                Box::pin(async move { Ok(AgentInstance::Session(task)) })
            },
        )));

        let bus = Arc::new(BroadcastEventBus::new(64));
        let wire = bus.subscribe();
        let service = ConversationService::new(
            workspace.path().to_owned(),
            bus,
            Arc::new(EmptySkillResolver),
            tasks.clone(),
            repo,
            Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
            Arc::new(SqliteAcpSessionRepository::new(pool.clone())),
        );
        Self {
            service,
            tasks,
            wire,
            _workspace: workspace,
        }
    }

    async fn warmup(&self) {
        self.service
            .warmup(USER_ID, CONVERSATION_ID, &self.tasks)
            .await
            .unwrap();
    }

    async fn send(&self, content: &str) -> SendMessageResponse {
        self.service
            .send_message(
                USER_ID,
                CONVERSATION_ID,
                SendMessageRequest {
                    content: content.into(),
                    files: vec![],
                    sessions: vec![],
                    inject_skills: vec![],
                    hidden: false,
                },
                &self.tasks,
            )
            .await
            .expect("first user message accepted")
    }

    async fn wait_for_wire_event(&mut self, name: &str, matches_payload: impl Fn(&Value) -> bool) -> Value {
        timeout(WAIT_LIMIT, async {
            loop {
                let event = self.wire.recv().await.expect("conversation event bus is open");
                if event.name == name
                    && event.data["conversation_id"] == CONVERSATION_ID
                    && matches_payload(&event.data)
                {
                    return event.data;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {name}"))
    }

    async fn assert_turn_released(&mut self, turn_id: &str) {
        let completed = self
            .wait_for_wire_event("turn.completed", |event| event["turn_id"] == turn_id)
            .await;
        assert_eq!(completed["canSendMessage"], true);
        self.assert_idle().await;
    }

    async fn assert_idle(&self) {
        let runtime = self.service.runtime_summary_for(CONVERSATION_ID).await;
        assert_eq!(runtime.state, ConversationRuntimeStateKind::Idle);
        assert!(runtime.can_send_message, "runtime must accept another prompt");
        assert!(runtime.turn_id.is_none(), "runtime must release its turn claim");
    }

    async fn messages(&self) -> Vec<MessageResponse> {
        self.service
            .list_messages(USER_ID, CONVERSATION_ID, ListMessagesQuery::default())
            .await
            .unwrap()
            .items
    }
}

#[tokio::test]
async fn warmup_detach_leaves_history_empty_and_rebuilt_session_answers_first_prompt() {
    let (warm, warm_backend) = BackendDriver::new();
    let (fresh, fresh_backend) = BackendDriver::new();
    let mut fixture = Fixture::new([warm_backend, fresh_backend]).await;
    fixture.warmup().await;
    let warm_session = fixture.tasks.get_task(CONVERSATION_ID).expect("warmup session");
    let mut agent_events = warm_session.as_task().subscribe();

    warm.detach(0);
    // This queued non-turn frame passes through the same pump and watcher.
    // With no user-turn relay, its broadcast confirms the watcher has read past Detached.
    const TITLE: &str = "Warmup event barrier";
    warm.emit(0, SessionEvent::SessionTitle { title: TITLE.into() });
    fixture
        .wait_for_wire_event("conversation.nameUpdated", |event| event["name"] == TITLE)
        .await;
    while let Ok(event) = agent_events.try_recv() {
        assert!(
            !matches!(event, AgentStreamEvent::Error(_) | AgentStreamEvent::Finish(_)),
            "idle detach emitted {event:?}"
        );
    }
    assert!(fixture.messages().await.is_empty(), "warmup exit persisted a message");
    fixture.assert_idle().await;
    drop(warm);

    let send = fixture.send("First prompt").await;
    fresh.wait_for_send().await;
    fresh.emit(
        1,
        SessionEvent::MessageDelta {
            item_id: "reply".into(),
            text: "First answer".into(),
        },
    );
    fixture
        .wait_for_wire_event("message.stream", |event| {
            event["turn_id"] == send.turn_id && event["type"] == "content" && event["data"]["content"] == "First answer"
        })
        .await;
    fresh.emit(
        1,
        SessionEvent::TurnResult {
            is_error: false,
            api_error_status: None,
            result_text: String::new(),
            epoch: 1,
            outcome: TurnOutcome::default(),
        },
    );
    fixture.assert_turn_released(&send.turn_id).await;

    let messages = fixture.messages().await;
    assert!(
        messages
            .iter()
            .all(|message| message.status != Some(MessageStatus::Error)),
        "automatic recovery persisted an error: {messages:?}"
    );
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages.iter().any(|message| {
        message.position == Some(MessagePosition::Right) && message.content["content"] == "First prompt"
    }));
    assert!(messages.iter().any(|message| {
        message.position == Some(MessagePosition::Left)
            && message.r#type == MessageType::Text
            && message.status == Some(MessageStatus::Finish)
            && message.content["content"] == "First answer"
    }));
}

#[tokio::test]
async fn first_prompt_detach_without_output_delivers_disconnect_and_releases_turn() {
    let (initial, initial_backend) = BackendDriver::new();
    let (replay, replay_backend) = BackendDriver::new();
    let mut fixture = Fixture::new([initial_backend, replay_backend]).await;
    fixture.warmup().await;

    let send = fixture.send("Prompt interrupted before output").await;
    initial.wait_for_send().await;
    assert!(
        !fixture
            .service
            .runtime_summary_for(CONVERSATION_ID)
            .await
            .can_send_message
    );
    initial.detach(1);

    // The real orchestrator replays one clean, retryable disconnect. A second
    // exit without output must surface the original classification and settle.
    replay.wait_for_send().await;
    replay.detach(1);
    let terminal = fixture
        .wait_for_wire_event("message.stream", |event| {
            event["turn_id"] == send.turn_id && matches!(event["type"].as_str(), Some("error" | "finish"))
        })
        .await;
    assert_eq!(terminal["type"], "error", "{terminal}");
    assert_eq!(terminal["data"]["code"], "USER_AGENT_DISCONNECTED");
    fixture.assert_turn_released(&send.turn_id).await;

    let messages = fixture.messages().await;
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages.iter().any(|message| {
        message.position == Some(MessagePosition::Right) && message.msg_id.as_deref() == Some(send.msg_id.as_str())
    }));
    assert!(messages.iter().any(|message| {
        message.r#type == MessageType::Tips
            && message.status == Some(MessageStatus::Error)
            && message.content["error"]["code"] == "USER_AGENT_DISCONNECTED"
    }));
}
