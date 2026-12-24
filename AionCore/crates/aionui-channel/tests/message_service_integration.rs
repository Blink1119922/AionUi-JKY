use std::sync::{Arc, Mutex};

use aionui_ai_agent::agent_task::{AgentInstance, IAgentTask};
use aionui_ai_agent::protocol::events::FinishEventData;
use aionui_ai_agent::types::{BuildTaskOptions, SendMessageData};
use aionui_ai_agent::{AgentError, AgentSendError, AgentStreamEvent, IMockAgent, IWorkerTaskManager};
use aionui_api_types::WebSocketMessage;
use aionui_channel::channel_settings::ChannelSettingsService;
use aionui_channel::error::ChannelError;
use aionui_channel::message_service::ChannelMessageService;
use aionui_channel::types::PluginType;
use aionui_common::{AgentKillReason, AgentType, ConversationStatus, TimestampMs};
use aionui_conversation::ConversationService;
use aionui_conversation::skill_resolver::{ResolvedAgentSkill, SkillResolver};
use aionui_db::models::AssistantSessionRow;
use aionui_db::models::UpsertAssistantDefinitionParams;
use aionui_db::{
    IAcpSessionRepository, IAssistantDefinitionRepository, IClientPreferenceRepository, IConversationRepository,
    SqliteAcpSessionRepository, SqliteAgentMetadataRepository, SqliteAssistantDefinitionRepository,
    SqliteAssistantOverlayRepository, SqliteAssistantPreferenceRepository, SqliteClientPreferenceRepository,
    SqliteConversationRepository, init_database_memory,
};
use aionui_realtime::EventBroadcaster;
use async_trait::async_trait;
use tokio::sync::broadcast;

const TEST_OWNER_USER_ID: &str = "system_default_user";

struct TestBroadcaster {
    events: Mutex<Vec<WebSocketMessage<serde_json::Value>>>,
}

impl TestBroadcaster {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }
}

impl EventBroadcaster for TestBroadcaster {
    fn broadcast(&self, event: WebSocketMessage<serde_json::Value>) {
        self.events.lock().unwrap().push(event);
    }
}

struct NoopSkillResolver;

#[async_trait]
impl SkillResolver for NoopSkillResolver {
    async fn auto_inject_names(&self) -> Vec<String> {
        Vec::new()
    }

    async fn resolve_skills(&self, _names: &[String]) -> Vec<ResolvedAgentSkill> {
        Vec::new()
    }
}

type RecordedInput = tokio::sync::mpsc::UnboundedSender<(String, String)>;
struct ScriptedAgent {
    pending: bool,
    workspace: String,
    sent: Option<RecordedInput>,
    conversation_id: String,
    event_tx: broadcast::Sender<AgentStreamEvent>,
}

impl ScriptedAgent {
    fn new(conversation_id: &str, sent: Option<RecordedInput>, workspace: String) -> Self {
        let (event_tx, _) = broadcast::channel(16);
        Self {
            pending: false,
            conversation_id: conversation_id.to_owned(),
            workspace,
            sent,
            event_tx,
        }
    }
}

#[async_trait]
impl IAgentTask for ScriptedAgent {
    fn agent_type(&self) -> AgentType {
        AgentType::Aionrs
    }

    fn conversation_id(&self) -> &str {
        &self.conversation_id
    }

    fn workspace(&self) -> &str {
        &self.workspace
    }

    fn status(&self) -> Option<ConversationStatus> {
        Some(ConversationStatus::Finished)
    }

