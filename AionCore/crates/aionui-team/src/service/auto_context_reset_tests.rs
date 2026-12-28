use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aionui_ai_agent::agent_task::{IAgentTask, IMockAgent};
use aionui_ai_agent::protocol::events::{FinishEventData, TextEventData};
use aionui_ai_agent::types::{BuildTaskOptions, SendMessageData};
use aionui_ai_agent::{AgentError, AgentInstance, AgentSendError, AgentStreamEvent, IWorkerTaskManager};
use aionui_api_types::{
    AgentErrorCode, AgentStreamErrorData, ContextHandoffState, ContextResetRequest, TeamAgentInput, TeamToolCall,
    TeamToolName, TeamToolTransport,
};
use aionui_common::{AgentKillReason, AgentType, ConversationStatus, TimestampMs, generate_id, now_ms};
use aionui_db::models::{
    AgentMetadataRow, MessageRow, TeamTaskRow, UpdateAgentAvailabilitySnapshotParams, UpdateAgentHandshakeParams,
    UpsertAgentMetadataParams,
};
use aionui_db::{DbError, IAgentMetadataRepository, IConversationRepository, ITeamRepository, UpdateTeamParams};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::{AutoResetBlockReason, ExpectedModuleLock};
use crate::error::TeamError;
use crate::mailbox::DEPUTY_ASSIGNMENT_SENDER;
use crate::ports::{
    AgentTurnExecutionError, AgentTurnExecutionPort, AgentTurnOutcome, AgentTurnRequest, AgentTurnStarted,
    AgentTurnStatus,
};
use crate::service::TeamSessionService;
use crate::session::TeamSession;
use crate::test_utils::workspace_harness::{
    FullMockTeamRepo, MockConversationRepo, RecordingBroadcaster, build_workspace_harness_service_with_metadata,
    single_agent_team_request,
};
use crate::tool_executor::TeamToolContext;
use crate::types::{ContextGovernanceState, MailboxMessageType, TeamAgent, TeammateRole};

const USER: &str = "user1";
const SCRIPTED: &str = "t05-scripted-turn";
const TIMEOUT: Duration = Duration::from_secs(10);

struct StreamAgent {
    id: String,
    events: broadcast::Sender<AgentStreamEvent>,
}

#[async_trait]
impl IAgentTask for StreamAgent {
    fn agent_type(&self) -> AgentType {
        AgentType::Acp
    }

    fn conversation_id(&self) -> &str {
        &self.id
    }

    fn workspace(&self) -> &str {
        ""
    }

    fn status(&self) -> Option<ConversationStatus> {
        Some(ConversationStatus::Finished)
    }

