use super::*;
use aionui_ai_agent::agent_task::{IAgentTask, IMockAgent};
use aionui_ai_agent::types::SendMessageData;
use aionui_ai_agent::{AgentError, AgentStreamEvent};
use aionui_api_types::{ConfigOptionConfirmation, SetConfigOptionRequest, SetConfigOptionResponse};
use aionui_common::{AgentKillReason, AgentType, ConversationStatus};
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Default)]
struct Driver {
    calls: Arc<Mutex<Vec<String>>>,
    active: Mutex<HashMap<String, AgentInstance>>,
}

struct Probe {
    id: String,
    workspace: String,
    events: broadcast::Sender<AgentStreamEvent>,
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl IAgentTask for Probe {
    fn agent_type(&self) -> AgentType {
        AgentType::Acp
    }
    fn conversation_id(&self) -> &str {
        &self.id
    }
    fn workspace(&self) -> &str {
        &self.workspace
    }
    fn status(&self) -> Option<ConversationStatus> {
        Some(ConversationStatus::Pending)
    }
    fn last_activity_at(&self) -> TimestampMs {
        0
    }
    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.events.subscribe()
    }
    async fn send_message(&self, _: SendMessageData) -> Result<(), aionui_ai_agent::AgentSendError> {
        let mut calls = self.calls.lock().unwrap();
        let terminal = if calls.last().is_some_and(|v| v == "model=retired-at-send") {
            AgentStreamEvent::Error(aionui_ai_agent::protocol::events::ErrorEventData::legacy(
                "provider rejected model",
                Some(aionui_api_types::AgentErrorCode::UserLlmProviderModelNotFound),
            ))
        } else {
            AgentStreamEvent::Finish(Default::default())
        };
        calls.push("prompt".into());
        self.events.send(terminal).unwrap();
        Ok(())
    }
    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill(&self, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl IMockAgent for Probe {
    async fn set_config_option(&self, id: &str, value: &str) -> Result<SetConfigOptionResponse, AgentError> {
        self.calls.lock().unwrap().push(format!("{id}={value}"));
        if value == "offline" {
            return Err(AgentError::bad_request("driver rejected retired selection"));
        }
        let confirmation = if value == "unconfirmed" {
            ConfigOptionConfirmation::CommandAck
        } else {
            ConfigOptionConfirmation::Observed
        };
        Ok(SetConfigOptionResponse {
            confirmation,
            config_options: None,
        })
    }
}

#[async_trait::async_trait]
impl aionui_ai_agent::task_manager::IWorkerTaskManager for Driver {
    fn get_task(&self, id: &str) -> Option<AgentInstance> {
        self.active.lock().unwrap().get(id).cloned()
    }
    async fn get_or_build_task(&self, id: &str, _: BuildTaskOptions) -> Result<AgentInstance, AgentError> {
        let agent = AgentInstance::Mock(Arc::new(Probe {
            id: id.into(),
            workspace: workspace(),
            events: broadcast::channel(16).0,
            calls: self.calls.clone(),
        }));
        self.active.lock().unwrap().insert(id.into(), agent.clone());
        Ok(agent)
    }
    fn kill(&self, id: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.active.lock().unwrap().remove(id);
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _: &str,
        _: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        vec![]
    }
}

fn workspace() -> String {
    ensure_named_workspace_path("aionui-cron-model-fixture")
}

fn task(id: &str, anchor: &str, model: Option<&str>, level: Option<&str>) -> CronJobRow {
    let mut job = make_cron_row_with_workspace(id, "u1", anchor, &workspace());
    let mut config: CronAgentConfig = serde_json::from_str(job.agent_config.as_deref().unwrap()).unwrap();
    config.assistant_id = Some("bare:8e1acf31".into());
    config.model_id = model.map(str::to_owned);
    config.config_options = level.map(|value| [("reasoning_effort".into(), value.into())].into());
    job.agent_config = Some(serde_json::to_string(&config).unwrap());
    job
}

async fn run(svc: &CronService, repo: &dyn ICronRepository, id: &str, count: i64) -> (String, CronJobRow) {
    let (response, started) = svc.run_now_with_outcome("u1", id).await.unwrap();
    assert!(started);
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let row = repo.get_by_id_system(id).await.unwrap().unwrap();
            if row.run_count >= count {
                break row;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    (response.conversation_id, result)
}

#[tokio::test]
async fn new_chat_inherits_only_unset_fields_and_checks_permission_before_prompt() {
    let driver = Arc::new(Driver::default());
    let (svc, repo, _, conversations, _, _, _) = setup_with_manager(driver.clone()).await;
    let definitions: Arc<dyn IAssistantDefinitionRepository> = Arc::new(SqliteAssistantDefinitionRepository::new(
        conversations.sqlite_pool.clone(),
    ));
    seed_assistant_defaults(
        &definitions,
        "asstdef_bare_codex",
        "bare:8e1acf31",
        "codex",
        Some(("A", "xhigh")),
    )
    .await;
    for (id, model, effort) in [
        ("both", Some("B"), Some("high")),
        ("only_model", Some("B"), None),
        ("only_effort", None, Some("high")),
        ("neither", None, None),
    ] {
        let mut job = task(id, "conv_1", model, effort);
        job.execution_mode = "new_conversation".into();
        repo.insert(&job).await.unwrap();
        let (chat, result) = run(&svc, repo.as_ref(), id, 1).await;
        assert_eq!(result.last_status.as_deref(), Some("ok"), "{:?}", result.last_error);
        let row = conversations.get("u1", &chat).await.unwrap().unwrap();
        let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
        assert_eq!(extra["current_model_id"], model.unwrap_or("A"));
        assert_eq!(extra["thought_level"], effort.unwrap_or("xhigh"));
        let mut expected = vec!["mode=default"];
        if model.is_some() {
            expected.push("model=B");
        }
        if effort.is_some() {
            expected.push("reasoning_effort=high");
        }
        expected.push("prompt");
        assert_eq!(std::mem::take(&mut *driver.calls.lock().unwrap()), expected);
    }
}

#[tokio::test]
async fn rejected_replacement_stays_strict_on_second_trigger_existing_chat_is_not_overridden() {
    let driver = Arc::new(Driver::default());
    let (svc, repo, _, conversations, _, _, _) = setup_with_manager(driver.clone()).await;
    // SQLite checks ownership on insert. Keep the historical id there, but
    // have the conversation repository report it missing at run time.
    let mut stale = conversations.get("u1", "conv_mode_codex").await.unwrap().unwrap();
    stale.id = "missing-1".into();
    conversations.seed_sqlite_row(&stale).await.unwrap();
    for (id, anchor) in [("empty", ""), ("deleted", "missing-1")] {
        repo.insert(&task(id, anchor, Some("offline"), Some("high")))
            .await
            .unwrap();
        let mut bound = None;
        for attempt in 1..=2 {
            let (chat, result) = run(&svc, repo.as_ref(), id, attempt).await;
            assert_eq!(chat, result.conversation_id);
            assert_eq!(bound.get_or_insert(chat.clone()), &chat);
            let error = result.last_error.unwrap();
            assert!(
                error.contains("offline") && error.contains("driver rejected retired selection"),
                "{error}"
            );
            let row = conversations.get("u1", &chat).await.unwrap().unwrap();
            let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
            assert_eq!(extra["current_model_id"], "offline");
            assert_eq!(extra["thought_level"], "high");
            assert_eq!(
                std::mem::take(&mut *driver.calls.lock().unwrap()),
                ["mode=default", "model=offline"]
            );
        }
    }
    repo.insert(&task("existing", "conv_mode_codex", Some("offline"), Some("high")))
        .await
        .unwrap();
    let (_, result) = run(&svc, repo.as_ref(), "existing", 1).await;
    assert_eq!(result.last_status.as_deref(), Some("ok"), "{:?}", result.last_error);
    assert_eq!(*driver.calls.lock().unwrap(), ["mode=default", "prompt"]);
}

#[tokio::test]
async fn replacement_and_rebuild_preserve_recent_preferences_until_a_manual_change() {
    let driver = Arc::new(Driver::default());
    let (svc, repo, _, conversations, service, _, _) = setup_with_manager(driver.clone()).await;
    let prefs = SqliteAssistantPreferenceRepository::new(conversations.sqlite_pool.clone());
    let definition = "asstdef_bare_codex";
    prefs
        .upsert_for_user(
            "u1",
            &aionui_db::UpsertAssistantPreferenceParams {
                assistant_definition_id: definition,
                last_model_id: Some("A"),
                last_thought_level_value: Some("low"),
                last_permission_value: Some("default"),
                last_skill_ids: "[]",
                last_disabled_builtin_skill_ids: "[]",
                last_mcp_ids: "[]",
            },
        )
        .await
        .unwrap();
    repo.insert(&task("auto", "", Some("B"), Some("high"))).await.unwrap();
    let (chat, first) = run(&svc, repo.as_ref(), "auto", 1).await;
    assert_eq!(first.last_status.as_deref(), Some("ok"), "{:?}", first.last_error);
    let pref = prefs.get_for_user("u1", definition).await.unwrap().unwrap();
    assert_eq!(pref.last_model_id.as_deref(), Some("A"));
    assert_eq!(pref.last_thought_level_value.as_deref(), Some("low"));
    driver.active.lock().unwrap().clear();
    let (same, second) = run(&svc, repo.as_ref(), "auto", 2).await;
    assert_eq!(chat, same);
    assert_eq!(second.last_status.as_deref(), Some("ok"), "{:?}", second.last_error);
    assert_eq!(
        *driver.calls.lock().unwrap(),
        [
            "mode=default",
            "model=B",
            "reasoning_effort=high",
            "prompt",
            "mode=default",
            "prompt"
        ]
    );
    let pref = prefs.get_for_user("u1", definition).await.unwrap().unwrap();
    assert_eq!(pref.last_model_id.as_deref(), Some("A"));
    assert_eq!(pref.last_thought_level_value.as_deref(), Some("low"));
    for (key, value) in [("model", "C"), ("reasoning_effort", "medium")] {
        service
            .set_config_option("u1", &chat, key, SetConfigOptionRequest { value: value.into() })
            .await
            .unwrap();
    }
    let pref = prefs.get_for_user("u1", definition).await.unwrap().unwrap();
    assert_eq!(pref.last_model_id.as_deref(), Some("C"));
    assert_eq!(pref.last_thought_level_value.as_deref(), Some("medium"));
}

#[tokio::test]
async fn provider_model_error_never_clears_explicit_seeds_or_replays_with_defaults() {
    let driver = Arc::new(Driver::default());
    let (svc, repo, _, conversations, _, _, _) = setup_with_manager(driver.clone()).await;
    repo.insert(&task("terminal", "", Some("retired-at-send"), None))
        .await
        .unwrap();
    let (chat, result) = run(&svc, repo.as_ref(), "terminal", 1).await;
    let error = result.last_error.unwrap();
    assert!(
        error.contains("retired-at-send") && error.contains("provider rejected model"),
        "{error}"
    );
    assert_eq!(
        *driver.calls.lock().unwrap(),
        ["mode=default", "model=retired-at-send", "prompt"]
    );
    let row = conversations.get("u1", &chat).await.unwrap().unwrap();
    let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert_eq!(extra["current_model_id"], "retired-at-send");
    let snapshot = conversations
        .get_assistant_snapshot("u1", &chat)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.resolved_model_id.as_deref(), Some("retired-at-send"));
    let sessions = SqliteAcpSessionRepository::new(conversations.sqlite_pool.clone());
    let state = sessions
        .load_runtime_state_for_user("u1", &chat)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.current_model_id.as_deref(), Some("retired-at-send"));
}

#[tokio::test]
async fn unconfirmed_effort_blocks_prompt_even_after_model_success() {
    let driver = Arc::new(Driver::default());
    let (svc, repo, _, _, _, _, _) = setup_with_manager(driver.clone()).await;
    repo.insert(&task("reject-effort", "", Some("B"), Some("unconfirmed")))
        .await
        .unwrap();
    let (_, result) = run(&svc, repo.as_ref(), "reject-effort", 1).await;
    let error = result.last_error.unwrap();
    assert!(
        error.contains("model=B") && error.contains("unconfirmed") && error.contains("did not confirm"),
        "{error}"
    );
    assert_eq!(
        *driver.calls.lock().unwrap(),
        ["mode=default", "model=B", "reasoning_effort=unconfirmed"]
    );
}
