use std::sync::Arc;

use aionui_ai_agent::{
    AgentError, AgentInstance, AgentStreamEvent, IWorkerTaskManager,
    agent_task::{IAgentTask, IMockAgent},
    protocol::events::{FinishEventData, ToolCallEventData, ToolCallStatus},
    types::{BuildTaskOptions, SendMessageData},
};
use aionui_api_types::AgentModeResponse;
use aionui_common::{AgentKillReason, AgentType, Confirmation, ConversationStatus, TimestampMs, now_ms};
use aionui_conversation::{
    ConversationAgentTurnRequest, ConversationAgentTurnStatus, ConversationService,
    skill_resolver::{ResolvedAgentSkill, SkillResolver},
    stream_relay::StreamRelay,
};
use aionui_db::{
    IConversationRepository, MessagePageDirection, MessagePageParams, SqliteAcpSessionRepository,
    SqliteAgentMetadataRepository, SqliteConversationRepository, init_database_memory, models::ConversationRow,
};
use aionui_realtime::BroadcastEventBus;
use serde_json::json;
use tokio::sync::broadcast;

struct EmptySkillResolver;

#[async_trait::async_trait]
impl SkillResolver for EmptySkillResolver {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }

    async fn resolve_skills(&self, _names: &[String]) -> Vec<ResolvedAgentSkill> {
        Vec::new()
    }
}

async fn setup_repo() -> (Arc<SqliteConversationRepository>, aionui_db::Database) {
    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let now = now_ms();
    repo.create(&ConversationRow {
        id: "conv-1".into(),
        user_id: "system_default_user".into(),
        name: "Tool call test".into(),
        r#type: "aionrs".into(),
        extra: "{}".into(),
        model: None,
        status: Some("running".into()),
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

    (repo, db)
}

#[tokio::test]
async fn run_tool_call_with_empty_call_id_is_not_persisted() {
    let (repo, _db) = setup_repo().await;
    let bus = Arc::new(BroadcastEventBus::new(64));
    let (tx, _) = broadcast::channel(64);

    let relay = StreamRelay::new(
        "conv-1".into(),
        "asst-1".into(),
        "turn-1".into(),
        "system_default_user".into(),
        repo.clone(),
        bus,
    );

    let rx = tx.subscribe();
    tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
        started_at: None,
        completed_at: None,
        call_id: "".into(),
        name: "Glob".into(),
        args: json!({"pattern": "*.rs"}),
        status: ToolCallStatus::Running,
        input: Some(json!({"pattern": "*.rs"})),
        output: None,
        description: None,
        parent_call_id: None,
    }))
    .unwrap();
    tx.send(AgentStreamEvent::Finish(FinishEventData::default())).unwrap();

    relay.consume(rx).await;

    let messages = repo
        .list_messages_page(
            "system_default_user",
            "conv-1",
            &MessagePageParams {
                limit: 100,
                direction: MessagePageDirection::InitialLatest,
            },
        )
        .await
        .unwrap();

    assert!(
        messages.items.iter().all(|row| row.r#type != "tool_call"),
        "empty call_id tool_call must not be persisted"
    );
}