    fn last_activity_at(&self) -> TimestampMs {
        0
    }

    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.event_tx.subscribe()
    }

    async fn send_message(&self, data: SendMessageData) -> Result<(), AgentSendError> {
        if let Some(sent) = &self.sent {
            let _ = sent.send((self.conversation_id.clone(), data.content));
        }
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

impl IMockAgent for ScriptedAgent {
    fn get_confirmations(&self) -> Vec<aionui_common::Confirmation> {
        if !self.pending {
            return vec![];
        }
        vec![
            serde_json::from_value(serde_json::json!({"id":"1","call_id":"1","description":"private","options":[]}))
                .unwrap(),
        ]
    }
}

struct RecordingTaskManager {
    sent: Option<RecordedInput>,
    fail_next: std::sync::atomic::AtomicBool,
    agents: Mutex<std::collections::HashMap<String, AgentInstance>>,
}

impl RecordingTaskManager {
    fn new() -> Self {
        Self {
            sent: None,
            fail_next: false.into(),
            agents: Mutex::new(std::collections::HashMap::new()),
        }
    }
}

#[async_trait]
impl IWorkerTaskManager for RecordingTaskManager {
    fn get_task(&self, conversation_id: &str) -> Option<AgentInstance> {
        self.agents.lock().unwrap().get(conversation_id).cloned()
    }

    async fn get_or_build_task(
        &self,
        conversation_id: &str,
        options: BuildTaskOptions,
    ) -> Result<AgentInstance, AgentError> {
        if self.fail_next.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(AgentError::BadRequest("secret".into()));
        }
        let mut agents = self.agents.lock().unwrap();
        if let Some(agent) = agents.get(conversation_id) {
            return Ok(agent.clone());
        }

        let agent = AgentInstance::Mock(Arc::new(ScriptedAgent::new(
            conversation_id,
            self.sent.clone(),
            options.context.workspace.stored_path,
        )));
        agents.insert(conversation_id.to_owned(), agent.clone());
        Ok(agent)
    }

    fn kill(&self, conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.agents.lock().unwrap().remove(conversation_id);
        Ok(())
    }

    fn kill_and_wait(
        &self,
        conversation_id: &str,
        reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let _ = self.kill(conversation_id, reason);
        Box::pin(std::future::ready(()))
    }

    async fn clear(&self) {
        self.agents.lock().unwrap().clear();
    }

    fn active_count(&self) -> usize {
        self.agents.lock().unwrap().len()
    }

    fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

fn bare_assistant_definition_params<'a>(
    definition_id: &'a str,
    assistant_id: &'a str,
    agent_id: &'a str,
) -> UpsertAssistantDefinitionParams<'a> {
    UpsertAssistantDefinitionParams {
        id: definition_id,
        assistant_id,
        source: "generated",
        owner_type: "system",
        source_ref: Some(assistant_id),
        name: assistant_id,
        name_i18n: "{}",
        description: Some("Channel bare assistant"),
        description_i18n: "{}",
        avatar_type: "emoji",
        avatar_value: Some("🤖"),
        agent_id,
        rule_resource_type: "user_file",
        rule_resource_ref: None,
        recommended_prompts: "[]",
        recommended_prompts_i18n: "{}",
        default_model_mode: "auto",
        default_model_value: None,
        default_permission_mode: "auto",
        default_permission_value: None,
        default_thought_level_mode: "auto",
        default_thought_level_value: None,
        default_skills_mode: "auto",
        default_skill_ids: "[]",
        custom_skill_names: "[]",
        default_disabled_builtin_skill_ids: "[]",
        default_mcps_mode: "auto",
        default_mcp_ids: "[]",
    }
}

#[tokio::test]
async fn send_to_agent_warms_cold_task_before_returning_stream_subscription() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    let task_manager: Arc<dyn IWorkerTaskManager> = Arc::new(RecordingTaskManager::new());
    let conversation_svc = Arc::new(ConversationService::new(
        std::env::temp_dir(),
        Arc::new(TestBroadcaster::new()),
        Arc::new(NoopSkillResolver),
        Arc::clone(&task_manager),
        Arc::new(SqliteConversationRepository::new(pool.clone())),
        Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
        Arc::new(SqliteAcpSessionRepository::new(pool.clone())),
    ));

    let settings = Arc::new(ChannelSettingsService::new(Arc::new(
        SqliteClientPreferenceRepository::new(pool),
    )));
    let message_svc = ChannelMessageService::new(conversation_svc, Arc::clone(&task_manager), settings);

    let session = AssistantSessionRow {
        id: "session-1".to_owned(),
        user_id: "channel-user-1".to_owned(),
        agent_type: "aionrs".to_owned(),
        conversation_id: None,
        workspace: None,
        chat_id: Some("7088048016".to_owned()),
        created_at: 1,
        last_activity: 1,
    };

    for platform in [
        PluginType::Telegram,
        PluginType::Lark,
        PluginType::Dingtalk,
        PluginType::Weixin,
    ] {
        let result = message_svc
            .send_to_agent(TEST_OWNER_USER_ID, &session, "hello", platform)
            .await
            .unwrap();

        assert!(
            result.stream_rx.is_some(),
            "channel relay must have an agent stream receiver after cold start for {platform:?}"
        );
        assert!(task_manager.get_task(&result.conversation_id).is_some());
    }
}