    fn last_activity_at(&self) -> TimestampMs {
        now_ms()
    }

    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.events.subscribe()
    }

    async fn send_message(&self, _data: SendMessageData) -> Result<(), AgentSendError> {
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    fn kill(&self, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
}

impl IMockAgent for StreamAgent {}

struct StreamTasks {
    tasks: Mutex<HashMap<String, Arc<StreamAgent>>>,
    conversations: Arc<MockConversationRepo>,
}

impl StreamTasks {
    fn ensure(&self, id: &str) -> Arc<StreamAgent> {
        self.tasks
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_insert_with(|| {
                Arc::new(StreamAgent {
                    id: id.to_owned(),
                    events: broadcast::channel(64).0,
                })
            })
            .clone()
    }
}

#[async_trait]
impl IWorkerTaskManager for StreamTasks {
    fn get_task(&self, id: &str) -> Option<AgentInstance> {
        self.tasks
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .map(|task| AgentInstance::Mock(task))
    }

    async fn get_or_build_task(&self, id: &str, _options: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        Ok(AgentInstance::Mock(self.ensure(id)))
    }

    fn kill(&self, id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.tasks.lock().unwrap().remove(id);
        Ok(())
    }

    fn kill_and_wait(&self, id: &str, reason: Option<AgentKillReason>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        self.kill(id, reason).unwrap();
        Box::pin(std::future::ready(()))
    }

    fn kill_and_wait_checked(
        &self,
        id: &str,
        reason: Option<AgentKillReason>,
    ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send>> {
        let fail = self.conversations.get_extra(id).is_some_and(|extra| {
            extra["mock_fail_kill_backend"].is_string() && extra["mock_fail_kill_backend"] == extra["backend"]
        });
        let result = if fail {
            Err(AgentError::internal("simulated unconfirmed runtime shutdown"))
        } else {
            self.kill(id, reason)
        };
        Box::pin(std::future::ready(result))
    }

    async fn clear(&self) {
        self.tasks.lock().unwrap().clear();
    }

    fn active_count(&self) -> usize {
        self.tasks.lock().unwrap().len()
    }

    fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Default)]
struct TurnAction {
    cause: Option<aionui_common::TurnEndCause>,
    fail: bool,
    status: Option<AgentTurnStatus>,
    events: Vec<AgentStreamEvent>,
    next_anchor: Option<String>,
}

struct RunningTurn {
    injected_rules: Option<String>,
    content: String,
    finish: oneshot::Sender<TurnAction>,
}

impl RunningTurn {
    fn finish(self, action: TurnAction) {
        self.finish
            .send(action)
            .unwrap_or_else(|_| panic!("scripted turn exited early"));
    }
}

struct ScriptedTurns {
    tasks: Arc<StreamTasks>,
    conversations: Arc<MockConversationRepo>,
    started: mpsc::UnboundedSender<RunningTurn>,
}

#[async_trait]
impl AgentTurnExecutionPort for ScriptedTurns {
    async fn run_agent_turn(&self, request: AgentTurnRequest) -> Result<AgentTurnOutcome, AgentTurnExecutionError> {
        let script = request.content.contains(SCRIPTED);
        let task = script.then(|| self.tasks.ensure(&request.conversation_id));
        let turn_id = generate_id();
        if let Some(on_started) = request.on_started.as_ref() {
            on_started(AgentTurnStarted {
                team_run_id: request.team_run_id.clone(),
                slot_id: request.slot_id.clone(),
                role: request.role.clone(),
                conversation_id: request.conversation_id.clone(),
                turn_id: turn_id.clone(),
            })
            .await;
        }
        let mut cause = None;
        let mut status = None;
        if let Some(task) = task {
            let (finish, receive) = oneshot::channel();
            self.started
                .send(RunningTurn {
                    injected_rules: self
                        .conversations
                        .get_extra(&request.conversation_id)
                        .and_then(|extra| extra["preset_context"].as_str().map(str::to_owned)),
                    content: request.content,
                    finish,
                })
                .unwrap_or_else(|_| panic!("test dropped the turn receiver"));
            let action = receive.await.expect("test dropped the running turn");
            if action.fail {
                return Err(AgentTurnExecutionError::Failed {
                    reason: "scripted dispatch failure".into(),
                });
            }
            cause = action.cause;
            status = action.status;
            let row = self
                .conversations
                .get(&request.user_id, &request.conversation_id)
                .await
                .unwrap()
                .unwrap();
            let mut extra: Value = serde_json::from_str(&row.extra).unwrap();
            if let Some(anchor) = action.next_anchor {
                extra["mock_acp_session_id"] = json!(anchor);
            } else if extra["mock_acp_session_id"].is_null() {
                extra["mock_acp_session_id"] = json!(generate_id());
            }
            self.conversations
                .update(
                    &request.user_id,
                    &request.conversation_id,
                    &aionui_db::ConversationRowUpdate {
                        extra: Some(extra.to_string()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            for event in action.events {
                let _ = task.events.send(event);
            }
            let _ = task.events.send(AgentStreamEvent::Finish(FinishEventData::default()));
        }
        Ok(AgentTurnOutcome {
            end_cause: cause.unwrap_or(if status == Some(AgentTurnStatus::Failed) {
                aionui_common::TurnEndCause::Failed
            } else {
                aionui_common::TurnEndCause::Completed
            }),
            conversation_id: request.conversation_id,
            turn_id,
            status: status.unwrap_or(AgentTurnStatus::Completed),
            runtime: None,
            delivery_attempts: Default::default(),
            compaction_delta: 0,
        })
    }
}

struct StubCliMetadataRepo;

impl StubCliMetadataRepo {
    fn rows() -> [AgentMetadataRow; 4] {
        [
            ("codex", "acp", "agent-full-access"),
            ("claude", "acp", "bypassPermissions"),
            ("qwen", "acp", "yolo"),
            ("antigravity", "antigravity", "yolo"),
        ]
        .map(|(backend, agent_type, yolo_id)| AgentMetadataRow {
            id: backend.to_owned(),
            user_id: None,
            icon: None,
            name: backend.to_owned(),
            name_i18n: None,
            description: None,
            description_i18n: None,
            backend: Some(backend.to_owned()),
            agent_type: agent_type.to_owned(),
            agent_source: "builtin".to_owned(),
            agent_source_info: None,
            enabled: true,
            command: None,
            args: None,
            env: None,
            native_skills_dirs: None,
            skill_delivery: None,
            behavior_policy: None,
            yolo_id: Some(yolo_id.to_owned()),
            agent_capabilities: None,
            auth_methods: None,
            config_options: None,
            available_modes: None,
            available_models: None,
            available_commands: None,
            sort_order: 0,
            last_check_status: None,
            last_check_kind: None,
            last_check_error_code: None,
            last_check_error_message: None,
            last_check_guidance: None,
            last_check_latency_ms: None,
            last_check_at: None,
            last_success_at: None,
            last_failure_at: None,
            command_override: None,
            env_override: None,
            created_at: 0,
            updated_at: 0,
        })
    }
}

#[async_trait]
impl IAgentMetadataRepository for StubCliMetadataRepo {
    async fn list_all(&self) -> Result<Vec<AgentMetadataRow>, DbError> {
        Ok(Vec::from(Self::rows()))
    }

    async fn list_all_for_user(&self, _user_id: &str) -> Result<Vec<AgentMetadataRow>, DbError> {
        self.list_all().await
    }

    async fn get(&self, id: &str) -> Result<Option<AgentMetadataRow>, DbError> {
        Ok(Self::rows().into_iter().find(|row| row.id == id))
    }

    async fn get_for_user(&self, _user_id: &str, id: &str) -> Result<Option<AgentMetadataRow>, DbError> {
        self.get(id).await
    }

    async fn find_by_source_and_name(
        &self,
        agent_source: &str,
        name: &str,
    ) -> Result<Option<AgentMetadataRow>, DbError> {
        Ok(Self::rows()
            .into_iter()
            .find(|row| row.agent_source == agent_source && row.name == name))
    }

    async fn find_by_source_and_name_for_user(
        &self,
        _user_id: &str,
        agent_source: &str,
        name: &str,
    ) -> Result<Option<AgentMetadataRow>, DbError> {
        self.find_by_source_and_name(agent_source, name).await
    }

    async fn find_builtin_by_backend(&self, backend: &str) -> Result<Option<AgentMetadataRow>, DbError> {
        Ok(Self::rows()
            .into_iter()
            .find(|row| row.backend.as_deref() == Some(backend)))
    }

    async fn find_builtin_by_backend_for_user(
        &self,
        _user_id: &str,
        backend: &str,
    ) -> Result<Option<AgentMetadataRow>, DbError> {
        self.find_builtin_by_backend(backend).await
    }

    async fn upsert(&self, _params: &UpsertAgentMetadataParams<'_>) -> Result<AgentMetadataRow, DbError> {
        Err(DbError::NotFound("stub metadata is read-only".into()))
    }

    async fn upsert_for_user(
        &self,
        _user_id: &str,
        params: &UpsertAgentMetadataParams<'_>,
    ) -> Result<AgentMetadataRow, DbError> {
        self.upsert(params).await
    }

    async fn apply_handshake(
        &self,
        _id: &str,
        _params: &UpdateAgentHandshakeParams<'_>,
    ) -> Result<Option<AgentMetadataRow>, DbError> {
        Ok(None)
    }

    async fn apply_handshake_for_user(
        &self,
        _user_id: &str,
        id: &str,
        params: &UpdateAgentHandshakeParams<'_>,
    ) -> Result<Option<AgentMetadataRow>, DbError> {
        self.apply_handshake(id, params).await
    }

    async fn update_availability_snapshot(
        &self,
        _id: &str,
        _params: &UpdateAgentAvailabilitySnapshotParams<'_>,
    ) -> Result<Option<AgentMetadataRow>, DbError> {
        Ok(None)
    }

    async fn update_availability_snapshot_for_user(
        &self,
        _user_id: &str,
        id: &str,
        params: &UpdateAgentAvailabilitySnapshotParams<'_>,
    ) -> Result<Option<AgentMetadataRow>, DbError> {
        self.update_availability_snapshot(id, params).await
    }

    async fn update_agent_overrides(
        &self,
        _id: &str,
        _command_override: Option<&str>,
        _env_override: Option<&str>,
    ) -> Result<(), DbError> {
        Ok(())
    }

    async fn update_agent_overrides_for_user(
        &self,
        _user_id: &str,
        id: &str,
        command_override: Option<&str>,
        env_override: Option<&str>,
    ) -> Result<(), DbError> {
        self.update_agent_overrides(id, command_override, env_override).await
    }

    async fn set_enabled(&self, _id: &str, _enabled: bool) -> Result<bool, DbError> {
        Ok(false)
    }

    async fn set_enabled_for_user(&self, _user_id: &str, id: &str, enabled: bool) -> Result<bool, DbError> {
        self.set_enabled(id, enabled).await
    }

    async fn delete(&self, _id: &str) -> Result<bool, DbError> {
        Ok(false)
    }

    async fn delete_for_user(&self, _user_id: &str, id: &str) -> Result<bool, DbError> {
        self.delete(id).await
    }
}

fn scripted_service(
    repo: &Arc<FullMockTeamRepo>,
    conversations: &Arc<MockConversationRepo>,
    broadcaster: &Arc<RecordingBroadcaster>,
) -> (Arc<TeamSessionService>, mpsc::UnboundedReceiver<RunningTurn>) {
    let (started, turns) = mpsc::unbounded_channel();
    let tasks = Arc::new(StreamTasks {
        tasks: Mutex::default(),
        conversations: conversations.clone(),
    });
    let port = Arc::new(ScriptedTurns {
        tasks: tasks.clone(),
        conversations: conversations.clone(),
        started,
    });
    (
        build_workspace_harness_service_with_metadata(
            repo.clone(),
            conversations.clone(),
            broadcaster.clone(),
            tasks,
            port,
            Arc::new(StubCliMetadataRepo),
        ),
        turns,
    )
}

struct Fixture {
    service: Arc<TeamSessionService>,
    repo: Arc<FullMockTeamRepo>,
    conversations: Arc<MockConversationRepo>,
    broadcaster: Arc<RecordingBroadcaster>,
    turns: mpsc::UnboundedReceiver<RunningTurn>,
    workspace: tempfile::TempDir,
    team_id: String,
    lead: TeamAgent,
    worker: TeamAgent,
}

impl Fixture {
    async fn new(backend: &str) -> Self {
        let repo = Arc::new(FullMockTeamRepo::new());
        let conversations = Arc::new(MockConversationRepo::new());
        let broadcaster = Arc::new(RecordingBroadcaster::new());
        let (service, turns) = scripted_service(&repo, &conversations, &broadcaster);
        let workspace = tempfile::tempdir().unwrap();
        let mut request = single_agent_team_request("context reset");
        request.workspace = Some(workspace.path().to_str().unwrap().to_owned());
        request.agents[0].backend = Some(
            match backend {
                "antigravity" => "antigravity",
                "aionrs" => "aionrs",
                _ => "acp",
            }
            .into(),
        );
        request.agents.push(TeamAgentInput {
            name: "Worker".into(),
            role: "teammate".into(),
            backend: Some("acp".into()),
            model: "claude".into(),
            assistant_id: None,
            conversation_id: None,
        });
        let created = service.create_team(USER, request).await.unwrap();
        let mut team = service.load_owned_team(USER, &created.id).await.unwrap();
        let lead = team
            .agents
            .iter_mut()
            .find(|agent| agent.role == TeammateRole::Lead)
            .unwrap();
        lead.backend = backend.to_owned();
        let lead = lead.clone();
        let worker = team
            .agents
            .iter()
            .find(|agent| agent.role == TeammateRole::Teammate)
            .unwrap()
            .clone();
        repo.update_team(
            USER,
            &created.id,
            &UpdateTeamParams {
                agents: Some(serde_json::to_string(&team.agents).unwrap()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        Self {
            service,
            repo,
            conversations,
            broadcaster,
            turns,
            workspace,
            team_id: created.id,
            lead,
            worker,
        }
    }

    async fn ensure(&self) -> Arc<TeamSession> {
        self.service.ensure_session(USER, &self.team_id).await.unwrap();
        self.service.published_session(&self.team_id).unwrap()
    }

    async fn restart(&mut self) -> Arc<TeamSession> {
        self.service.stop_session(USER, &self.team_id).await.unwrap();
        (self.service, self.turns) = scripted_service(&self.repo, &self.conversations, &self.broadcaster);
        self.ensure().await
    }

    async fn next_turn(&mut self) -> RunningTurn {
        tokio::time::timeout(TIMEOUT, self.turns.recv()).await.unwrap().unwrap()
    }

    async fn queue_worker(&self, text: &str) {
        self.service
            .send_agent_message_from_agent(&self.team_id, &self.lead.slot_id, &self.worker.slot_id, text, None)
            .await
            .unwrap();
    }

    async fn patch_conversation(&self, agent: &TeamAgent, patch: Value) {
        self.service
            .conversation_port
            .patch_runtime_config(&agent.conversation_id, patch)
            .await
            .unwrap();
    }

    fn conversation(&self, agent: &TeamAgent) -> Value {
        self.conversations.get_extra(&agent.conversation_id).unwrap()
    }

    async fn governance(&self) -> ContextGovernanceState {
        self.service
            .load_owned_team(USER, &self.team_id)
            .await
            .unwrap()
            .agents
            .into_iter()
            .find(|agent| agent.slot_id == self.worker.slot_id)
            .unwrap()
            .context_governance
    }

    async fn mutate_governance(&self, mutate: impl FnOnce(&mut ContextGovernanceState)) {
        self.service
            .mutate_agent_context_governance(USER, &self.team_id, &self.worker.slot_id, false, |_, _deputy, gov| {
                mutate(gov);
            })
            .await
            .unwrap();
    }

    async fn lock(&self, task: &str) {
        self.service
            .lock_agent_after_module_completion(USER, &self.team_id, &self.worker.slot_id, task, "Module")
            .await
            .unwrap();
    }

    async fn wait_governance(&self, predicate: impl Fn(&ContextGovernanceState) -> bool) -> ContextGovernanceState {
        tokio::time::timeout(TIMEOUT, async {
            loop {
                let gov = self.governance().await;
                if predicate(&gov) {
                    return gov;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("governance condition not reached")
    }

    async fn wait_slot_idle(&self, slot_id: &str) {
        let session = self.service.published_session(&self.team_id).unwrap();
        tokio::time::timeout(TIMEOUT, async {
            while session.is_auto_reset_claiming(slot_id) || session.work_coordinator().context_reset_busy(slot_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("slot did not settle");
    }

    fn task_row(&self, id: &str, status: &str) -> TeamTaskRow {
        TeamTaskRow {
            id: id.into(),
            team_id: self.team_id.clone(),
            subject: id.into(),
            description: None,
            status: status.into(),
            owner: Some(self.worker.slot_id.clone()),
            blocked_by: "[]".into(),
            blocks: "[]".into(),
            metadata: None,
            created_at: now_ms(),
            updated_at: now_ms(),
        }
    }

    fn tool_caller(&self, session: &TeamSession, agent: &TeamAgent) -> TeamToolContext {
        TeamToolContext {
            seat: self.service.team_seats.current(USER, &agent.conversation_id).unwrap(),
            caller_role: agent.role,
            transport: TeamToolTransport::CliAssumed,
            seats: session.seats().clone(),
        }
    }

    async fn complete_with_tool(&self, session: &TeamSession, id: &str) {
        self.service
            .execute_team_tool(
                &self.tool_caller(session, &self.worker),
                TeamToolCall {
                    tool: TeamToolName::TeamTaskUpdate,
                    arguments: json!({ "task_id": id, "status": "completed" }),
                },
            )
            .await
            .unwrap();
    }

    fn write_handoff(&self) {
        let dir = self.workspace.path().join(".scratch");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("h.md"), "# Handoff\nPreserved module notes.\n").unwrap();
    }

    async fn outbound(&self, session: &TeamSession, content: &str) {
        session
            .mailbox()
            .write(
                &self.team_id,
                &self.lead.slot_id,
                &self.worker.slot_id,
                MailboxMessageType::Message,
                content,
                None,
            )
            .await
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(session) = self.service.published_session(&self.team_id) {
            session.stop();
        }
    }
}

fn text(content: &str) -> AgentStreamEvent {
    AgentStreamEvent::Text(TextEventData {
        content: content.to_owned(),
    })
}

fn no_handoff() -> ContextResetRequest {
    ContextResetRequest {
        handoff_path: None,
        idempotency_key: None,
    }
}

#[tokio::test]
async fn whitelisted_leader_reset_keeps_history_and_model_and_rebinds_with_role_prompt() {
    for backend in ["Codex", "CLAUDE", "antigravity"] {
        let mut fixture = Fixture::new(backend).await;
        let session = fixture.ensure().await;
        let response = fixture.service.get_team(USER, &fixture.team_id).await.unwrap();
        let leader = response
            .assistants
            .iter()
            .find(|agent| agent.slot_id == fixture.lead.slot_id)
            .unwrap();
        assert_eq!(leader.backend, backend);
        assert!(leader.leader_context_reset.supported, "{backend}");
        assert!(matches!(
            fixture
                .service
                .reset_agent_context(USER, &fixture.team_id, &fixture.lead.slot_id, no_handoff())
                .await,
            Err(TeamError::ContextResetLeaderNotTargetable { .. })
        ));
        assert!(matches!(
            fixture
                .service
                .reset_agent_context_from_tool(
                    &fixture.tool_caller(&session, &fixture.lead),
                    &fixture.lead.slot_id,
                    no_handoff(),
                )
                .await,
            Err(TeamError::ContextResetLeaderNotTargetable { .. })
        ));

        let conversation_id = &fixture.lead.conversation_id;
        let history = MessageRow {
            id: "retained-message".into(),
            conversation_id: conversation_id.clone(),
            msg_id: Some("retained-message".into()),
            r#type: "text".into(),
            content: json!({ "content": "existing history" }).to_string(),
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: now_ms(),
            backend_turn_id: None,
        };
        fixture.conversations.insert_message(USER, &history).await.unwrap();
        fixture
            .patch_conversation(&fixture.lead, json!({ "current_model_id": "test-model" }))
            .await;
        set_pending_rules(&fixture, &fixture.lead, "bbbbbbbb", "B").await;
        fixture
            .patch_conversation(&fixture.lead, json!({"mock_live_rules":"C"}))
            .await;
        let old_id = fixture.conversation(&fixture.lead)["mock_acp_session_id"].clone();

        fixture
            .service
            .reset_leader_context(USER, &fixture.team_id, &fixture.lead.slot_id, no_handoff())
            .await
            .unwrap();
        let after_reset = fixture.conversation(&fixture.lead);
        assert!(after_reset["mock_acp_session_id"].is_null());
        assert_eq!(after_reset["current_model_id"], "test-model");
        let saved = fixture
            .conversations
            .get_message_by_msg_id(USER, conversation_id, "retained-message", "text")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.content, history.content);

        session
            .send_message_to_agent(&fixture.lead.slot_id, SCRIPTED, None)
            .await
            .unwrap();
        let turn = fixture.next_turn().await;
        assert!(turn.content.contains("## Team Governance"));
        assert_eq!(turn.injected_rules.as_deref(), Some("C"));
        assert!(!turn.content.contains("[助手规则更新"));
        assert!(
            session
                .scheduler()
                .get_agent(&fixture.lead.slot_id)
                .await
                .unwrap()
                .context_governance
                .pending_rules_delivery
                .is_none()
        );
        assert!(turn.content.contains("# You are the Team Leader"));
        assert!(turn.content.contains("Name: Lead"));
        assert!(turn.content.contains(&format!("Slot ID: {}", fixture.lead.slot_id)));
        assert!(turn.content.contains("team_members"));
        turn.finish(TurnAction::default());
        fixture.wait_slot_idle(&fixture.lead.slot_id).await;
        let new_id = fixture.conversation(&fixture.lead)["mock_acp_session_id"].clone();
        assert!(new_id.is_string());
        assert_ne!(new_id, old_id);

        session
            .send_message_to_agent(&fixture.lead.slot_id, SCRIPTED, None)
            .await
            .unwrap();
        let turn = fixture.next_turn().await;
        assert!(!turn.content.contains("## Team Governance"));
        turn.finish(TurnAction::default());
        fixture.wait_slot_idle(&fixture.lead.slot_id).await;
        assert_eq!(fixture.conversation(&fixture.lead)["mock_acp_session_id"], new_id);
    }
}

#[tokio::test]
async fn nonwhitelisted_leaders_and_leaders_without_an_acp_row_are_rejected() {
    for (backend, missing_row) in [("aionrs", false), ("qwen", false), ("Codex", true)] {
        let fixture = Fixture::new(backend).await;
        if missing_row {
            fixture
                .patch_conversation(&fixture.lead, json!({ "mock_has_acp_session": false }))
                .await;
        }
        let before = fixture.conversation(&fixture.lead);
        let response = fixture.service.get_team(USER, &fixture.team_id).await.unwrap();
        let leader = response
            .assistants
            .iter()
            .find(|agent| agent.slot_id == fixture.lead.slot_id)
            .unwrap();
        assert!(!leader.leader_context_reset.supported);
        assert!(matches!(
            fixture
                .service
                .reset_leader_context(USER, &fixture.team_id, &fixture.lead.slot_id, no_handoff())
                .await,
            Err(TeamError::MemberUnsupported { .. })
        ));
        assert_eq!(fixture.conversation(&fixture.lead), before);
    }
}

#[tokio::test]
async fn typed_dead_session_and_successful_anchor_swap_each_reinject_worker_role() {
    let mut fixture = Fixture::new("Codex").await;
    fixture.ensure().await;
    let error = AgentStreamEvent::Error(AgentStreamErrorData {
        code: Some(AgentErrorCode::UserAgentSessionNotFound),
        ..Default::default()
    });
    let steps = [
        (true, TurnAction::default()),
        (
            false,
            TurnAction {
                events: vec![error],
                ..Default::default()
            },
        ),
        (true, TurnAction::default()),
        (
            false,
            TurnAction {
                next_anchor: Some("replayed-on-fresh-thread".into()),
                ..Default::default()
            },
        ),
        (true, TurnAction::default()),
    ];
    for (expected_role, action) in steps {
        fixture.queue_worker(SCRIPTED).await;
        let turn = fixture.next_turn().await;
        assert_eq!(turn.content.contains("## Team Governance"), expected_role);
        assert_eq!(turn.content.contains("# You are a Team Member"), expected_role);
        if expected_role {
            assert!(turn.content.contains(&fixture.lead.slot_id));
        }
        turn.finish(action);
        fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    }
    fixture
        .patch_conversation(&fixture.worker, json!({ "mock_acp_session_id": null }))
        .await;
    fixture.queue_worker(SCRIPTED).await;
    let turn = fixture.next_turn().await;
    assert!(turn.content.contains("## Team Governance"));
    turn.finish(TurnAction::default());
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
}

#[tokio::test]
async fn deputy_keeps_milestone_context_and_lead_can_reset_it_with_a_handoff() {
    let mut fixture = Fixture::new("Codex").await;
    fixture.write_handoff();
    let implementer = fixture
        .service
        .add_agent(
            USER,
            &fixture.team_id,
            aionui_api_types::AddAgentRequest {
                name: "Implementer".into(),
                role: "teammate".into(),
                backend: Some("acp".into()),
                model: "claude".into(),
                assistant_id: None,
            },
        )
        .await
        .unwrap();
    let session = fixture.ensure().await;
    fixture.queue_worker(SCRIPTED).await;
    let before_promotion = fixture.next_turn().await;
    assert!(!before_promotion.content.contains("## Deputy Leader Duties"));
    fixture
        .service
        .set_deputy(USER, &fixture.team_id, Some(&fixture.worker.slot_id))
        .await
        .unwrap();
    before_promotion.finish(TurnAction::default());
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    let promoted_anchor = fixture.conversation(&fixture.worker)["mock_acp_session_id"].clone();
    let prior_runtime_events = fixture
        .broadcaster
        .events_by_name("team.agentRuntimeStatusChanged")
        .len();

    fixture.repo.push_task(fixture.task_row("milestone-one", "in_progress"));
    fixture.repo.push_task(fixture.task_row("milestone-two", "pending"));
    fixture.queue_worker(SCRIPTED).await;
    let first = fixture.next_turn().await;
    assert!(
        fixture.broadcaster.events_by_name("team.agentRuntimeStatusChanged")[prior_runtime_events..]
            .iter()
            .any(|event| event.data["slot_id"] == fixture.worker.slot_id && event.data["status"] == "pending")
    );
    assert!(first.content.contains("## Deputy Leader Duties"));
    assert!(first.content.contains("After 2 context compactions"));
    assert!(first.content.contains("[handoff] <path.md>"));
    assert!(first.content.contains("milestone-one"));
    assert!(first.content.contains("milestone-two"));
    assert!(first.content.contains("milestone report target"));
    assert_eq!(
        fixture.conversation(&fixture.worker)["mock_acp_session_id"],
        promoted_anchor
    );
    let broadcaster = Arc::clone(&fixture.broadcaster);
    let lead_slot_id = fixture.lead.slot_id.clone();
    let lead_turns = || {
        broadcaster
            .events_by_name("team.childTurnStarted")
            .into_iter()
            .filter(|event| event.data["slot_id"] == lead_slot_id)
            .count()
    };
    fixture.wait_slot_idle(&fixture.lead.slot_id).await;
    let lead_turns_before_assignment = lead_turns();
    assert!(matches!(
        session.member_runtimes().snapshot(&implementer.slot_id),
        crate::member_runtime::MemberRuntimeSnapshot::Absent
    ));
    let deputy = fixture.tool_caller(&session, &fixture.worker);
    fixture
        .service
        .execute_team_tool(
            &deputy,
            TeamToolCall {
                tool: TeamToolName::TeamTaskCreate,
                arguments: json!({"subject": "Implement milestone one", "owner": implementer.slot_id}),
            },
        )
        .await
        .unwrap();
    fixture
        .service
        .execute_team_tool(
            &deputy,
            TeamToolCall {
                tool: TeamToolName::TeamSendMessage,
                arguments: json!({"to":implementer.slot_id, "message": SCRIPTED}),
            },
        )
        .await
        .unwrap();
    first.finish(TurnAction::default());
    let implementation = fixture.next_turn().await;
    assert!(implementation.content.contains("Daily report target: Worker"));
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    assert_eq!(lead_turns(), lead_turns_before_assignment);
    implementation.finish(TurnAction::default());
    fixture.wait_slot_idle(&implementer.slot_id).await;
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    assert!(fixture.repo.messages_snapshot().iter().any(|row| {
        row.from_agent_id == implementer.slot_id
            && row.to_agent_id == fixture.worker.slot_id
            && row.msg_type == "idle_notification"
    }));
    fixture.complete_with_tool(&session, "milestone-one").await;
    let governance = fixture.governance().await;
    assert!(!governance.awaiting_context_reset);
    assert_eq!(governance.context_reset_epoch, 0);
    let old_anchor = fixture.conversation(&fixture.worker)["mock_acp_session_id"].clone();
    assert_eq!(old_anchor, "anchor");

    let leader = fixture.tool_caller(&session, &fixture.lead);
    let rejected = fixture
        .service
        .execute_team_tool(
            &leader,
            TeamToolCall {
                tool: TeamToolName::TeamClearAgentContext,
                arguments: json!({"slot_id":fixture.worker.slot_id,"handoff_path":"missing.md"}),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        rejected.details.unwrap()["code"],
        aionui_api_types::ContextResetDiagnostic::HandoffPathUnavailable.as_str(),
    );
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], old_anchor);

    let reset = fixture
        .service
        .execute_team_tool(
            &leader,
            TeamToolCall {
                tool: TeamToolName::TeamClearAgentContext,
                arguments: json!({"slot_id":fixture.worker.slot_id,"handoff_path":".scratch/h.md"}),
            },
        )
        .await
        .unwrap();
    assert_eq!(reset["action"], "agent_context_reset");
    let extra = fixture.conversation(&fixture.worker);
    assert_eq!(extra["mock_handoff_read"], "# Handoff\nPreserved module notes.\n");
    assert!(
        extra["mock_handoff_role_prompt"]
            .as_str()
            .unwrap()
            .contains("## Deputy Leader Duties")
    );
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    fixture.queue_worker(SCRIPTED).await;
    let resumed = fixture.next_turn().await;
    assert!(resumed.content.contains("milestone-two"));
    assert!(resumed.content.contains("milestone report target"));
    resumed.finish(TurnAction::default());
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    fixture.complete_with_tool(&session, "milestone-two").await;
    assert!(!fixture.governance().await.awaiting_context_reset);
}

#[tokio::test]
async fn context_resets_after_deputy_assignment_leave_passive_mail_unread_without_waking() {
    let fixture = Fixture::new("Codex").await;
    fixture.write_handoff();
    let session = fixture.ensure().await;
    fixture
        .service
        .set_deputy(USER, &fixture.team_id, Some(&fixture.worker.slot_id))
        .await
        .unwrap();
    let targets = [&fixture.worker, &fixture.lead];
    for target in targets {
        session
            .mailbox()
            .write(
                &fixture.team_id,
                &target.slot_id,
                "other-slot",
                MailboxMessageType::IdleNotification,
                "A teammate is idle",
                None,
            )
            .await
            .unwrap();
    }
    let worker_reset = fixture
        .service
        .execute_team_tool(
            &fixture.tool_caller(&session, &fixture.lead),
            TeamToolCall {
                tool: TeamToolName::TeamClearAgentContext,
                arguments: json!({"slot_id":fixture.worker.slot_id,"handoff_path":".scratch/h.md"}),
            },
        )
        .await
        .unwrap();
    assert_eq!(worker_reset["preserved_unread_count"], 0);
    assert_eq!(
        fixture.conversation(&fixture.worker)["mock_handoff_read"],
        "# Handoff\nPreserved module notes.\n"
    );

    let lead_reset = fixture
        .service
        .reset_leader_context(USER, &fixture.team_id, &fixture.lead.slot_id, no_handoff())
        .await
        .unwrap();
    assert_eq!(lead_reset.state.preserved_unread_count, 0);

    for target in targets {
        let slot = &target.slot_id;
        assert!(session.work_coordinator().context_reset_gate(slot).is_none());
        assert!(
            matches!(
                session.prepare_next_batch(slot).await.unwrap(),
                crate::session::PrepareBatchResult::Quiescent
            ),
            "passive mailbox rows queued RecoveryDrain for {slot}"
        );
        let unread = session.mailbox().peek_unread(&fixture.team_id, slot).await.unwrap();
        assert_eq!(unread.len(), 2);
        assert!(unread.iter().any(|row| row.from_agent_id == DEPUTY_ASSIGNMENT_SENDER));
        assert!(
            unread
                .iter()
                .any(|row| row.msg_type == MailboxMessageType::IdleNotification)
        );
    }
    assert!(fixture.broadcaster.events_by_name("team.childTurnStarted").is_empty());
}

#[tokio::test]
async fn deputy_revoked_during_a_turn_auto_resets_after_module_completion() {
    let mut fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    fixture
        .service
        .set_deputy(USER, &fixture.team_id, Some(&fixture.worker.slot_id))
        .await
        .unwrap();
    fixture
        .repo
        .push_task(fixture.task_row("module-after-revocation", "in_progress"));
    fixture.queue_worker(SCRIPTED).await;
    let turn = fixture.next_turn().await;

    fixture.service.set_deputy(USER, &fixture.team_id, None).await.unwrap();
    fixture.complete_with_tool(&session, "module-after-revocation").await;
    assert!(fixture.governance().await.awaiting_context_reset);
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");
    turn.finish(TurnAction::default());

    let gov = fixture.wait_governance(|gov| gov.context_reset_epoch == 1).await;
    assert!(!gov.awaiting_context_reset);
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    assert!(fixture.conversation(&fixture.worker)["mock_acp_session_id"].is_null());
    assert!(fixture.repo.messages_snapshot().iter().any(|row| {
        row.to_agent_id == fixture.worker.slot_id
            && row.from_agent_id == DEPUTY_ASSIGNMENT_SENDER
            && row.content.contains("assignment has been cleared")
            && !row.read
    }));
}

#[tokio::test]
async fn idle_deputy_tool_calls_enforce_target_guards_and_live_revocation() {
    let mut fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    let member = fixture
        .service
        .add_agent(
            USER,
            &fixture.team_id,
            aionui_api_types::AddAgentRequest {
                name: "Implementer".into(),
                role: "teammate".into(),
                backend: Some("acp".into()),
                model: "claude".into(),
                assistant_id: None,
            },
        )
        .await
        .unwrap();

    let updated = fixture
        .service
        .set_deputy(USER, &fixture.team_id, Some(&fixture.worker.slot_id))
        .await
        .unwrap();
    assert_eq!(updated.assistants.iter().filter(|agent| agent.deputy).count(), 1);
    assert_eq!(
        fixture.broadcaster.events_by_name("team.deputyChanged")[0].data["user_id"],
        USER
    );
    assert_eq!(
        fixture.broadcaster.events_by_name("team.deputyChanged")[0].data["deputy_slot_id"],
        fixture.worker.slot_id
    );
    assert!(
        fixture
            .repo
            .messages_snapshot()
            .iter()
            .filter(|row| row.content.contains("is now the Deputy Leader"))
            .all(|row| !row.read)
    );

    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    // Attach the fixture seat through its normal runtime path.
    fixture.queue_worker("read duties").await;
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    let deputy = fixture.tool_caller(&session, &fixture.worker);
    assert_eq!(
        deputy.current_role(session.scheduler()).await,
        Some(aionui_api_types::TeamToolRole::Deputy),
    );
    let live_service = Arc::downgrade(&fixture.service);
    let allowed_tools = crate::tool_executor::TeamToolExecutor::new(session.scheduler(), &live_service)
        .list_tools(&deputy)
        .await;
    let tools = [
        TeamToolName::TeamClearAgentContext,
        TeamToolName::TeamRetryAgentHandoff,
        TeamToolName::TeamInterruptAgent,
        TeamToolName::TeamRenameAgent,
    ];
    let arguments = |tool, slot: &str| match tool {
        TeamToolName::TeamInterruptAgent => json!({"slot_id":slot,"message":"redirect"}),
        TeamToolName::TeamRenameAgent => json!({"slot_id":slot,"new_name":"Implementer renamed"}),
        _ => json!({"slot_id":slot}),
    };
    for (tool, lead_error) in tools.into_iter().zip([
        "TEAM_CONTEXT_RESET_LEADER_NOT_TARGETABLE",
        "TEAM_CONTEXT_RESET_LEADER_NOT_TARGETABLE",
        "cannot interrupt the team lead",
        "cannot rename the team lead",
    ]) {
        assert!(allowed_tools.iter().any(|descriptor| descriptor.name == tool.as_str()));
        let own = fixture
            .service
            .execute_team_tool(
                &deputy,
                TeamToolCall {
                    tool,
                    arguments: arguments(tool, &fixture.worker.slot_id),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            serde_json::to_value(own.code).unwrap(),
            "TEAM_TOOL_SELF_TARGET_FORBIDDEN"
        );
        let lead = fixture
            .service
            .execute_team_tool(
                &deputy,
                TeamToolCall {
                    tool,
                    arguments: arguments(tool, &fixture.lead.slot_id),
                },
            )
            .await
            .unwrap_err();
        assert!(lead.message.contains(lead_error) || lead.details.is_some_and(|details| details["code"] == lead_error));
    }
    for tool in [TeamToolName::TeamSpawnAgent, TeamToolName::TeamShutdownAgent] {
        let denied = fixture
            .service
            .execute_team_tool(
                &deputy,
                TeamToolCall {
                    tool,
                    arguments: json!({}),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code, aionui_api_types::TeamToolErrorCode::PermissionDenied);
        assert_eq!(denied.message, format!("Only Lead can use {}", tool.as_str()));
    }
    for tool in [TeamToolName::TeamRenameAgent, TeamToolName::TeamInterruptAgent] {
        fixture
            .service
            .execute_team_tool(
                &deputy,
                TeamToolCall {
                    tool,
                    arguments: arguments(tool, &member.slot_id),
                },
            )
            .await
            .unwrap();
    }

    fixture.queue_worker(SCRIPTED).await;
    let active_deputy_turn = fixture.next_turn().await;
    fixture.service.set_deputy(USER, &fixture.team_id, None).await.unwrap();
    for tool in tools {
        let denied = fixture
            .service
            .execute_team_tool(
                &deputy,
                TeamToolCall {
                    tool,
                    arguments: arguments(tool, &member.slot_id),
                },
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code, aionui_api_types::TeamToolErrorCode::PermissionDenied);
    }
    active_deputy_turn.finish(TurnAction::default());
}

#[tokio::test]
async fn a_dormant_member_cannot_become_deputy_during_removal() {
    let fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    let slot_id = fixture.worker.slot_id.clone();
    assert!(matches!(
        session.member_runtimes().snapshot(&slot_id),
        crate::member_runtime::MemberRuntimeSnapshot::Absent
    ));
    let seat = session
        .seats()
        .rotate(&slot_id, &fixture.worker.conversation_id, false)
        .unwrap();
    let revoked = session.seats().cancellation_token(&seat);
    let commit = session.seats().begin_commit(&seat).await.unwrap();
    let service = fixture.service.clone();
    let team_id = fixture.team_id.clone();
    let removal_slot_id = slot_id.clone();
    let removal = tokio::spawn(async move { service.remove_agent(USER, &team_id, &removal_slot_id).await });
    tokio::time::timeout(TIMEOUT, revoked.cancelled())
        .await
        .expect("removal should revoke the old seat");
    let rejected = tokio::time::timeout(
        TIMEOUT,
        fixture.service.set_deputy(USER, &fixture.team_id, Some(&slot_id)),
    )
    .await
    .expect("the roster should stay responsive while waiting for the old seat");
    assert!(matches!(rejected, Err(TeamError::DeputyTargetInvalid)));
    drop(commit);
    removal.await.unwrap().unwrap();
}

#[tokio::test]
async fn deputy_reopens_a_module_and_repairs_an_ordinary_members_handoff() {
    let fixture = Fixture::new("Codex").await;
    fixture.write_handoff();
    let session = fixture.ensure().await;
    let added = fixture
        .service
        .add_agent(
            USER,
            &fixture.team_id,
            aionui_api_types::AddAgentRequest {
                name: "Deputy".into(),
                role: "teammate".into(),
                backend: Some("acp".into()),
                model: "claude".into(),
                assistant_id: None,
            },
        )
        .await
        .unwrap();
    fixture
        .service
        .set_deputy(USER, &fixture.team_id, Some(&added.slot_id))
        .await
        .unwrap();
    session
        .send_message_to_agent(&added.slot_id, "Begin coordination", None)
        .await
        .unwrap();
    fixture.wait_slot_idle(&added.slot_id).await;
    let deputy_agent = session.scheduler().get_agent(&added.slot_id).await.unwrap();
    let deputy = fixture.tool_caller(&session, &deputy_agent);

    fixture.repo.push_task(fixture.task_row("same-module", "completed"));
    fixture.lock("same-module").await;
    fixture
        .service
        .execute_team_tool(
            &deputy,
            TeamToolCall {
                tool: TeamToolName::TeamTaskUpdate,
                arguments: json!({"task_id":"same-module","status":"in_progress"}),
            },
        )
        .await
        .unwrap();
    assert!(!fixture.governance().await.awaiting_context_reset);
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");

    fixture.lock("blocked-module").await;
    fixture
        .mutate_governance(|governance| {
            governance.auto_reset_attempted_epoch = Some(governance.context_reset_epoch);
            governance.auto_reset_blocked_reason = Some(AutoResetBlockReason::MissingPath);
        })
        .await;
    fixture
        .repo
        .push_task(fixture.task_row("deferred-deputy-task", "pending"));
    fixture
        .service
        .record_deferred_wake_task(USER, &fixture.team_id, &fixture.worker.slot_id, "deferred-deputy-task")
        .await
        .unwrap();
    fixture
        .patch_conversation(
            &fixture.worker,
            json!({
                "mock_handoff_fails": true, "mock_handoff_bind_on_failure": true,
            }),
        )
        .await;
    let failed = fixture
        .service
        .execute_team_tool(
            &deputy,
            TeamToolCall {
                tool: TeamToolName::TeamClearAgentContext,
                arguments: json!({"slot_id":fixture.worker.slot_id,"handoff_path":".scratch/h.md"}),
            },
        )
        .await
        .unwrap();
    assert_eq!(failed["handoff_state"], "failed_awaiting_retry");

    fixture
        .patch_conversation(&fixture.worker, json!({"mock_handoff_fails": false}))
        .await;
    let retried = fixture
        .service
        .execute_team_tool(
            &deputy,
            TeamToolCall {
                tool: TeamToolName::TeamRetryAgentHandoff,
                arguments: json!({"slot_id":fixture.worker.slot_id}),
            },
        )
        .await
        .unwrap();
    assert_eq!(retried["handoff_state"], "version_read");
    fixture
        .wait_governance(|governance| {
            !governance.awaiting_context_reset && governance.deferred_wake_task_ids.is_empty()
        })
        .await;
    assert_eq!(
        fixture.conversation(&fixture.worker)["mock_handoff_read"],
        "# Handoff\nPreserved module notes.\n"
    );
    assert!(fixture.repo.messages_snapshot().iter().any(|row| {
        row.to_agent_id == fixture.worker.slot_id
            && row.content.contains("Task assigned to you (#deferred-deputy-task)")
    }));
}

#[tokio::test]
async fn completed_module_without_handoff_clears_anchor_and_dispatches_deferred_work() {
    let mut fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    fixture.repo.push_task(fixture.task_row("module", "in_progress"));
    fixture.repo.push_task(fixture.task_row("downstream", "pending"));
    fixture.queue_worker(SCRIPTED).await;
    let turn = fixture.next_turn().await;

    let worker_caller = fixture.tool_caller(&session, &fixture.worker);
    assert!(matches!(
        session
            .verify_tool_caller(Some(&worker_caller), "team_clear_agent_context")
            .await,
        Err(TeamError::LeaderOnly(_))
    ));
    set_pending_rules(&fixture, &fixture.worker, "bbbbbbbb", "B").await;
    fixture
        .patch_conversation(&fixture.worker, json!({"mock_live_rules":"C"}))
        .await;
    fixture.complete_with_tool(&session, "module").await;
    assert!(fixture.governance().await.awaiting_context_reset);
    fixture
        .service
        .record_deferred_wake_task(USER, &fixture.team_id, &fixture.worker.slot_id, "downstream")
        .await
        .unwrap();
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");
    turn.finish(TurnAction {
        events: vec![text("module done")],
        ..Default::default()
    });

    let gov = fixture
        .wait_governance(|gov| gov.context_reset_epoch == 1 && gov.deferred_wake_task_ids.is_empty())
        .await;
    assert!(gov.pending_rules_delivery.is_none());
    assert_eq!(fixture.conversation(&fixture.worker)["preset_context"], "C");
    assert!(!gov.awaiting_context_reset);
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    assert!(fixture.conversation(&fixture.worker)["mock_acp_session_id"].is_null());
    assert!(fixture.repo.messages_snapshot().iter().any(|row| {
        row.to_agent_id == fixture.worker.slot_id && row.content.contains("Task assigned to you (#downstream)")
    }));
    for _ in 0..2 {
        fixture.ensure().await;
        fixture.service.get_team(USER, &fixture.team_id).await.unwrap();
    }
    assert_eq!(fixture.governance().await.context_reset_epoch, 1);
    assert_eq!(
        fixture.conversation(&fixture.worker)["mock_anchor_control"]["anchor_epoch"],
        1
    );
}

#[tokio::test]
async fn queued_fix_finishes_first_and_cannot_replace_original_completion_sources() {
    let mut fixture = Fixture::new("Codex").await;
    fixture.write_handoff();
    let session = fixture.ensure().await;
    fixture.queue_worker(SCRIPTED).await;
    let completion = fixture.next_turn().await;
    fixture.lock("module").await;
    fixture.outbound(&session, "[handoff] .scratch/h.md").await;
    fixture.queue_worker("[fix] t05-scripted-turn").await;
    completion.finish(TurnAction {
        events: vec![
            text("[handoff] ignored.md"),
            AgentStreamEvent::SegmentBreak,
            text("[handoff] .scratch/h.md"),
        ],
        ..Default::default()
    });

    let fix = fixture.next_turn().await;
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");
    let gov = fixture.governance().await;
    assert!(gov.awaiting_context_reset);
    assert!(gov.auto_reset_turn_started_at_ms.is_some());
    assert!(gov.auto_reset_last_outbound_message_id.is_some());
    assert_eq!(
        gov.auto_reset_last_assistant_text.as_deref(),
        Some("[handoff] .scratch/h.md")
    );
    fixture.outbound(&session, "[handoff] missing-from-fix.md").await;
    fix.finish(TurnAction {
        events: vec![text("[handoff] also-from-fix.md")],
        ..Default::default()
    });

    fixture.wait_governance(|gov| gov.context_reset_epoch == 1).await;
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    let extra = fixture.conversation(&fixture.worker);
    assert_eq!(
        std::path::PathBuf::from(extra["mock_handoff_path"].as_str().unwrap()),
        fixture.workspace.path().join(".scratch").join("h.md")
    );
    assert_eq!(extra["mock_handoff_read"], "# Handoff\nPreserved module notes.\n");
    assert_eq!(extra["mock_acp_session_id"], "handoff-1");
    assert!(
        extra["mock_handoff_role_prompt"]
            .as_str()
            .unwrap()
            .contains("## Team Governance")
    );
    let gov = fixture.governance().await;
    assert!(gov.auto_reset_turn_started_at_ms.is_none());
    assert!(gov.auto_reset_last_assistant_text.is_none());
    assert!(gov.auto_reset_last_outbound_message_id.is_none());
}

#[tokio::test]
async fn explicit_bad_handoffs_preserve_old_anchor_emit_block_and_clear_on_recovery() {
    for (assistant, outbound, reason, candidates) in [
        (
            "[handoff] .scratch/h.md",
            Some("[handoff]"),
            AutoResetBlockReason::MissingPath,
            vec![".scratch/h.md"],
        ),
        (
            "[handoff] left.md",
            Some("[handoff] right.md"),
            AutoResetBlockReason::AmbiguousPaths,
            vec!["right.md", "left.md"],
        ),
        (
            "[handoff] missing.md",
            None,
            AutoResetBlockReason::UnreadableFile,
            vec!["missing.md"],
        ),
        (
            "[handoff] empty.md",
            None,
            AutoResetBlockReason::UnreadableFile,
            vec!["empty.md"],
        ),
    ] {
        let mut fixture = Fixture::new("Codex").await;
        fixture.write_handoff();
        std::fs::write(fixture.workspace.path().join("empty.md"), " \n").unwrap();
        let session = fixture.ensure().await;
        let old_anchor = fixture.conversation(&fixture.worker)["mock_acp_session_id"].clone();
        fixture.queue_worker(SCRIPTED).await;
        let turn = fixture.next_turn().await;
        fixture.lock("blocked module").await;
        if let Some(outbound) = outbound {
            fixture.outbound(&session, outbound).await;
        }
        turn.finish(TurnAction {
            events: vec![text(assistant)],
            ..Default::default()
        });

        let gov = fixture
            .wait_governance(|gov| gov.auto_reset_blocked_reason.is_some())
            .await;
        fixture.wait_slot_idle(&fixture.worker.slot_id).await;
        assert_eq!(gov.auto_reset_attempted_epoch, Some(0));
        assert_eq!(gov.auto_reset_blocked_reason, Some(reason));
        assert_eq!(gov.auto_reset_candidate_paths, candidates);
        assert!(gov.awaiting_context_reset);
        assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], old_anchor);
        assert!(fixture.conversation(&fixture.worker)["mock_anchor_control"].is_null());
        assert!(
            fixture
                .broadcaster
                .events_by_name("team.agentGovernanceChanged")
                .iter()
                .any(|event| {
                    event.data["slot_id"] == fixture.worker.slot_id
                        && event.data["auto_reset_blocked_reason"] == json!(reason)
                        && event.data["auto_reset_attempted_epoch"] == 0
                })
        );
        fixture.ensure().await;
        assert_eq!(fixture.governance().await.auto_reset_blocked_reason, Some(reason));
        let notices = fixture
            .repo
            .messages_snapshot()
            .into_iter()
            .filter(|row| {
                row.to_agent_id == fixture.lead.slot_id
                    && row.from_agent_id == "team_system"
                    && row.content.contains("team_clear_agent_context")
                    && row.content.contains(&fixture.worker.slot_id)
            })
            .collect::<Vec<_>>();
        assert_eq!(notices.len(), 1);
        let reason_key = serde_json::to_value(reason).unwrap();
        assert!(notices[0].content.contains(reason_key.as_str().unwrap()));
        assert!(candidates.iter().all(|path| notices[0].content.contains(path)));

        if reason == AutoResetBlockReason::AmbiguousPaths {
            fixture
                .service
                .unlock_agent_after_task_reopen(USER, &fixture.team_id, &fixture.worker.slot_id)
                .await
                .unwrap();
            assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], old_anchor);
            assert_eq!(fixture.governance().await.context_reset_epoch, 0);
        } else {
            fixture
                .service
                .reset_agent_context(
                    USER,
                    &fixture.team_id,
                    &fixture.worker.slot_id,
                    ContextResetRequest {
                        handoff_path: Some(".scratch/h.md".into()),
                        idempotency_key: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                fixture.conversation(&fixture.worker)["mock_acp_session_id"],
                "handoff-1"
            );
        }
        let clean = fixture.governance().await;
        assert!(!clean.awaiting_context_reset);
        assert!(clean.auto_reset_attempted_epoch.is_none());
        assert!(clean.auto_reset_blocked_reason.is_none());
        assert!(clean.auto_reset_candidate_paths.is_empty());
        assert!(clean.auto_reset_turn_started_at_ms.is_none());
        assert!(clean.auto_reset_last_assistant_text.is_none());
        assert!(clean.auto_reset_last_outbound_message_id.is_none());
        assert!(
            fixture
                .broadcaster
                .events_by_name("team.agentGovernanceChanged")
                .iter()
                .any(|event| {
                    event.data["slot_id"] == fixture.worker.slot_id
                        && event.data["awaiting_context_reset"] == false
                        && event.data.get("auto_reset_blocked_reason") == Some(&Value::Null)
                        && event.data["auto_reset_candidate_paths"] == json!([])
                })
        );
    }
}

#[tokio::test]
async fn yellow_light_with_module_still_in_progress_never_claims_reset() {
    let mut fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    fixture.repo.push_task(fixture.task_row("ongoing", "in_progress"));
    fixture
        .service
        .record_agent_compaction_delta(USER, &fixture.team_id, &fixture.worker.slot_id, 2)
        .await
        .unwrap();
    fixture.queue_worker(SCRIPTED).await;
    let turn = fixture.next_turn().await;
    assert!(turn.content.contains("上下文黄灯收尾提醒"));
    turn.finish(TurnAction {
        events: vec![text("[handoff] missing.md")],
        ..Default::default()
    });
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    fixture.ensure().await;
    assert!(!session.maybe_spawn_auto_context_reset(&fixture.worker.slot_id).await);
    let gov = fixture.governance().await;
    assert_eq!(gov.compaction_count, 2);
    assert_eq!(gov.context_reset_epoch, 0);
    assert!(!gov.awaiting_context_reset);
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");
}

#[tokio::test]
async fn boot_sweep_supports_dormant_empty_mailbox_and_persisted_assistant_sources() {
    for source in ["empty", "mailbox", "cached-assistant", "assistant-read-port"] {
        let mut fixture = Fixture::new("Codex").await;
        fixture.write_handoff();
        fixture.lock("offline module").await;
        match source {
            "empty" => {}
            "mailbox" => {
                crate::mailbox::Mailbox::new(fixture.repo.clone())
                    .write(
                        &fixture.team_id,
                        &fixture.lead.slot_id,
                        &fixture.worker.slot_id,
                        MailboxMessageType::Message,
                        "[handoff] .scratch/h.md",
                        None,
                    )
                    .await
                    .unwrap();
            }
            "cached-assistant" => {
                fixture
                    .mutate_governance(|gov| {
                        gov.auto_reset_last_assistant_text = Some("[handoff] .scratch/h.md".into())
                    })
                    .await;
            }
            "assistant-read-port" => {
                fixture
                    .patch_conversation(
                        &fixture.worker,
                        json!({
                            "mock_latest_assistant_text": "handoff_path: .scratch/h.md",
                            "mock_latest_assistant_at_ms": now_ms(),
                        }),
                    )
                    .await;
            }
            _ => unreachable!(),
        }

        fixture.restart().await;
        let gov = fixture.wait_governance(|gov| gov.context_reset_epoch == 1).await;
        assert!(!gov.awaiting_context_reset);
        fixture.wait_slot_idle(&fixture.worker.slot_id).await;
        let extra = fixture.conversation(&fixture.worker);
        if source == "empty" {
            assert!(extra["mock_acp_session_id"].is_null());
            assert!(extra["mock_handoff_read"].is_null());
        } else {
            assert_eq!(extra["mock_acp_session_id"], "handoff-1");
            assert_eq!(extra["mock_handoff_read"], "# Handoff\nPreserved module notes.\n");
        }
        fixture.ensure().await;
        assert_eq!(
            fixture.conversation(&fixture.worker)["mock_anchor_control"]["anchor_epoch"],
            1
        );
    }
}

#[tokio::test]
async fn boot_sweep_repairs_a_committed_key_without_clearing_the_bound_anchor_again() {
    let mut fixture = Fixture::new("Codex").await;
    fixture.lock("module").await;
    let team = fixture.service.load_owned_team(USER, &fixture.team_id).await.unwrap();
    let worker = team
        .agents
        .iter()
        .find(|agent| agent.slot_id == fixture.worker.slot_id)
        .unwrap();
    let key = ExpectedModuleLock::for_agent(worker)
        .unwrap()
        .key(&fixture.team_id, &fixture.worker.slot_id);
    fixture
        .patch_conversation(
            &fixture.worker,
            json!({
                "mock_acp_session_id": "already-bound",
                "mock_anchor_control": {
                    "anchor_epoch": 8,
                    "active_attach_attempt": 1,
                    "active_reset_request_id": key,
                    "idempotency_key": key,
                    "idempotency_scope": "team"
                }
            }),
        )
        .await;
    fixture.repo.push_task(fixture.task_row("downstream", "pending"));
    fixture
        .service
        .record_deferred_wake_task(USER, &fixture.team_id, &fixture.worker.slot_id, "downstream")
        .await
        .unwrap();

    fixture.restart().await;
    fixture
        .wait_governance(|gov| gov.context_reset_epoch == 1 && gov.deferred_wake_task_ids.is_empty())
        .await;
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    let extra = fixture.conversation(&fixture.worker);
    assert_eq!(extra["mock_acp_session_id"], "already-bound");
    assert_eq!(extra["mock_anchor_control"]["anchor_epoch"], 8);
    assert!(fixture.repo.messages_snapshot().iter().any(|row| {
        row.to_agent_id == fixture.worker.slot_id && row.content.contains("Task assigned to you (#downstream)")
    }));
}

#[tokio::test]
async fn reopened_lock_rejects_inflight_target_and_recompletion_uses_a_new_key() {
    let fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    fixture.lock("module").await;
    let old_target = fixture
        .service
        .reset_target(USER, &fixture.team_id, &fixture.worker.slot_id, None)
        .await
        .unwrap();
    let old_lock = ExpectedModuleLock::for_agent(&old_target.agent).unwrap();
    let old_key = old_lock.key(&fixture.team_id, &fixture.worker.slot_id);
    fixture
        .service
        .unlock_agent_after_task_reopen(USER, &fixture.team_id, &fixture.worker.slot_id)
        .await
        .unwrap();
    fixture.lock("module").await;
    assert_eq!(fixture.governance().await.context_reset_epoch, 0);

    assert!(matches!(
        fixture
            .service
            .reset_automatic_context(
                old_target,
                &session,
                old_lock,
                ContextResetRequest {
                    handoff_path: None,
                    idempotency_key: Some(old_key.clone())
                },
                None,
            )
            .await,
        Err(TeamError::ContextResetInterrupted)
    ));
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");

    fixture
        .patch_conversation(
            &fixture.worker,
            json!({
                "mock_anchor_control": {
                    "anchor_epoch": 1,
                    "active_attach_attempt": 1,
                    "active_reset_request_id": old_key,
                    "idempotency_key": old_key,
                    "idempotency_scope": "team"
                }
            }),
        )
        .await;
    fixture.ensure().await;
    fixture.wait_governance(|gov| gov.context_reset_epoch == 1).await;
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    let extra = fixture.conversation(&fixture.worker);
    assert_ne!(extra["mock_anchor_control"]["idempotency_key"], old_key);
    assert_eq!(extra["mock_anchor_control"]["anchor_epoch"], 2);
    assert!(extra["mock_acp_session_id"].is_null());
}

#[tokio::test]
async fn failed_automatic_handoff_notifies_the_leader_with_or_without_a_bound_anchor() {
    for bind in [false, true] {
        let mut fixture = Fixture::new("Codex").await;
        fixture.write_handoff();
        fixture.lock("offline module").await;
        fixture
            .mutate_governance(|gov| gov.auto_reset_last_assistant_text = Some("[handoff] .scratch/h.md".into()))
            .await;
        fixture
            .patch_conversation(
                &fixture.worker,
                json!({
                    "mock_handoff_fails": true,
                    "mock_handoff_bind_on_failure": bind,
                }),
            )
            .await;
        fixture.restart().await;
        fixture.wait_governance(|gov| gov.context_reset_epoch == 1).await;
        tokio::time::timeout(TIMEOUT, async {
            loop {
                if fixture.repo.messages_snapshot().iter().any(|row| {
                    row.to_agent_id == fixture.lead.slot_id
                        && row.from_agent_id == "team_system"
                        && row.content.contains("交接读取失败")
                        && row.content.contains(&fixture.worker.slot_id)
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("leader did not receive automatic handoff failure notice");
        let response = fixture.service.get_team(USER, &fixture.team_id).await.unwrap();
        let worker = response
            .assistants
            .iter()
            .find(|agent| agent.slot_id == fixture.worker.slot_id)
            .unwrap();
        let reset = &worker.context_reset_state.as_ref().unwrap().state;
        assert_eq!(reset.handoff_state, ContextHandoffState::FailedAwaitingRetry);
        assert_eq!(reset.new_backend_session_id.is_some(), bind);
        assert!(worker.auto_reset_attempted_epoch.is_none());
    }
}

#[tokio::test]
async fn unconfirmed_automatic_handoff_notifies_governance_and_appears_in_members_until_retried() {
    let mut fixture = Fixture::new("Codex").await;
    fixture.write_handoff();
    fixture.lock("offline module").await;
    fixture
        .mutate_governance(|gov| gov.auto_reset_last_assistant_text = Some("[handoff] .scratch/h.md".into()))
        .await;
    fixture
        .patch_conversation(&fixture.worker, json!({"mock_handoff_unconfirmed": true}))
        .await;
    let completion_lock = fixture.governance().await;
    let session = fixture.restart().await;
    fixture.wait_governance(|gov| gov.context_reset_epoch == 1).await;
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if fixture.repo.messages_snapshot().iter().any(|row| {
                row.to_agent_id == fixture.lead.slot_id
                    && row.from_agent_id == "team_system"
                    && row.content.contains("pending_probe_confirmation")
                    && row.content.contains("team_retry_agent_handoff")
                    && row.content.contains(&fixture.worker.slot_id)
                    && row.content.contains("h.md")
            }) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("leader did not receive the unconfirmed handoff notice");
    fixture.wait_slot_idle(&fixture.lead.slot_id).await;

    let caller = fixture.tool_caller(&session, &fixture.lead);
    let list_members = || {
        fixture.service.execute_team_tool(
            &caller,
            TeamToolCall {
                tool: TeamToolName::TeamMembers,
                arguments: json!({}),
            },
        )
    };
    let members = list_members().await.unwrap();
    assert!(members[0].get("handoff_state").is_none());
    assert!(members[0].get("handoff_path").is_none());
    assert_eq!(members[1]["slot_id"], fixture.worker.slot_id);
    assert_eq!(members[1]["handoff_state"], "pending_probe_confirmation");
    assert_eq!(
        Path::new(members[1]["handoff_path"].as_str().unwrap()),
        fixture.workspace.path().join(".scratch").join("h.md"),
    );
    assert_eq!(members[1]["awaiting_context_reset"], false);

    // Replay the completion lock while keeping the committed anchor and live handoff receipt.
    let anchor_before_recovery = fixture.conversation(&fixture.worker)["mock_anchor_control"].clone();
    tokio::time::timeout(TIMEOUT, async {
        while session.is_auto_reset_claiming(&fixture.worker.slot_id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    fixture.mutate_governance(|gov| *gov = completion_lock).await;
    assert!(session.maybe_spawn_auto_context_reset(&fixture.worker.slot_id).await);
    tokio::time::timeout(TIMEOUT, async {
        while session.is_auto_reset_claiming(&fixture.worker.slot_id) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fixture.governance().await.context_reset_epoch, 1);
    assert_eq!(
        fixture.conversation(&fixture.worker)["mock_anchor_control"],
        anchor_before_recovery
    );
    assert_eq!(
        fixture
            .repo
            .messages_snapshot()
            .iter()
            .filter(|row| {
                row.to_agent_id == fixture.lead.slot_id
                    && row.from_agent_id == "team_system"
                    && row.content.contains("pending_probe_confirmation")
                    && row.content.contains("team_retry_agent_handoff")
            })
            .count(),
        2
    );

    fixture
        .patch_conversation(&fixture.worker, json!({"mock_handoff_unconfirmed": false}))
        .await;
    fixture
        .service
        .execute_team_tool(
            &caller,
            TeamToolCall {
                tool: TeamToolName::TeamRetryAgentHandoff,
                arguments: json!({"slot_id": fixture.worker.slot_id}),
            },
        )
        .await
        .unwrap();
    let members = list_members().await.unwrap();
    assert!(members[1].get("handoff_state").is_none());
    assert!(members[1].get("handoff_path").is_none());
}

#[tokio::test]
async fn deputy_yellow_notifies_lead_at_idle_and_escalates_once() {
    let mut fixture = Fixture::new("Codex").await;
    fixture.write_handoff();
    let session = fixture.ensure().await;
    fixture
        .service
        .set_deputy(USER, &fixture.team_id, Some(&fixture.worker.slot_id))
        .await
        .unwrap();
    let lead_notices = |fixture: &Fixture| {
        fixture
            .repo
            .messages_snapshot()
            .into_iter()
            .filter(|row| {
                row.to_agent_id == fixture.lead.slot_id
                    && row.from_agent_id == "team_system"
                    && row.content.contains("【副队长上下文黄灯告警】")
            })
            .collect::<Vec<_>>()
    };
    fixture.queue_worker(SCRIPTED).await;
    let working = fixture.next_turn().await;
    fixture
        .service
        .record_agent_compaction_delta(USER, &fixture.team_id, &fixture.worker.slot_id, 2)
        .await
        .unwrap();
    assert!(lead_notices(&fixture).is_empty());

    fixture.queue_worker(SCRIPTED).await;
    working.finish(TurnAction {
        events: vec![text("[handoff] .scratch/h.md")],
        ..Default::default()
    });
    let queued = fixture.next_turn().await;
    assert!(lead_notices(&fixture).is_empty());
    assert!(queued.content.contains("【副队长上下文黄灯提醒】"));
    assert!(queued.content.contains("[milestone]"));
    assert!(queued.content.contains("[handoff] <path.md>"));
    assert!(!queued.content.contains("系统会在安全点自动切换新上下文"));
    queued.finish(TurnAction::default());

    for count in 2..=4 {
        let expected = if count == 2 { 1 } else { 2 };
        if count > 2 {
            fixture
                .service
                .record_agent_compaction_delta(USER, &fixture.team_id, &fixture.worker.slot_id, 1)
                .await
                .unwrap();
            fixture.queue_worker(SCRIPTED).await;
            let turn = fixture.next_turn().await;
            assert_eq!(turn.content.contains("【副队长上下文黄灯提醒】"), count == 3);
            assert_eq!(turn.content.contains("升级提醒"), count == 3);
            turn.finish(TurnAction::default());
        }
        tokio::time::timeout(TIMEOUT, async {
            while lead_notices(&fixture).len() < expected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("deputy notice was not delivered at idle");
        fixture.wait_slot_idle(&fixture.worker.slot_id).await;
        assert_eq!(lead_notices(&fixture).len(), expected);
        assert!(lead_notices(&fixture)[expected - 1].content.contains(".scratch/h.md"));
        assert!(!session.work_coordinator().context_reset_busy(&fixture.worker.slot_id));
    }

    fixture.wait_slot_idle(&fixture.lead.slot_id).await;
    fixture
        .service
        .send_message(USER, &fixture.team_id, SCRIPTED, None)
        .await
        .unwrap();
    let lead_turn = fixture.next_turn().await;
    assert!(lead_turn.content.contains("【副队长上下文黄灯告警】"));
    assert!(lead_turn.content.contains(&fixture.worker.slot_id));
    assert!(lead_turn.content.contains("4 次"));
    assert!(lead_turn.content.contains(".scratch/h.md"));
    lead_turn.finish(TurnAction::default());
    fixture.wait_slot_idle(&fixture.lead.slot_id).await;

    fixture
        .service
        .reset_agent_context(USER, &fixture.team_id, &fixture.worker.slot_id, no_handoff())
        .await
        .unwrap();
    let gov = fixture.governance().await;
    assert_eq!((gov.context_reset_epoch, gov.compaction_count), (1, 0));
    let serialized = serde_json::to_value(gov).unwrap();
    assert!(serialized.get("deputy_yellow_reminded_level").is_none());
    assert!(serialized.get("deputy_yellow_lead_notified_level").is_none());
    assert!(serialized.get("deputy_yellow_handoff_path").is_none());

    fixture
        .service
        .record_agent_compaction_delta(USER, &fixture.team_id, &fixture.worker.slot_id, 2)
        .await
        .unwrap();
    fixture.queue_worker(SCRIPTED).await;
    let next_epoch = fixture.next_turn().await;
    assert!(next_epoch.content.contains("【副队长上下文黄灯提醒】"));
    assert!(!next_epoch.content.contains("升级提醒"));
    next_epoch.finish(TurnAction::default());
    tokio::time::timeout(TIMEOUT, async {
        while lead_notices(&fixture).len() < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deputy did not notify again in the new epoch");
}

async fn set_pending_rules(f: &Fixture, agent: &TeamAgent, sha: &str, content: &str) {
    f.patch_conversation(agent, json!({"preset_context":content})).await;
    f.service
        .mutate_agent_context_governance(USER, &f.team_id, &agent.slot_id, false, |_, _deputy, g| {
            g.pending_rules_delivery = Some(crate::types::PendingRulesDelivery {
                sha256: sha.into(),
                requested_at_ms: 1,
            });
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn role_and_member_take_pending_rules_once_on_the_next_noncommand_turn() {
    let mut fixture = Fixture::new("codex").await;
    let session = fixture.ensure().await;
    for agent in [fixture.lead.clone(), fixture.worker.clone()] {
        session
            .send_message_to_agent(&agent.slot_id, SCRIPTED, None)
            .await
            .unwrap();
        let active = fixture.next_turn().await;
        assert!(!active.content.contains("[助手规则更新"));
        set_pending_rules(&fixture, &agent, "123456789abcd", "RULE-B").await;
        active.finish(TurnAction::default());
        fixture.wait_slot_idle(&agent.slot_id).await;
        session.scheduler().require_role_prompt(&agent.slot_id).await.unwrap();
        session
            .send_message_to_agent(&agent.slot_id, SCRIPTED, None)
            .await
            .unwrap();
        let next = fixture.next_turn().await;
        let rule = next.content.find("[助手规则更新 · sha256:12345678]").unwrap();
        assert!(next.content.find("## Team Governance").unwrap() < rule);
        assert!(rule < next.content.find("## New Messages").unwrap());
        assert!(next.content.contains("<assistant_rules>\nRULE-B\n</assistant_rules>"));
        next.finish(TurnAction::default());
        fixture.wait_slot_idle(&agent.slot_id).await;
        session
            .send_message_to_agent(&agent.slot_id, SCRIPTED, None)
            .await
            .unwrap();
        let after = fixture.next_turn().await;
        assert!(!after.content.contains("[助手规则更新"));
        after.finish(TurnAction::default());
        fixture.wait_slot_idle(&agent.slot_id).await;
    }
}

#[tokio::test]
async fn long_message_preview_survives_sender_reset_until_full_wake_succeeds() {
    check_long_message_redelivery(None).await;
}

#[tokio::test]
async fn long_message_preview_survives_sender_reset_and_failed_full_wake() {
    check_long_message_redelivery(Some(TurnAction {
        fail: true,
        ..Default::default()
    }))
    .await;
}

#[tokio::test]
async fn long_message_preview_survives_sender_reset_and_failed_turn() {
    check_long_message_redelivery(Some(TurnAction {
        status: Some(AgentTurnStatus::Failed),
        ..Default::default()
    }))
    .await;
}

async fn check_long_message_redelivery(first_failure: Option<TurnAction>) {
    let mut f = Fixture::new("codex").await;
    let session = f.ensure().await;
    let lead = f.lead.slot_id.clone();
    let sender = f.worker.slot_id.clone();
    let active_batch = || {
        session
            .work_coordinator()
            .slot_snapshot(&lead)
            .unwrap()
            .active_batch
            .unwrap()
    };
    session.send_message_to_agent(&lead, SCRIPTED, None).await.unwrap();
    let current = f.next_turn().await;

    // A short control row makes a missing observation path fail this test, too.
    let body = format!("{SCRIPTED}\n{}\nB2-FINAL-DECISION-MARKER", "决策📨".repeat(1_500));
    for content in ["short control", &body] {
        f.service
            .send_agent_message_from_agent(&f.team_id, &sender, &lead, content, None)
            .await
            .unwrap();
    }
    let unread = session.mailbox().peek_unread(&f.team_id, &lead).await.unwrap();
    let short = unread.iter().find(|row| row.content == "short control").unwrap();
    let original = unread.iter().find(|row| row.content == body).unwrap();
    let inbox = f
        .service
        .execute_team_tool(
            &f.tool_caller(&session, &f.lead),
            TeamToolCall {
                tool: TeamToolName::TeamReadMessages,
                arguments: json!({}),
            },
        )
        .await
        .unwrap();
    let preview = inbox["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["message_id"] == original.id)
        .expect("the active turn must see the long row");
    assert_eq!(preview["from_slot"], sender);
    assert_eq!(preview["content_truncated"], true);
    let prefix: String = body.chars().take(4_000).collect();
    assert_eq!(preview["content"], format!("{prefix}\n[truncated]"));
    let batch = active_batch();
    assert_eq!(batch.observed_message_ids, [short.id.clone()]);
    assert!(!batch.mailbox_message_ids.contains(&original.id));
    assert!(
        session
            .mailbox()
            .peek_unread(&f.team_id, &lead)
            .await
            .unwrap()
            .iter()
            .any(|row| row.id == original.id)
    );

    assert!(f.conversation(&f.worker)["mock_acp_session_id"].is_string());
    let reset = f
        .service
        .reset_agent_context(USER, &f.team_id, &sender, no_handoff())
        .await
        .unwrap();
    assert_eq!(reset.reset_status, aionui_api_types::TeamContextResetStatus::Completed);
    assert!(f.conversation(&f.worker)["mock_acp_session_id"].is_null());
    current.finish(TurnAction::default());

    // The wake text carries the sender and body. Its active batch holds the row ID.
    for action in first_failure.into_iter().chain([TurnAction::default()]) {
        let wake = f.next_turn().await;
        assert!(wake.content.contains(&format!("- From `{sender}` [message]: {body}\n")));
        assert_eq!(active_batch().mailbox_message_ids, [original.id.clone()]);
        let pending = session.mailbox().peek_unread(&f.team_id, &lead).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, original.id);
        assert_eq!(pending[0].from_agent_id, sender);
        assert_eq!(pending[0].content, body);
        wake.finish(action);
    }
    f.wait_slot_idle(&lead).await;
    let history = session.mailbox().get_history(&f.team_id, &lead, None).await.unwrap();
    let delivered = history.iter().find(|row| row.id == original.id).unwrap();
    assert!(
        delivered.read,
        "only the successful full wake acknowledges the original row"
    );
}

#[tokio::test]
async fn failed_delivery_restores_only_the_latest_rule() {
    for supersede in [false, true] {
        let mut f = Fixture::new("codex").await;
        let session = f.ensure().await;
        set_pending_rules(&f, &f.worker, "bbbbbbbb1", "RULE-B").await;
        session
            .send_message_to_agent(&f.worker.slot_id, SCRIPTED, None)
            .await
            .unwrap();
        let turn = f.next_turn().await;
        assert!(turn.content.contains("RULE-B"));
        if supersede {
            set_pending_rules(&f, &f.worker, "cccccccc1", "RULE-C").await;
        }
        turn.finish(TurnAction {
            fail: true,
            ..Default::default()
        });
        // The coordinator immediately redelivers unread input after a failed
        // dispatch. Observe the claimed marker on that actual retry.
        let retry = f.next_turn().await;
        let expected = if supersede { "RULE-C" } else { "RULE-B" };
        assert!(
            retry
                .content
                .contains(&format!("<assistant_rules>\n{expected}\n</assistant_rules>"))
        );
        if supersede {
            assert!(!retry.content.contains("RULE-B"));
        }
        retry.finish(TurnAction::default());
        f.wait_slot_idle(&f.worker.slot_id).await;
        assert!(f.governance().await.pending_rules_delivery.is_none());
    }
}

fn switch_request(interrupt_running: bool) -> aionui_api_types::SwitchTeamDriverRequest {
    aionui_api_types::SwitchTeamDriverRequest {
        backend: "codex".into(),
        model: Some("gpt-5".into()),
        handoff_path: None,
        interrupt_running,
    }
}

#[tokio::test]
async fn active_driver_switch_preserves_work_and_cancels_only_with_confirmation() {
    let mut f = Fixture::new("claude").await;
    let session = f.ensure().await;
    let mut task = f.task_row("continued-implementation", "in_progress");
    task.owner = Some(f.lead.slot_id.clone());
    task.metadata = Some(json!({"write_vendors":["anthropic"]}).to_string());
    f.repo.push_task(task);
    let lead = &f.lead;
    session
        .send_message_to_agent(&lead.slot_id, SCRIPTED, None)
        .await
        .unwrap();
    let turn = f.next_turn().await;
    let slot = f.lead.slot_id.clone();
    assert!(matches!(
        f.service
            .switch_driver(USER, &f.team_id, &slot, switch_request(false))
            .await,
        Err(TeamError::DriverSwitchBusy)
    ));
    assert!(f.conversations.cancelled.lock().unwrap().is_empty());
    let svc = f.service.clone();
    let team = f.team_id.clone();
    let slot_id = slot.clone();
    let switch = tokio::spawn(async move { svc.switch_driver(USER, &team, &slot_id, switch_request(true)).await });
    tokio::time::timeout(TIMEOUT, async {
        while f.conversations.cancelled.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!switch.is_finished());
    turn.finish(TurnAction::default());
    let result = switch.await.unwrap().unwrap();
    assert_eq!(result.from.backend, "claude");
    assert_eq!(result.to.backend, "codex");
    assert_eq!(result.context_reset_epoch, 1);
    assert_eq!(
        f.conversations.cancelled.lock().unwrap().as_slice(),
        [f.lead.conversation_id.clone()]
    );
    let agent = session.scheduler().get_agent(&slot).await.unwrap();
    assert_eq!(agent.conversation_id, f.lead.conversation_id);
    assert_eq!(agent.driver_override.as_deref(), Some("codex"));
    assert_eq!(f.conversation(&agent)["mock_acp_session_id"], Value::Null);
    session.send_message_to_agent(&slot, SCRIPTED, None).await.unwrap();
    let next = f.next_turn().await;
    assert!(next.content.contains("## Team Governance"));
    next.finish(TurnAction::default());
    f.wait_slot_idle(&slot).await;
    let stored = session
        .scheduler()
        .list_tasks()
        .await
        .unwrap()
        .into_iter()
        .find(|task| task.id == "continued-implementation")
        .unwrap();
    assert_eq!(stored.owner.as_ref(), Some(&slot));
    assert_eq!(
        stored.metadata.unwrap()["write_vendors"],
        json!(["anthropic", "openai"])
    );
}

#[tokio::test]
async fn switch_warmup_failure_restores_the_previous_owner_and_native_anchor() {
    let f = Fixture::new("claude").await;
    let session = f.ensure().await;
    f.patch_conversation(
        &f.lead,
        json!({"mock_fail_backend":"codex","mock_acp_session_id":"old-claude-thread"}),
    )
    .await;
    let result = f
        .service
        .switch_driver(USER, &f.team_id, &f.lead.slot_id, switch_request(false))
        .await;
    assert!(matches!(result, Err(TeamError::DriverSwitchRolledBack)), "{result:?}");
    let restored = session.scheduler().get_agent(&f.lead.slot_id).await.unwrap();
    assert_eq!(restored.backend, "claude");
    assert_eq!(restored.context_governance.context_reset_epoch, 0);
    assert_eq!(f.conversation(&restored)["mock_acp_session_id"], "old-claude-thread");
    let team = f.service.load_owned_team(USER, &f.team_id).await.unwrap();
    assert_eq!(
        team.agents
            .iter()
            .find(|a| a.slot_id == f.lead.slot_id)
            .unwrap()
            .backend,
        "claude"
    );
}

#[tokio::test]
async fn switch_restores_previous_binding_when_replacement_teardown_is_unconfirmed() {
    let f = Fixture::new("claude").await;
    let session = f.ensure().await;
    f.patch_conversation(
        &f.lead,
        json!({"mock_fail_backend":"codex","mock_fail_kill_backend":"codex","mock_acp_session_id":"previous-thread"}),
    )
    .await;
    let result = f
        .service
        .switch_driver(USER, &f.team_id, &f.lead.slot_id, switch_request(false))
        .await;
    assert!(matches!(result, Err(TeamError::DriverSwitchRolledBack)), "{result:?}");
    let restored = session.scheduler().get_agent(&f.lead.slot_id).await.unwrap();
    assert_eq!(restored.backend, "claude");
    assert_eq!(f.conversation(&restored)["mock_acp_session_id"], "previous-thread");
    assert_eq!(restored.status, Some(crate::types::TeammateStatus::Error));
    assert!(matches!(
        session.member_runtimes().snapshot(&f.lead.slot_id),
        crate::member_runtime::MemberRuntimeSnapshot::Failed { failure, .. }
            if failure.classification == "member_teardown_unconfirmed"
    ));
}

#[tokio::test]
async fn switch_reports_pending_review_conflicts_and_preserves_implementation_ownership() {
    let f = Fixture::new("claude").await;
    let session = f.ensure().await;
    let mut implementation = f.task_row("implementation", "completed");
    implementation.metadata = Some(json!({"write_vendors":["openai"]}).to_string());
    f.repo.push_task(implementation);
    let mut review = f.task_row("review", "pending");
    review.subject = "[review] module".into();
    review.owner = Some(f.lead.slot_id.clone());
    review.metadata = Some(json!({"review":{"of_tasks":["implementation"]}}).to_string());
    f.repo.push_task(review);
    let result = f
        .service
        .switch_driver(USER, &f.team_id, &f.lead.slot_id, switch_request(false))
        .await
        .unwrap();
    assert_eq!(result.review_conflicts, ["review"]);
    let tasks = session.scheduler().list_tasks().await.unwrap();
    assert_eq!(
        tasks.iter().find(|t| t.id == "implementation").unwrap().owner.as_ref(),
        Some(&f.worker.slot_id)
    );
    let error = f
        .service
        .send_agent_message_from_agent(&f.team_id, &f.worker.slot_id, &f.lead.slot_id, "review this", None)
        .await
        .unwrap_err();
    assert!(matches!(error, TeamError::ReviewGuardRejected { .. }), "{error:?}");
}

#[tokio::test]
async fn manual_member_reset_loads_latest_rules_and_clears_old_pending_delivery() {
    let mut f = Fixture::new("codex").await;
    let session = f.ensure().await;
    set_pending_rules(&f, &f.worker, "bbbbbbbb", "B").await;
    f.patch_conversation(&f.worker, json!({"mock_live_rules":"C"})).await;
    f.service
        .reset_agent_context(USER, &f.team_id, &f.worker.slot_id, no_handoff())
        .await
        .unwrap();
    assert!(f.governance().await.pending_rules_delivery.is_none());
    session
        .send_message_to_agent(&f.worker.slot_id, SCRIPTED, None)
        .await
        .unwrap();
    let turn = f.next_turn().await;
    assert_eq!(turn.injected_rules.as_deref(), Some("C"));
    assert!(!turn.content.contains("[助手规则更新"));
    turn.finish(TurnAction::default());
    f.wait_slot_idle(&f.worker.slot_id).await;
}

async fn post_scripted_notice(fixture: &Fixture) -> (String, Value) {
    use crate::service::cross_team::Request;
    let svc = &fixture.service;
    let source = svc
        .create_team(USER, single_agent_team_request("sending team"))
        .await
        .unwrap();
    svc.ensure_session(USER, &source.id).await.unwrap();
    let session = svc.published_session(&source.id).unwrap();
    let sender = &source.assistants[0];
    let seat = session
        .seats()
        .rotate(&sender.slot_id, &sender.conversation_id, false)
        .unwrap();
    let req = Request::parse(
        &serde_json::to_vec(&json!({
            "target_team_id":fixture.team_id,"idempotency_key":"reset","reason":"urgent","summary":SCRIPTED
        }))
        .unwrap(),
    )
    .unwrap();
    let receipt = svc.post_notice(seat, req, || true).await.unwrap();
    (source.id, receipt)
}

#[tokio::test]
async fn cross_team_queued_notice_survives_real_leader_reset_and_reinjects_role() {
    let mut fixture = Fixture::new("Codex").await;
    let svc = fixture.service.clone();
    let root = tempfile::tempdir().unwrap();
    svc.enable_cross_team(root.path());
    let (source_id, receipt) = post_scripted_notice(&fixture).await;
    assert_eq!(receipt["status"], "queued_dormant");
    svc.reset_leader_context(USER, &fixture.team_id, &fixture.lead.slot_id, no_handoff())
        .await
        .unwrap();
    assert!(fixture.conversation(&fixture.lead)["mock_acp_session_id"].is_null());
    fixture.ensure().await;
    let turn = fixture.next_turn().await;
    assert!(turn.content.contains("# You are the Team Leader"));
    assert!(turn.content.contains("[cross-team]"));
    assert!(turn.content.contains(receipt["notice_id"].as_str().unwrap()));
    turn.finish(TurnAction::default());
    fixture.wait_slot_idle(&fixture.lead.slot_id).await;
    let snapshot = svc.notice_snapshot(USER, None).await.unwrap();
    assert_eq!(snapshot["items"][0]["status"], "woken");
    svc.stop_session(USER, &fixture.team_id).await.unwrap();
    svc.stop_session(USER, &source_id).await.unwrap();
}

#[tokio::test]
async fn cross_team_run_completes_once_with_or_without_silent_worker() {
    for delegate in [false, true] {
        let mut f = Fixture::new("Codex").await;
        let root = tempfile::tempdir().unwrap();
        f.service.enable_cross_team(root.path());
        let session = f.ensure().await;
        let (source, receipt) = post_scripted_notice(&f).await;
        let lead = f.next_turn().await;
        assert!(lead.content.contains(receipt["notice_id"].as_str().unwrap()));
        let run = session.team_run_manager().current_active_run_id().unwrap();
        if delegate {
            f.queue_worker(SCRIPTED).await;
            let worker = f.next_turn().await;
            lead.finish(TurnAction::default());
            f.wait_slot_idle(&f.lead.slot_id).await;
            assert!(f.broadcaster.events_by_name("team.runCompleted").is_empty());
            assert_eq!(session.team_run_manager().current_active_run_id(), Some(run));
            worker.finish(TurnAction::default());
            f.wait_slot_idle(&f.worker.slot_id).await;
        } else {
            lead.finish(TurnAction::default());
        }
        f.wait_slot_idle(&f.lead.slot_id).await;
        assert!(session.team_run_manager().current_active_run_id().is_none());
        assert_eq!(f.broadcaster.events_by_name("team.runAccepted").len(), 1);
        assert_eq!(f.broadcaster.events_by_name("team.runCompleted").len(), 1);
        f.service.stop_session(USER, &source).await.unwrap();
        f.service.stop_session(USER, &f.team_id).await.unwrap();
    }
}

#[tokio::test]
async fn cross_team_waits_for_settle_lease_and_never_resumes_paused_lead() {
    use crate::work_coordinator::{CausalBinding, EnqueueRequest};
    use crate::work_source::WorkSource;
    for paused in [false, true] {
        let mut f = Fixture::new("Codex").await;
        let root = tempfile::tempdir().unwrap();
        f.service.enable_cross_team(root.path());
        let session = f.ensure().await;
        let co = session.work_coordinator();
        let slot = &f.lead.slot_id;
        let lease = co
            .acquire_enqueue(EnqueueRequest {
                slot_id: slot.clone(),
                role: aionui_api_types::TeamRunTargetRole::Lead,
                source: WorkSource::IdleNotification,
                binding: CausalBinding::InheritRunningBatch {
                    caller_slot_id: f.worker.slot_id.clone(),
                },
            })
            .unwrap();
        if paused {
            co.pause_slot(slot);
        }
        let (source, receipt) = post_scripted_notice(&f).await;
        assert_eq!(receipt["status"], if paused { "queued_dormant" } else { "queued_busy" });
        assert!(
            co.acquire_enqueue(EnqueueRequest {
                slot_id: slot.clone(),
                role: aionui_api_types::TeamRunTargetRole::Lead,
                source: WorkSource::CrossTeam,
                binding: CausalBinding::SystemInitiated { inherit_from: None },
            })
            .is_err()
        );
        if paused {
            assert!(
                co.commit_enqueue(&lease, None)
                    .unwrap_err()
                    .to_string()
                    .contains("paused")
            );
        }
        co.abort_enqueue(&lease, "test_release");
        assert!(f.turns.try_recv().is_err());
        if paused {
            assert!(co.cross_team_paused(slot));
            assert!(session.team_run_manager().current_active_run_id().is_none());
        } else {
            let turn = f.next_turn().await;
            assert!(turn.content.contains(receipt["notice_id"].as_str().unwrap()));
            turn.finish(TurnAction::default());
            f.wait_slot_idle(&f.lead.slot_id).await;
            let snap = f.service.notice_snapshot(USER, None).await.unwrap();
            assert_eq!(snap["items"][0]["status"], "woken");
            assert_eq!(f.broadcaster.events_by_name("team.runCompleted").len(), 1);
            assert!(f.turns.try_recv().is_err());
        }
        f.service.stop_session(USER, &source).await.unwrap();
        f.service.stop_session(USER, &f.team_id).await.unwrap();
    }
}

#[tokio::test]
async fn regression_046_stalled_leader_pauses_without_self_mail_or_new_run() {
    let mut f = Fixture::new("antigravity").await;
    let session = f.ensure().await;
    let slot = &f.lead.slot_id.clone();
    for _ in 0..2 {
        session.send_message_to_agent(slot, SCRIPTED, None).await.unwrap();
        f.next_turn().await.finish(TurnAction {
            cause: Some(aionui_common::TurnEndCause::TurnStalled),
            status: Some(AgentTurnStatus::Failed),
            ..Default::default()
        });
        f.wait_slot_idle(slot).await;
    }
    let work = session.work_coordinator().slot_snapshot(slot).unwrap();
    assert_eq!(work.state, crate::work_coordinator::SlotPhase::Paused);
    assert!(
        session
            .mailbox()
            .peek_unread(&f.team_id, slot)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(work.queued_background_count, 0);
    assert!(session.team_run_manager().current_active_run_id().is_none());
    assert_eq!(f.broadcaster.events_by_name("team.runStarted").len(), 2);
    session
        .work_coordinator()
        .defer_reset(slot, aionui_api_types::TeamResetDeferred::Unread);
    f.service
        .reset_leader_context(USER, &f.team_id, slot, no_handoff())
        .await
        .unwrap();
    let work = session.work_coordinator().slot_snapshot(slot).unwrap();
    assert_ne!(work.state, crate::work_coordinator::SlotPhase::Paused);
    let end = work.last_turn_end.unwrap();
    assert_eq!(end.cause, aionui_api_types::TeamTurnEndCause::TurnStalled);
    assert_eq!(end.reset_deferred, None);
}

#[tokio::test]
async fn regression_046_automatic_reset_keeps_paused_worker() {
    let f = Fixture::new("Codex").await;
    let session = f.ensure().await;
    let slot = &f.worker.slot_id;
    session.work_coordinator().pause_slot(slot);
    f.lock("module").await;
    assert!(session.maybe_spawn_auto_context_reset(slot).await);
    f.wait_slot_idle(slot).await;
    assert_eq!(f.governance().await.context_reset_epoch, 1);
    assert_eq!(
        session.work_coordinator().slot_snapshot(slot).unwrap().state,
        crate::work_coordinator::SlotPhase::Paused
    );
}

#[tokio::test]
async fn user_cancel_preserves_module_lock_through_recovery_sweep() {
    let mut fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    fixture.queue_worker(SCRIPTED).await;
    let turn = fixture.next_turn().await;
    fixture.lock("module").await;
    turn.finish(TurnAction {
        cause: Some(aionui_common::TurnEndCause::UserCancelled),
        status: Some(AgentTurnStatus::Failed),
        ..Default::default()
    });
    fixture.wait_slot_idle(&fixture.worker.slot_id).await;
    fixture.service.sweep_auto_context_resets(&session).await;
    let gov = fixture.governance().await;
    assert!(gov.awaiting_context_reset);
    assert_eq!(gov.auto_reset_attempted_epoch, Some(0));
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");
    let work = session
        .work_coordinator()
        .slot_snapshot(&fixture.worker.slot_id)
        .unwrap();
    assert_eq!(
        work.last_turn_end.unwrap().cause,
        aionui_api_types::TeamTurnEndCause::UserCancelled
    );
    assert_eq!(work.state, crate::work_coordinator::SlotPhase::Idle);
    fixture.wait_slot_idle(&fixture.lead.slot_id).await;
    assert_eq!(
        fixture
            .broadcaster
            .events_by_name("team.childTurnStarted")
            .iter()
            .filter(|e| e.data["slot_id"] == fixture.lead.slot_id)
            .count(),
        1
    );
}

#[tokio::test]
async fn delivered_stall_still_blocks_an_invalid_handoff() {
    let mut fixture = Fixture::new("Codex").await;
    let session = fixture.ensure().await;
    fixture.queue_worker(SCRIPTED).await;
    let turn = fixture.next_turn().await;
    fixture.lock("module").await;
    turn.finish(TurnAction {
        cause: Some(aionui_common::TurnEndCause::TurnStalled),
        status: Some(AgentTurnStatus::Failed),
        events: vec![text("[handoff] missing.md")],
        ..Default::default()
    });
    let gov = fixture.wait_governance(|g| g.auto_reset_blocked_reason.is_some()).await;
    assert!(gov.awaiting_context_reset);
    assert_eq!(
        gov.auto_reset_blocked_reason,
        Some(AutoResetBlockReason::UnreadableFile)
    );
    assert_eq!(fixture.conversation(&fixture.worker)["mock_acp_session_id"], "anchor");
    let work = session
        .work_coordinator()
        .slot_snapshot(&fixture.worker.slot_id)
        .unwrap();
    assert_eq!(
        work.last_turn_end.unwrap().cause,
        aionui_api_types::TeamTurnEndCause::TurnStalled
    );
}