#[tokio::test]
async fn run_tool_call_late_running_event_does_not_regress_completed_message() {
    let (repo, _db) = setup_repo().await;
    let bus = Arc::new(BroadcastEventBus::new(64));
    let (tx, _) = broadcast::channel(64);

    let relay = StreamRelay::new(
        "conv-1".into(),
        "asst-1".into(),
        "turn-1".into(),
        "system_default_user".into(),
        repo.clone(),
        bus,
    );

    let rx = tx.subscribe();
    tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
        started_at: None,
        completed_at: None,
        call_id: "glob-1".into(),
        name: "Glob".into(),
        args: json!({"pattern": "*.rs"}),
        status: ToolCallStatus::Completed,
        input: None,
        output: Some("src/main.rs".into()),
        description: None,
        parent_call_id: None,
    }))
    .unwrap();
    tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
        started_at: None,
        completed_at: None,
        call_id: "glob-1".into(),
        name: "Glob".into(),
        args: json!({"pattern": "*.rs"}),
        status: ToolCallStatus::Running,
        input: Some(json!({"pattern": "*.rs"})),
        output: None,
        description: Some("search files".into()),
        parent_call_id: None,
    }))
    .unwrap();
    tx.send(AgentStreamEvent::Finish(FinishEventData::default())).unwrap();

    relay.consume(rx).await;

    let messages = repo
        .list_messages_page(
            "system_default_user",
            "conv-1",
            &MessagePageParams {
                limit: 100,
                direction: MessagePageDirection::InitialLatest,
            },
        )
        .await
        .unwrap();
    let msg = messages
        .items
        .iter()
        .find(|row| row.id == "glob-1" && row.r#type == "tool_call")
        .expect("tool call row should be persisted");
    assert_eq!(msg.status.as_deref(), Some("finish"));

    let content: serde_json::Value = serde_json::from_str(&msg.content).unwrap();
    assert_eq!(content["status"], "completed");
    assert_eq!(content["output"], "src/main.rs");
    assert_eq!(content["input"]["pattern"], "*.rs");
    assert_eq!(content["description"], "search files");
}

#[tokio::test]
async fn run_tool_call_canceled_status_persists_as_terminal_finish() {
    let (repo, _db) = setup_repo().await;
    let bus = Arc::new(BroadcastEventBus::new(64));
    let (tx, _) = broadcast::channel(64);

    let relay = StreamRelay::new(
        "conv-1".into(),
        "asst-1".into(),
        "turn-1".into(),
        "system_default_user".into(),
        repo.clone(),
        bus,
    );

    let rx = tx.subscribe();
    tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
        started_at: None,
        completed_at: None,
        call_id: "bash-1".into(),
        name: "Bash".into(),
        args: json!({"command": "sleep 60"}),
        status: ToolCallStatus::Running,
        input: Some(json!({"command": "sleep 60"})),
        output: None,
        description: None,
        parent_call_id: None,
    }))
    .unwrap();
    // The turn was interrupted: the fold layer closes the still-open call as
    // Canceled instead of a Completed/Error ToolResult ever arriving.
    tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
        started_at: None,
        completed_at: None,
        call_id: "bash-1".into(),
        name: "Bash".into(),
        args: serde_json::Value::Null,
        status: ToolCallStatus::Canceled,
        input: None,
        output: None,
        description: None,
        parent_call_id: None,
    }))
    .unwrap();
    tx.send(AgentStreamEvent::Finish(FinishEventData::default())).unwrap();

    relay.consume(rx).await;

    let messages = repo
        .list_messages_page(
            "system_default_user",
            "conv-1",
            &MessagePageParams {
                limit: 100,
                direction: MessagePageDirection::InitialLatest,
            },
        )
        .await
        .unwrap();
    let msg = messages
        .items
        .iter()
        .find(|row| row.id == "bash-1" && row.r#type == "tool_call")
        .expect("tool call row should be persisted");
    // Terminal row status must leave "work" so the frontend spinner
    // (hasRunningToolMessages) stops after an interrupt.
    assert_eq!(msg.status.as_deref(), Some("finish"));

    let content: serde_json::Value = serde_json::from_str(&msg.content).unwrap();
    assert_eq!(content["status"], "canceled");
}

struct ToolCallAgent {
    conversation_id: String,
    event_tx: broadcast::Sender<AgentStreamEvent>,
}

impl ToolCallAgent {
    fn new(conversation_id: &str) -> Self {
        let (event_tx, _) = broadcast::channel(64);
        Self {
            conversation_id: conversation_id.to_owned(),
            event_tx,
        }
    }
}

#[async_trait::async_trait]
impl IAgentTask for ToolCallAgent {
    fn agent_type(&self) -> AgentType {
        AgentType::Aionrs
    }

    fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    fn workspace(&self) -> &str {
        "/tmp"
    }

    fn status(&self) -> Option<ConversationStatus> {
        None
    }