#[tokio::test]
async fn send_to_agent_persists_assistant_snapshot_for_channel_bound_assistant() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    let task_manager: Arc<dyn IWorkerTaskManager> = Arc::new(RecordingTaskManager::new());
    let conversation_repo = Arc::new(SqliteConversationRepository::new(pool.clone()));
    let conversation_repo_trait: Arc<dyn IConversationRepository> = conversation_repo.clone();
    let acp_session_repo = Arc::new(SqliteAcpSessionRepository::new(pool.clone()));
    let conversation_svc = Arc::new(ConversationService::new(
        std::env::temp_dir(),
        Arc::new(TestBroadcaster::new()),
        Arc::new(NoopSkillResolver),
        Arc::clone(&task_manager),
        conversation_repo_trait,
        Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
        acp_session_repo.clone(),
    ));

    let pref_repo = Arc::new(SqliteClientPreferenceRepository::new(pool.clone()));
    let definition_repo = Arc::new(SqliteAssistantDefinitionRepository::new(pool.clone()));
    let overlay_repo = Arc::new(SqliteAssistantOverlayRepository::new(pool.clone()));
    let assistant_preference_repo = Arc::new(SqliteAssistantPreferenceRepository::new(pool.clone()));
    conversation_svc.with_assistant_definition_repo(definition_repo.clone());
    conversation_svc.with_assistant_state_repo(overlay_repo.clone());
    conversation_svc.with_assistant_preference_repo(assistant_preference_repo);
    definition_repo
        .upsert(&bare_assistant_definition_params(
            "asstdef-channel-claude",
            "bare-claude",
            "claude",
        ))
        .await
        .unwrap();
    pref_repo
        .upsert_batch(
            TEST_OWNER_USER_ID,
            &[(
                "assistant.telegram.agent",
                r#"{"assistant_id":"bare-claude","name":"Claude"}"#,
            )],
        )
        .await
        .unwrap();

    let settings = Arc::new(ChannelSettingsService::new(pref_repo).with_assistant_repos(definition_repo, overlay_repo));
    let message_svc = ChannelMessageService::new(conversation_svc, Arc::clone(&task_manager), settings);

    let session = AssistantSessionRow {
        id: "session-assisted".to_owned(),
        user_id: "channel-user-1".to_owned(),
        agent_type: "aionrs".to_owned(),
        conversation_id: None,
        workspace: None,
        chat_id: Some("7088048016".to_owned()),
        created_at: 1,
        last_activity: 1,
    };

    let result = message_svc
        .send_to_agent(TEST_OWNER_USER_ID, &session, "hello", PluginType::Telegram)
        .await
        .unwrap();

    let snapshot = conversation_repo
        .get_assistant_snapshot(TEST_OWNER_USER_ID, &result.conversation_id)
        .await
        .unwrap();
    assert!(
        snapshot.is_some(),
        "channel-created conversation should persist an assistant snapshot when the platform is bound to an assistant"
    );
    let snapshot = snapshot.unwrap();
    let conversation = conversation_repo
        .get(TEST_OWNER_USER_ID, &result.conversation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(conversation.r#type, AgentType::Acp.serde_name());
    let session_row = acp_session_repo
        .get_for_user(TEST_OWNER_USER_ID, &result.conversation_id)
        .await
        .unwrap()
        .expect("acp_session row should exist for ACP assistant conversations");
    assert_eq!(session_row.agent_id, "2d23ff1c");
    assert_eq!(snapshot.assistant_id, "bare-claude");
    assert_eq!(snapshot.agent_id, "2d23ff1c");
    assert_eq!(conversation.name, "Claude");
}

#[tokio::test]
async fn send_to_agent_rejects_unresolvable_channel_assistant_binding() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    let task_manager: Arc<dyn IWorkerTaskManager> = Arc::new(RecordingTaskManager::new());
    let conversation_repo = Arc::new(SqliteConversationRepository::new(pool.clone()));
    let conversation_repo_trait: Arc<dyn IConversationRepository> = conversation_repo.clone();
    let acp_session_repo = Arc::new(SqliteAcpSessionRepository::new(pool.clone()));
    let conversation_svc = Arc::new(ConversationService::new(
        std::env::temp_dir(),
        Arc::new(TestBroadcaster::new()),
        Arc::new(NoopSkillResolver),
        Arc::clone(&task_manager),
        conversation_repo_trait,
        Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
        acp_session_repo,
    ));

    let pref_repo = Arc::new(SqliteClientPreferenceRepository::new(pool.clone()));
    pref_repo
        .upsert_batch(
            TEST_OWNER_USER_ID,
            &[(
                "assistant.telegram.agent",
                r#"{"assistant_id":"missing-assistant","name":"Missing"}"#,
            )],
        )
        .await
        .unwrap();
    let definition_repo = Arc::new(SqliteAssistantDefinitionRepository::new(pool.clone()));
    let overlay_repo = Arc::new(SqliteAssistantOverlayRepository::new(pool.clone()));
    let settings = Arc::new(ChannelSettingsService::new(pref_repo).with_assistant_repos(definition_repo, overlay_repo));
    let message_svc = ChannelMessageService::new(conversation_svc, Arc::clone(&task_manager), settings);

    let session = AssistantSessionRow {
        id: "session-assisted-missing".to_owned(),
        user_id: "channel-user-missing".to_owned(),
        agent_type: "aionrs".to_owned(),
        conversation_id: None,
        workspace: None,
        chat_id: Some("7088048017".to_owned()),
        created_at: 1,
        last_activity: 1,
    };

    let err = message_svc
        .send_to_agent(TEST_OWNER_USER_ID, &session, "hello", PluginType::Telegram)
        .await
        .unwrap_err();
    assert!(matches!(err, ChannelError::MessageSendFailed(_)));
    assert!(
        err.to_string().contains("missing-assistant"),
        "error should surface the unresolved assistant identity"
    );
}