    fn last_activity_at(&self) -> TimestampMs {
        now_ms()
    }

    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.event_tx.subscribe()
    }

    async fn send_message(&self, _data: SendMessageData) -> Result<(), aionui_ai_agent::AgentSendError> {
        let _ = self.event_tx.send(AgentStreamEvent::ToolCall(ToolCallEventData {
            started_at: None,
            completed_at: None,
            call_id: "".into(),
            name: "Glob".into(),
            args: json!({"pattern": "*.rs"}),
            status: ToolCallStatus::Running,
            input: Some(json!({"pattern": "*.rs"})),
            output: None,
            description: None,
            parent_call_id: None,
        }));
        let _ = self.event_tx.send(AgentStreamEvent::Finish(FinishEventData::default()));
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    fn kill(&self, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl IMockAgent for ToolCallAgent {
    fn get_confirmations(&self) -> Vec<Confirmation> {
        Vec::new()
    }

    async fn mode(&self) -> Result<AgentModeResponse, AgentError> {
        Ok(AgentModeResponse {
            mode: "default".into(),
            initialized: false,
        })
    }
}

struct ToolCallTaskManager {
    agent: AgentInstance,
}

#[async_trait::async_trait]
impl IWorkerTaskManager for ToolCallTaskManager {
    fn get_task(&self, _conversation_id: &str) -> Option<AgentInstance> {
        Some(self.agent.clone())
    }

    async fn get_or_build_task(
        &self,
        _conversation_id: &str,
        _options: BuildTaskOptions,
    ) -> Result<AgentInstance, AgentError> {
        Ok(self.agent.clone())
    }

    fn kill(&self, _conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }

    fn kill_and_wait(
        &self,
        _conversation_id: &str,
        _reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }

    async fn clear(&self) {}

    fn active_count(&self) -> usize {
        1
    }

    fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

#[tokio::test]
async fn run_agent_turn_with_empty_call_id_tool_call_is_not_persisted() {
    let (repo, db) = setup_repo().await;
    let bus = Arc::new(BroadcastEventBus::new(64));
    let task_manager: Arc<dyn IWorkerTaskManager> = Arc::new(ToolCallTaskManager {
        agent: AgentInstance::Mock(Arc::new(ToolCallAgent::new("conv-1"))),
    });
    let service = ConversationService::new(
        std::env::temp_dir(),
        bus,
        Arc::new(EmptySkillResolver),
        task_manager,
        repo.clone(),
        Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())),
        Arc::new(SqliteAcpSessionRepository::new(db.pool().clone())),
    );

    let outcome = service
        .run_agent_turn(ConversationAgentTurnRequest {
            delivery_budget: Default::default(),
            user_id: "system_default_user".into(),
            conversation_id: "conv-1".into(),
            content: "run glob".into(),
            files: Vec::new(),
            inject_skills: Vec::new(),
            required_runtime_mode: None,
            required_runtime_model: None,
            required_runtime_thought_level: None,
            persist_user_message: false,
            user_message_hidden: false,
            on_started: None,
        })
        .await
        .unwrap();
    assert_eq!(outcome.status, ConversationAgentTurnStatus::Completed);

    let messages = repo
        .list_messages_page(
            "system_default_user",
            "conv-1",
            &MessagePageParams {
                limit: 100,
                direction: MessagePageDirection::InitialLatest,
            },
        )
        .await
        .unwrap();
    assert!(
        messages.items.iter().all(|row| row.r#type != "tool_call"),
        "empty call_id tool_call must not be persisted through run_agent_turn"
    );
}

async fn relay_frames(
    repo: &Arc<SqliteConversationRepository>,
    events: Vec<serde_json::Value>,
) -> Vec<serde_json::Value> {
    let bus = Arc::new(BroadcastEventBus::new(128));
    let mut ws = bus.subscribe();
    let relay = StreamRelay::new(
        "conv-1".into(),
        "reply".into(),
        "turn".into(),
        "system_default_user".into(),
        repo.clone(),
        bus,
    );
    let (tx, rx) = broadcast::channel(128);
    for event in events {
        tx.send(serde_json::from_value(event).unwrap()).unwrap();
    }
    tx.send(AgentStreamEvent::Finish(FinishEventData::default())).unwrap();
    relay.consume(rx).await;
    let mut frames = Vec::new();
    while let Ok(event) = ws.try_recv() {
        if event.name == "message.stream" {
            assert!(event.data["created_at"].as_i64().unwrap() > 0);
            frames.push(event.data);
        }
    }
    frames
}

async fn history(repo: &SqliteConversationRepository) -> Vec<aionui_db::models::MessageRow> {
    repo.list_messages_page(
        "system_default_user",
        "conv-1",
        &MessagePageParams {
            limit: 100,
            direction: MessagePageDirection::InitialLatest,
        },
    )
    .await
    .unwrap()
    .items
}

#[tokio::test]
async fn stream_relay_freezes_tool_and_acp_times_across_late_frames_and_resume() {
    let (repo, _db) = setup_repo().await;
    let running =
        json!({"type":"tool_call","data":{"call_id":"call","status":"running","started_at":1,"completed_at":2}});
    let pending = json!({"type":"acp_tool_call","data":{"session_id":"s","update":{"sessionUpdate":"tool_call","tool_call_id":"acp","status":"pending"}}});
    let done = json!({"type":"tool_call","data":{"call_id":"call","status":"canceled"}});
    let failed = json!({"type":"acp_tool_call","data":{"session_id":"s","update":{"sessionUpdate":"tool_call_update","tool_call_id":"acp","status":"failed"}}});
    let initial = relay_frames(
        &repo,
        vec![
            running.clone(),
            pending.clone(),
            done.clone(),
            failed.clone(),
            running.clone(),
            pending.clone(),
            done.clone(),
            failed.clone(),
        ],
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let resumed = relay_frames(&repo, vec![running, pending, done, failed]).await;
    let rows = history(&repo).await;
    for (i, id, path, status) in [(0, "call", "", "canceled"), (1, "acp", "/update", "failed")] {
        let row = rows.iter().find(|r| r.id == id).unwrap();
        let stored: serde_json::Value = serde_json::from_str(&row.content).unwrap();
        let start = initial[i]["data"].pointer(path).unwrap();
        assert_eq!(start["started_at"], row.created_at);
        assert!(row.created_at > 1);
        assert!(start.get("completed_at").is_none());
        let end = initial[i + 2]["data"].pointer(path).unwrap();
        assert!(end["completed_at"].as_i64().unwrap() >= row.created_at);
        for frame in [&initial[i + 4], &initial[i + 6], &resumed[i], &resumed[i + 2]] {
            assert_eq!(frame["created_at"], row.created_at);
            let body = frame["data"].pointer(path).unwrap();
            assert_eq!(body["status"], status);
            assert_eq!(body["started_at"], row.created_at);
            assert_eq!(body["completed_at"], end["completed_at"]);
        }
        let body = stored.pointer(path).unwrap();
        assert_eq!(body["started_at"], row.created_at);
        assert_eq!(body["completed_at"], end["completed_at"]);
        assert_eq!(body["status"], status);
    }
}

#[tokio::test]
async fn stream_relay_preserves_group_entry_times_by_id_across_snapshots() {
    let (repo, _db) = setup_repo().await;
    let group = |entries: serde_json::Value| json!({"type":"tool_group","data":entries});
    let first = json!({"call_id":"leader","name":"leader","status":"Success"});
    let running = json!({"call_id":"b","name":"b","status":"Executing"});
    let initial = relay_frames(&repo, vec![group(json!([first, running]))]).await;
    let original = &initial[0]["data"];
    assert!(original[0]["completed_at"].as_i64().unwrap() >= initial[0]["created_at"].as_i64().unwrap());
    assert!(original[1].get("completed_at").is_none());
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let late = json!({"call_id":"leader","name":"leader","status":"Pending"});
    let extra = json!({"call_id":"c","name":"c","status":"Canceled"});
    let done = json!({"call_id":"b","name":"b","status":"Error"});
    let resumed = relay_frames(
        &repo,
        vec![group(json!([late, extra, done])), group(json!([first, running, extra]))],
    )
    .await;
    let rows = history(&repo).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status.as_deref(), Some("finish"));
    let saved: serde_json::Value = serde_json::from_str(&rows[0].content).unwrap();
    assert_eq!(saved, resumed[1]["data"]);
    assert_eq!(resumed[0]["created_at"], rows[0].created_at);
    assert_eq!(saved[0], original[0]);
    assert_eq!(saved[1]["started_at"], original[1]["started_at"]);
    assert_eq!(saved[1], resumed[0]["data"][2]);
    assert_eq!(saved[1]["status"], "Error");
    assert_eq!(saved[2], resumed[0]["data"][1]);
    assert!(saved[2]["started_at"].as_i64().unwrap() > rows[0].created_at);
}

#[tokio::test]
async fn stream_relay_text_and_thinking_timing_survives_flush_split_and_rewrite() {
    for rewrite in [false, true] {
        let (repo, _db) = setup_repo().await;
        let mut events = vec![json!({"type":"thinking","data":{"content":"thinking"}})];
        events.extend(vec![json!({"type":"content","data":{"content":"a"}}); 21]);
        events.push(json!({"type":"segment_break"}));
        events.push(json!({"type":"content","data":{"content":if rewrite {"<think>private</think>b"} else {"b"}}}));
        let frames = relay_frames(&repo, events).await;
        let rows = history(&repo).await;
        assert_eq!(rows.len(), 3);
        let mut overrides = 0;
        for row in rows {
            let content: serde_json::Value = serde_json::from_str(&row.content).unwrap();
            let start = row.created_at;
            assert_eq!(content["started_at"], start);
            let end = content["completed_at"].as_i64().unwrap();
            assert!(end >= start);
            let segment: Vec<_> = frames
                .iter()
                .filter(|f| {
                    f["msg_id"] == row.id && f["type"] == if row.r#type == "text" { "content" } else { "thinking" }
                })
                .collect();
            assert!(segment.len() >= 2);
            assert!(segment[0]["data"].get("completed_at").is_none());
            let mut closures = 0;
            for frame in segment {
                assert_eq!(frame["created_at"], start);
                assert_eq!(frame["data"]["started_at"], start);
                if frame["replace"] == true {
                    overrides += 1;
                    assert_eq!(frame["hidden"], row.hidden);
                    if !row.hidden {
                        assert_eq!(frame["data"]["content"], format!("{}b", "a".repeat(21)));
                    }
                }
                if frame["data"].get("completed_at").is_some() {
                    assert_eq!(frame["data"]["completed_at"], end);
                    closures += 1;
                    if row.r#type == "thinking" {
                        assert_eq!(frame["data"]["duration"], end - start);
                        assert_eq!(content["duration_ms"], end - start);
                    }
                }
            }
            assert_eq!(closures, if row.r#type == "text" && rewrite { 2 } else { 1 });
        }
        assert_eq!(overrides, if rewrite { 2 } else { 0 });
    }
}

#[tokio::test]
async fn stream_relay_does_not_invent_completion_for_legacy_terminal_rows() {
    let (repo, _db) = setup_repo().await;
    let legacy = json!({"call_id":"old","name":"read","status":"completed"});
    repo.insert_message(
        "system_default_user",
        &aionui_db::models::MessageRow {
            id: "old".into(),
            msg_id: Some("old".into()),
            conversation_id: "conv-1".into(),
            r#type: "tool_call".into(),
            content: legacy.to_string(),
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: 1234,
            backend_turn_id: None,
        },
    )
    .await
    .unwrap();
    let frames = relay_frames(&repo, vec![json!({"type":"tool_call","data":legacy})]).await;
    assert_eq!(frames[0]["created_at"], 1234);
    assert!(frames[0]["data"].get("completed_at").is_none());
    let rows = history(&repo).await;
    assert_eq!(rows[0].created_at, 1234);
    let content: serde_json::Value = serde_json::from_str(&rows[0].content).unwrap();
    assert!(content.get("completed_at").is_none());
}