#[tokio::test]
async fn send_to_agent_without_saved_binding_defaults_to_bare_aionrs_assistant() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    let task_manager: Arc<dyn IWorkerTaskManager> = Arc::new(RecordingTaskManager::new());
    let conversation_repo = Arc::new(SqliteConversationRepository::new(pool.clone()));
    let conversation_repo_trait: Arc<dyn IConversationRepository> = conversation_repo.clone();
    let acp_session_repo = Arc::new(SqliteAcpSessionRepository::new(pool.clone()));
    let conversation_svc = Arc::new(ConversationService::new(
        std::env::temp_dir(),
        Arc::new(TestBroadcaster::new()),
        Arc::new(NoopSkillResolver),
        Arc::clone(&task_manager),
        conversation_repo_trait,
        Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
        acp_session_repo,
    ));

    let pref_repo = Arc::new(SqliteClientPreferenceRepository::new(pool.clone()));
    let definition_repo = Arc::new(SqliteAssistantDefinitionRepository::new(pool.clone()));
    let overlay_repo = Arc::new(SqliteAssistantOverlayRepository::new(pool.clone()));
    let assistant_preference_repo = Arc::new(SqliteAssistantPreferenceRepository::new(pool.clone()));
    conversation_svc.with_assistant_definition_repo(definition_repo.clone());
    conversation_svc.with_assistant_state_repo(overlay_repo.clone());
    conversation_svc.with_assistant_preference_repo(assistant_preference_repo);
    definition_repo
        .upsert(&bare_assistant_definition_params(
            "asstdef-channel-aionrs",
            "bare-aionrs",
            "aionrs",
        ))
        .await
        .unwrap();

    let settings = Arc::new(ChannelSettingsService::new(pref_repo).with_assistant_repos(definition_repo, overlay_repo));
    let message_svc = ChannelMessageService::new(conversation_svc, Arc::clone(&task_manager), settings);

    let session = AssistantSessionRow {
        id: "session-assisted-default-aionrs".to_owned(),
        user_id: "channel-user-default".to_owned(),
        agent_type: "aionrs".to_owned(),
        conversation_id: None,
        workspace: None,
        chat_id: Some("7088048018".to_owned()),
        created_at: 1,
        last_activity: 1,
    };

    let result = message_svc
        .send_to_agent(TEST_OWNER_USER_ID, &session, "hello", PluginType::Telegram)
        .await
        .unwrap();

    let snapshot = conversation_repo
        .get_assistant_snapshot(TEST_OWNER_USER_ID, &result.conversation_id)
        .await
        .unwrap()
        .expect("channel-created conversation should default to a bare assistant snapshot");
    let conversation = conversation_repo
        .get(TEST_OWNER_USER_ID, &result.conversation_id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(snapshot.assistant_id, "bare-aionrs");
    assert_eq!(snapshot.agent_id, "632f31d2");
    assert_eq!(conversation.r#type, AgentType::Aionrs.serde_name());
    assert_eq!(conversation.name, "tg-aionrs-70880480");
}

#[tokio::test]
async fn send_to_agent_without_assistant_name_falls_back_to_legacy_channel_name() {
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    let task_manager: Arc<dyn IWorkerTaskManager> = Arc::new(RecordingTaskManager::new());
    let conversation_repo = Arc::new(SqliteConversationRepository::new(pool.clone()));
    let conversation_repo_trait: Arc<dyn IConversationRepository> = conversation_repo.clone();
    let acp_session_repo = Arc::new(SqliteAcpSessionRepository::new(pool.clone()));
    let conversation_svc = Arc::new(ConversationService::new(
        std::env::temp_dir(),
        Arc::new(TestBroadcaster::new()),
        Arc::new(NoopSkillResolver),
        Arc::clone(&task_manager),
        conversation_repo_trait,
        Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
        acp_session_repo,
    ));

    let pref_repo = Arc::new(SqliteClientPreferenceRepository::new(pool.clone()));
    let definition_repo = Arc::new(SqliteAssistantDefinitionRepository::new(pool.clone()));
    let overlay_repo = Arc::new(SqliteAssistantOverlayRepository::new(pool.clone()));
    let assistant_preference_repo = Arc::new(SqliteAssistantPreferenceRepository::new(pool.clone()));
    conversation_svc.with_assistant_definition_repo(definition_repo.clone());
    conversation_svc.with_assistant_state_repo(overlay_repo.clone());
    conversation_svc.with_assistant_preference_repo(assistant_preference_repo);
    definition_repo
        .upsert(&bare_assistant_definition_params(
            "asstdef-channel-codex",
            "bare-codex",
            "codex",
        ))
        .await
        .unwrap();
    pref_repo
        .upsert_batch(
            TEST_OWNER_USER_ID,
            &[("assistant.telegram.agent", r#"{"assistant_id":"bare-codex"}"#)],
        )
        .await
        .unwrap();

    let settings = Arc::new(ChannelSettingsService::new(pref_repo).with_assistant_repos(definition_repo, overlay_repo));
    let message_svc = ChannelMessageService::new(conversation_svc, Arc::clone(&task_manager), settings);

    let session = AssistantSessionRow {
        id: "session-assisted-fallback-name".to_owned(),
        user_id: "channel-user-2".to_owned(),
        agent_type: "aionrs".to_owned(),
        conversation_id: None,
        workspace: None,
        chat_id: Some("7088048016".to_owned()),
        created_at: 1,
        last_activity: 1,
    };

    let result = message_svc
        .send_to_agent(TEST_OWNER_USER_ID, &session, "hello", PluginType::Telegram)
        .await
        .unwrap();

    let conversation = conversation_repo
        .get(TEST_OWNER_USER_ID, &result.conversation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(conversation.name, "tg-acp-codex-70880480");
}

struct WeixinReplies(
    tokio::sync::mpsc::UnboundedSender<String>,
    Arc<std::sync::Mutex<serde_json::Value>>,
);
#[async_trait]
impl aionui_channel::stream_relay::ChannelSender for WeixinReplies {
    async fn weixin_pushes(
        &self,
        owner: &str,
        chat: &str,
    ) -> Result<Vec<aionui_channel::push::PushRecord>, ChannelError> {
        assert_eq!((owner, chat), (TEST_OWNER_USER_ID, "wxid-secret"));
        Ok(serde_json::from_value(self.1.lock().unwrap().clone()).unwrap())
    }
    async fn send_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
        msg: aionui_channel::types::UnifiedOutgoingMessage,
    ) -> Result<String, ChannelError> {
        let _ = self.0.send(msg.text.unwrap_or_default());
        Ok("ok".into())
    }
    async fn edit_message(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &str,
        _: aionui_channel::types::UnifiedOutgoingMessage,
    ) -> Result<(), ChannelError> {
        unreachable!()
    }
}

#[tokio::test]
async fn weixin_windows_are_ordered_read_only_on_status_and_compensate_failed_binding() {
    use aionui_channel::{
        action::ActionExecutor, orchestrator::ChannelOrchestrator, pairing::PairingService, session::SessionManager,
        types::*,
    };
    use aionui_db::{IChannelRepository, SqliteChannelRepository, models::AssistantUserRow};
    use tokio::{
        sync::mpsc,
        time::{Duration, timeout},
    };
    let owner = TEST_OWNER_USER_ID;
    let db = init_database_memory().await.unwrap();
    let pool = db.pool().clone();

    let (sent, mut received) = mpsc::unbounded_channel();
    let tasks = Arc::new(RecordingTaskManager {
        sent: Some(sent),
        ..RecordingTaskManager::new()
    });
    let task_manager: Arc<dyn IWorkerTaskManager> = tasks.clone();
    let conversation_svc = Arc::new(ConversationService::new(
        std::env::temp_dir(),
        Arc::new(TestBroadcaster::new()),
        Arc::new(NoopSkillResolver),
        Arc::clone(&task_manager),
        Arc::new(SqliteConversationRepository::new(pool.clone())),
        Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
        Arc::new(SqliteAcpSessionRepository::new(pool.clone())),
    ));

    let settings = Arc::new(ChannelSettingsService::new(Arc::new(
        SqliteClientPreferenceRepository::new(pool.clone()),
    )));
    let runtime = conversation_svc.runtime_state();
    let message_svc = ChannelMessageService::new(conversation_svc, Arc::clone(&task_manager), settings.clone());

    let repo = Arc::new(SqliteChannelRepository::new(pool.clone()));
    repo.create_user(
        owner,
        &AssistantUserRow {
            id: "paired".into(),
            owner_user_id: owner.into(),
            platform_user_id: "wxid-secret".into(),
            platform_type: "weixin".into(),
            display_name: None,
            authorized_at: 1,
            last_active: None,
            session_id: None,
        },
    )
    .await
    .unwrap();
    let sessions = Arc::new(SessionManager::new(repo.clone()));
    let pairing = Arc::new(PairingService::new(repo.clone(), Arc::new(TestBroadcaster::new())));
    let executor = Arc::new(ActionExecutor::new(
        pairing,
        sessions.clone(),
        settings,
        Some(owner.into()),
    ));
    let (tx, rx) = mpsc::channel(10);
    let (_confirm, confirm_rx) = mpsc::channel(1);
    let (replies, mut out) = mpsc::unbounded_channel();
    let history = Arc::new(std::sync::Mutex::new(serde_json::json!([])));
    let orchestrator = ChannelOrchestrator::new(
        executor,
        Arc::new(message_svc),
        sessions,
        Arc::new(WeixinReplies(replies, history.clone())),
    );
    let task = tokio::spawn(orchestrator.run(rx, confirm_rx));
    let input = |text: &str| UnifiedIncomingMessage {
        owner_user_id: None,
        id: "m".into(),
        platform: PluginType::Weixin,
        chat_id: "wxid-secret".into(),
        user: UnifiedUser {
            id: "wxid-secret".into(),
            username: None,
            display_name: "Alice".into(),
            avatar_url: None,
        },
        content: UnifiedMessageContent {
            content_type: if text.starts_with(['/', '／']) {
                MessageContentType::Command
            } else {
                MessageContentType::Text
            },
            text: text.into(),
            attachments: None,
        },
        timestamp: aionui_common::now_ms(),
        reply_to_message_id: None,
        action: None,
        raw: None,
    };
    timeout(Duration::from_secs(15), async {
        for cmd in ["/help", "/status"] {
            tx.send(input(cmd)).await.unwrap();
            assert!(out.recv().await.unwrap().contains("/new"));
            assert!(repo.get_all_sessions(owner).await.unwrap().is_empty());
        }
        sqlx::query(
            "CREATE TRIGGER reject_create BEFORE INSERT ON conversations BEGIN SELECT RAISE(ABORT,'secret'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        tx.send(input("/new")).await.unwrap();
        let error = out.recv().await.unwrap();
        assert!(error.contains("失败") && !error.contains("secret"));
        assert!(repo.get_all_sessions(owner).await.unwrap().is_empty());
        sqlx::query("DROP TRIGGER reject_create").execute(&pool).await.unwrap();
        tx.send(input("/new")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已新开"));
        let first = repo.get_all_sessions(owner).await.unwrap().remove(0);
        let cid = first.conversation_id.unwrap();
        tx.send(input("/STATUS")).await.unwrap();
        let status = out.recv().await.unwrap();
        assert!(status.contains("微信默认窗口") && !status.contains("secret") && !status.contains(&cid));
        assert_eq!(
            repo.get_session(owner, &first.id).await.unwrap().unwrap().last_activity,
            first.last_activity
        );
        sqlx::query(
            "CREATE TRIGGER reject_binding BEFORE UPDATE ON assistant_sessions BEGIN SELECT RAISE(ABORT,'secret'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        tx.send(input("/reset")).await.unwrap();
        let error = out.recv().await.unwrap();
        assert!(error.contains("失败") && !error.contains("secret"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM conversations")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            repo.get_session(owner, &first.id)
                .await
                .unwrap()
                .unwrap()
                .conversation_id
                .as_ref(),
            Some(&cid)
        );
        sqlx::query("DROP TRIGGER reject_binding").execute(&pool).await.unwrap();
        tasks.fail_next.store(true, std::sync::atomic::Ordering::SeqCst);
        tx.send(input("/new 试发")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已新开"));
        let failed = out.recv().await.unwrap();
        assert!(failed.contains("发送失败") && !failed.contains("secret"));
        let retained = repo
            .get_session(owner, &first.id)
            .await
            .unwrap()
            .unwrap()
            .conversation_id
            .unwrap();
        assert_ne!(retained, cid);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM conversations")
                .fetch_one(&pool)
                .await
                .unwrap(),
            2
        );
        let mut claim = runtime.try_claim_turn(&retained, "desktop").unwrap();
        tx.send(input("忙碌")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("上一条"));
        claim.release();
        let mut pending = ScriptedAgent::new(&retained, None, String::new());
        pending.pending = true;
        tasks
            .agents
            .lock()
            .unwrap()
            .insert(retained.clone(), AgentInstance::Mock(Arc::new(pending)));
        tx.send(input("等待")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("确认"));
        tasks.agents.lock().unwrap().remove(&retained);
        sqlx::query("UPDATE conversations SET extra=json_set(extra,'$.teamId','team') WHERE id=?")
            .bind(&retained)
            .execute(&pool)
            .await
            .unwrap();
        tx.send(input("不要插话")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("团队"));
        assert_eq!(
            repo.get_session(owner, &first.id)
                .await
                .unwrap()
                .unwrap()
                .conversation_id
                .as_ref(),
            Some(&retained)
        );
        sqlx::query("DELETE FROM conversations WHERE id=?")
            .bind(&retained)
            .execute(&pool)
            .await
            .unwrap();
        tx.send(input("删除后重开")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已删除"));
        let (replacement, body) = received.recv().await.unwrap();
        assert_ne!(replacement, retained);
        assert_eq!(body, "删除后重开");
        tx.send(input("／ClEaR")).await.unwrap();
        tx.send(input("/dev-loop  keep ")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已新开"));
        let second = repo
            .get_session(owner, &first.id)
            .await
            .unwrap()
            .unwrap()
            .conversation_id
            .unwrap();
        assert_ne!(second, retained);
        assert_eq!(
            received.recv().await.unwrap(),
            (second.clone(), "/dev-loop  keep ".into())
        );
        tx.send(input("/new /reset 正文")).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已新开"));
        let (third, body) = received.recv().await.unwrap();
        assert_ne!(second, third);
        assert_eq!(body, "/reset 正文");
        assert_eq!(
            repo.get_session(owner, &first.id)
                .await
                .unwrap()
                .unwrap()
                .conversation_id,
            Some(third.clone())
        );
        let at = aionui_common::now_ms() + 100;
        *history.lock().unwrap() = serde_json::json!([{
            "conversation_id":cid,"message_id":"article","parts":[{"ids":["007"],"head":"早报"}],
            "complete_shown_at":null
        },{
            "conversation_id":second,"message_id":"later","parts":[{"ids":["008"],"head":"晚报"}],
            "complete_shown_at":at
        }]);
        let mut ordinary = input("/dev-loop  keep ");
        ordinary.timestamp = at;
        ordinary.raw =
            Some(serde_json::json!({"ids":[],"text":format!("/new\n{}", "文".repeat(1100)),"title":"普通引用"}));
        tx.send(ordinary).await.unwrap();
        let (target, text) = received.recv().await.unwrap();
        assert_eq!(target, third);
        let frame = text.strip_prefix("/dev-loop  keep ").unwrap();
        assert!(frame.contains("[引用的微信消息]") && frame.contains("已截断") && frame.chars().count() <= 1000);
        let mut quoted = input("回答");
        quoted.timestamp = at + 1;
        quoted.raw = Some(serde_json::json!({"ids":["007"],"text":"","title":""}));
        tx.send(quoted).await.unwrap();
        assert_eq!(received.recv().await.unwrap(), (cid.clone(), "回答".into()));
        let binding = repo.get_session(owner, &first.id).await.unwrap().unwrap();
        assert_eq!(binding.conversation_id.as_ref(), Some(&cid));
        assert_eq!(binding.last_activity, at + 1);
        assert!(out.recv().await.unwrap().contains("已切到"));
        // Preview and follow exactly at five minutes, using receipt timestamps rather than sleeps.
        history.lock().unwrap()[1]["complete_shown_at"] = serde_json::json!(at + 2);
        let mut status = input("/status");
        status.timestamp = at + 300_000;
        tx.send(status.clone()).await.unwrap();
        assert!(out.recv().await.unwrap().contains("下一条消息：留在这个窗口"));
        status.timestamp += 1;
        tx.send(status.clone()).await.unwrap();
        assert!(out.recv().await.unwrap().contains("下一条消息：将切到"));
        assert_eq!(
            repo.get_session(owner, &first.id).await.unwrap().unwrap().last_activity,
            at + 1
        );
        let mut follow = input("继续");
        follow.timestamp = status.timestamp;
        tx.send(follow).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已切到"));
        assert_eq!(received.recv().await.unwrap(), (second.clone(), "继续".into()));
        // A truncated middle excerpt beats the newer delivery. Match only the linked DB message.
        sqlx::query(
            "INSERT INTO messages (id,conversation_id,type,content,position,status,created_at)
             VALUES ('article',?,'text',?,'left','finish',1)",
        )
        .bind(&cid)
        .bind(serde_json::json!({"content":"早报第一段\n甲乙丙丁戊己庚辛壬癸完"}).to_string())
        .execute(&pool)
        .await
        .unwrap();
        let mut excerpt = input("早报详情");
        excerpt.timestamp = status.timestamp + 1;
        excerpt.raw = Some(serde_json::json!({"ids":[],"text":"甲 乙丙丁戊己庚辛壬癸…","title":""}));
        tx.send(excerpt).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已切到"));
        let (destination, body) = received.recv().await.unwrap();
        assert_eq!(destination, cid);
        assert!(body.starts_with("早报详情\n\n[引用的微信消息]"));
        // A protected push gets one reminder. A later status cannot revive it.
        history.lock().unwrap()[1]["complete_shown_at"] = serde_json::json!(status.timestamp + 2);
        let mut stay = input("还在聊");
        stay.timestamp = status.timestamp + 3;
        tx.send(stay).await.unwrap();
        assert!(out.recv().await.unwrap().contains("引用其中一段"));
        assert_eq!(received.recv().await.unwrap().0, cid);
        status.timestamp += 600_000;
        tx.send(status).await.unwrap();
        assert!(out.recv().await.unwrap().contains("留在这个窗口"));
        // Only the stored prefix remains after deleting the source window.
        sqlx::query("DELETE FROM conversations WHERE id=?")
            .bind(&second)
            .execute(&pool)
            .await
            .unwrap();
        history.lock().unwrap()[1]["parts"][0]["head"] = serde_json::json!("晚报原窗已删除这里是开头");
        let mut deleted = input("追问");
        deleted.raw = Some(serde_json::json!({"ids":[],"text":"晚报原窗已删除这里是…","title":""}));
        tx.send(deleted).await.unwrap();
        assert!(out.recv().await.unwrap().contains("已删除"));
        let (fresh, _) = received.recv().await.unwrap();
        assert_ne!(fresh, cid);
        assert_ne!(fresh, second);
    })
    .await
    .unwrap_or_else(|_| panic!("worker finished: {}", task.is_finished()));
}
