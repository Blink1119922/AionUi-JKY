use super::*;
use crate::stream_relay::{RelayOutcome, RelayTerminal};
use crate::{AcpAnchorResetOutcome, AcpAnchorResetRequest};
use aionui_ai_agent::AntigravityTransport;
use aionui_db::{AcpAnchorControl, AcpAnchorTicket, SqliteAcpSessionRepository, SqliteConversationRepository};

const USER: &str = "system_default_user";

struct ChangingRules {
    calls: AtomicUsize,
    unavailable: bool,
}

#[tokio::test]
async fn single_chat_context_reset_conflicts_preserve_the_old_anchor() {
    tokio::time::timeout(Duration::from_secs(5), async {
        use crate::runtime_state::ContextOperation;
        let fixture = ResetFixture::new().await;
        let (id, _) = fixture.create_bound("antigravity", "antigravity").await;
        let state = fixture.service.runtime_state();
        let assert_reset_busy = || async {
            let error = fixture
                .service
                .reset_context(USER, &id, Default::default())
                .await
                .unwrap_err();
            assert!(matches!(error, ConversationError::ConversationBusy { .. }));
            let row = fixture.anchors.get_for_user(USER, &id).await.unwrap().unwrap();
            assert_eq!(row.session_id.as_deref(), Some("old-sid"));
            assert_eq!(
                AcpAnchorControl::decode(&row.session_config).unwrap(),
                AcpAnchorControl::default()
            );
        };
        let turn = state.try_claim_turn(&id, "existing-turn").unwrap();
        assert_reset_busy().await;
        let midturn = state.begin_midturn_delivery(&id, "existing-turn").unwrap().unwrap();
        drop(turn);
        assert_reset_busy().await;
        drop(midturn);
        state.begin_restart(&id).unwrap();
        assert_reset_busy().await;
        state.clear_restarting(&id);
        {
            let _reset = state.begin_destructive_reset(&id).unwrap();
            assert_reset_busy().await;
        }
        {
            let _config = state.begin_config_update(&id).unwrap();
            assert_reset_busy().await;
        }
        {
            let _ensure = state.begin_ensure_runtime(&id).unwrap();
            assert_reset_busy().await;
        }

        let _reset = state
            .begin_context_reset(&id, ContextOperation::Reset, "active")
            .unwrap();
        let run = fixture
            .service
            .run_agent_turn(ConversationAgentTurnRequest {
                user_id: USER.into(),
                conversation_id: id.clone(),
                content: "ordinary internal turn".into(),
                files: Vec::new(),
                inject_skills: Vec::new(),
                required_runtime_mode: None,
                required_runtime_model: None,
                required_runtime_thought_level: None,
                persist_user_message: false,
                user_message_hidden: false,
                on_started: None,
                delivery_budget: Default::default(),
            })
            .await;
        assert!(matches!(run, Err(ConversationError::Busy { .. })));
        assert_eq!(fixture.task_manager.kill_count(), 0);
    })
    .await
    .expect("both directions of runtime admission");
}

#[async_trait::async_trait]
impl AssistantRuleDispatcher for ChangingRules {
    async fn read_rule(&self, _user_id: &str, _id: &str, _locale: Option<&str>) -> Result<String, ExtensionError> {
        if self.unavailable {
            return Err(ExtensionError::NotFound("test rules".into()));
        }
        Ok(format!("rule version {}", self.calls.fetch_add(1, Ordering::Relaxed)))
    }

    async fn write_rule(&self, _: &str, _: &str, _: Option<&str>, _: &str) -> Result<(), ExtensionError> {
        unreachable!()
    }
    async fn delete_rule(&self, _: &str, _: &str) -> Result<bool, ExtensionError> {
        unreachable!()
    }
    async fn read_skill(&self, _: &str, _: &str, _: Option<&str>) -> Result<String, ExtensionError> {
        unreachable!()
    }
    async fn write_skill(&self, _: &str, _: &str, _: Option<&str>, _: &str) -> Result<(), ExtensionError> {
        unreachable!()
    }
    async fn delete_skill(&self, _: &str, _: &str) -> Result<bool, ExtensionError> {
        unreachable!()
    }
}

#[tokio::test]
async fn single_chat_context_reset_rejects_unavailable_or_changed_rules_before_clear() {
    tokio::time::timeout(Duration::from_secs(5), async {
        use aionui_api_types::{ContextResetDiagnostic as Diagnostic, ContextResetRequest};
        let fixture = ResetFixture::new().await;
        let (id, _) = fixture.create_bound("antigravity", "antigravity").await;
        fixture.seed_assistant_snapshot(&id, "pinned", None).await;
        let before = fixture.anchors.get_for_user(USER, &id).await.unwrap().unwrap();
        fixture
            .task_manager
            .get_or_build_task(&id, fixture.options(&id).await)
            .await
            .unwrap();
        assert!(fixture.task_manager.get_task(&id).is_some());
        for (unavailable, expected) in [
            (true, Diagnostic::GuardFailedRulesUnavailable),
            (false, Diagnostic::GuardFailedRulesChanged),
        ] {
            fixture.service.with_assistant_dispatcher(Arc::new(ChangingRules {
                calls: AtomicUsize::new(0),
                unavailable,
            }));
            assert!(matches!(
                fixture.service.reset_context(USER, &id, ContextResetRequest::default()).await,
                Err(ConversationError::ContextReset(diagnostic)) if diagnostic == expected
            ));
            let after = fixture.anchors.get_for_user(USER, &id).await.unwrap().unwrap();
            assert_eq!(before.session_id, after.session_id);
            assert_eq!(before.session_config, after.session_config);
            assert_eq!(fixture.task_manager.kill_count(), 0);
            assert!(fixture.task_manager.get_task(&id).is_some());
        }
    })
    .await
    .expect("rules guard");
}

#[tokio::test]
async fn single_chat_context_reset_releases_a_file_selected_before_the_final_rule_check() {
    tokio::time::timeout(Duration::from_secs(10), async {
        use aionui_api_types::{ContextResetDiagnostic as Diagnostic, ContextResetRequest};
        let fixture = ResetFixture::new().await;
        let (id, _) = fixture.create_bound("antigravity", "antigravity").await;
        let (other, _) = fixture.create_bound("antigravity", "antigravity").await;
        for id in [&id, &other] {
            fixture
                .conversations
                .update(
                    USER,
                    id,
                    &ConversationRowUpdate {
                        extra: Some(r#"{"backend":"antigravity"}"#.into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            fixture.seed_assistant_snapshot(id, "pinned", None).await;
        }
        let file = fixture.workspace.path().join("tmp/handoffs/reusable.md");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "handoff").unwrap();
        fixture.service.with_assistant_dispatcher(Arc::new(ChangingRules {
            calls: AtomicUsize::new(0),
            unavailable: false,
        }));
        for id in [id, other] {
            let result = fixture
                .service
                .reset_context(
                    USER,
                    &id,
                    ContextResetRequest {
                        handoff_path: Some("reusable.md".into()),
                        ..Default::default()
                    },
                )
                .await;
            // Both requests got past file admission to the final rule check.
            assert!(matches!(
                result,
                Err(ConversationError::ContextReset(Diagnostic::GuardFailedRulesChanged))
            ));
            let row = fixture.anchors.get_for_user(USER, &id).await.unwrap().unwrap();
            assert_eq!(row.session_id.as_deref(), Some("old-sid"));
        }
    })
    .await
    .expect("failed preflight rolled back its handoff file reservation");
}

struct ResetFixture {
    service: ConversationService,
    conversations: Arc<SqliteConversationRepository>,
    anchors: Arc<SqliteAcpSessionRepository>,
    task_manager: Arc<MockTaskManager>,
    assistants: SqliteAssistantDefinitionRepository,
    workspace: tempfile::TempDir,
}

impl ResetFixture {
    async fn new() -> Self {
        let db = init_database_memory().await.unwrap();
        let conversations = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        let anchors = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
        let task_manager = Arc::new(MockTaskManager::new());
        let workspace = tempfile::tempdir().unwrap();
        let service = ConversationService::new(
            workspace.path().to_path_buf(),
            Arc::new(MockBroadcaster::new()),
            Arc::new(FixedSkillResolver { names: vec![] }),
            task_manager.clone(),
            conversations.clone(),
            Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone())),
            anchors.clone(),
        );
        Self {
            service,
            conversations,
            anchors,
            task_manager,
            assistants: SqliteAssistantDefinitionRepository::new(db.pool().clone()),
            workspace,
        }
    }

    async fn create_bound(&self, kind: &str, backend: &str) -> (String, AcpAnchorTicket) {
        let created = self
            .service
            .create(
                USER,
                serde_json::from_value(json!({
                    "type": kind,
                    "extra": {
                        "workspace": self.workspace.path(),
                        "backend": backend,
                        "session_mode": "auto",
                        "current_model_id": "creation-model"
                    },
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            self.anchors
                .update_session_id_for_user(USER, &created.id, "old-sid")
                .await
                .unwrap()
        );
        (
            created.id,
            AcpAnchorTicket {
                expected_prev_session_id: Some("old-sid".into()),
                ..Default::default()
            },
        )
    }

    async fn seed_assistant_snapshot(&self, cid: &str, model: &str, thought_level: Option<&str>) {
        let row = self.anchors.get_for_user(USER, cid).await.unwrap().unwrap();
        upsert_test_assistant_definition_with_thought_level(
            &self.assistants,
            "review-definition",
            "review-assistant",
            &row.agent_id,
            "auto",
            "auto",
            "auto",
        )
        .await;
        self.conversations
            .upsert_assistant_snapshot(
                USER,
                &UpsertConversationAssistantSnapshotParams {
                    conversation_id: cid,
                    assistant_definition_id: "review-definition",
                    assistant_id: "review-assistant",
                    assistant_source: "builtin",
                    agent_id: &row.agent_id,
                    rules_content: "",
                    default_model_mode: "auto",
                    resolved_model_id: Some(model),
                    default_permission_mode: "auto",
                    resolved_permission_value: None,
                    default_thought_level_mode: "auto",
                    resolved_thought_level_value: thought_level,
                    default_skills_mode: "auto",
                    resolved_skill_ids: "[]",
                    resolved_disabled_builtin_skill_ids: "[]",
                    default_mcps_mode: "auto",
                    resolved_mcp_ids: "[]",
                },
            )
            .await
            .unwrap();
    }

    async fn options(&self, cid: &str) -> BuildTaskOptions {
        let row = self.conversations.get(USER, cid).await.unwrap().unwrap();
        self.service.build_task_options_for_runtime(&row, None).await.unwrap()
    }
}

fn reset_request<'a>(id: &'a str, expected: &'a AcpAnchorTicket) -> AcpAnchorResetRequest<'a> {
    AcpAnchorResetRequest {
        request_id: id,
        scope: "conversation",
        idempotency_key: None,
        expected,
    }
}

#[tokio::test]
async fn reset_and_fresh_build_keep_the_same_confirmed_model_as_the_read_api() {
    let fixture = ResetFixture::new().await;
    for (selections, expected) in [
        (r#"{"model":" new-model ","mode":" new-mode "}"#, "new-model"),
        (r#"{"model":"  ","mode":" new-mode "}"#, "snap-model"),
    ] {
        let (cid, ticket) = fixture.create_bound("acp", "codex").await;
        fixture
            .anchors
            .save_runtime_state_for_user(
                USER,
                &cid,
                &SaveRuntimeStateParams {
                    current_model_id: Some(Some("old-model")),
                    current_mode_id: Some(Some("old-mode")),
                    config_selections_json: Some(Some(selections)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        fixture.seed_assistant_snapshot(&cid, " snap-model ", None).await;
        assert_eq!(
            fixture.service.confirmed_model_id(USER, &cid).await.unwrap().as_deref(),
            Some(expected)
        );
        let AgentSessionKind::Acp(context) = fixture.options(&cid).await.context.kind else {
            unreachable!()
        };
        let snapshot = context.session_snapshot.unwrap();
        assert_eq!(snapshot.current_model_id.unwrap().as_str(), expected);
        assert_eq!(snapshot.current_mode_id.unwrap().as_str(), "new-mode");
        assert!(matches!(
            fixture
                .service
                .begin_acp_anchor_reset(USER, &cid, reset_request("review-reset", &ticket))
                .await
                .unwrap(),
            AcpAnchorResetOutcome::Cleared(_)
        ));
        assert_eq!(
            fixture.service.confirmed_model_id(USER, &cid).await.unwrap().as_deref(),
            Some(expected)
        );
        let AgentSessionKind::Acp(context) = fixture.options(&cid).await.context.kind else {
            unreachable!()
        };
        assert!(context.session_id.is_none());
        let snapshot = context.session_snapshot.unwrap();
        assert_eq!(snapshot.current_model_id.unwrap().as_str(), expected);
        assert_eq!(snapshot.current_mode_id.unwrap().as_str(), "new-mode");
    }
}

#[tokio::test]
async fn legacy_preflight_leaves_the_old_anchor_and_acp_can_rebuild_with_the_same_config() {
    let fixture = ResetFixture::new().await;
    for (key, seed_source) in [
        ("effort", "runtime"),
        ("thought_level", "runtime"),
        ("verbosity", "runtime"),
        ("thought_level", "extra"),
        ("effort", "assistant_snapshot"),
    ] {
        let (cid, ticket) = fixture.create_bound("antigravity", "antigravity").await;
        match seed_source {
            "runtime" => {
                fixture
                    .anchors
                    .save_runtime_state_for_user(
                        USER,
                        &cid,
                        &SaveRuntimeStateParams {
                            config_selection: Some((key, "high")),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            "extra" => fixture
                .service
                .update_extra(USER, &cid, json!({"thought_level": "high"}))
                .await
                .unwrap(),
            _ => {
                fixture
                    .seed_assistant_snapshot(&cid, "snapshot-model", Some("high"))
                    .await
            }
        }
        let before = fixture.anchors.get_for_user(USER, &cid).await.unwrap().unwrap();
        let error = fixture
            .service
            .begin_acp_anchor_reset_with_transport(
                USER,
                &cid,
                reset_request("legacy", &ticket),
                Some(AntigravityTransport::DirectCli),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            ConversationError::ContextReset(aionui_api_types::ContextResetDiagnostic::LegacyFallbackUnsupportedConfig)
        ));
        let after = fixture.anchors.get_for_user(USER, &cid).await.unwrap().unwrap();
        assert_eq!(after.session_id, before.session_id);
        assert_eq!(after.session_config, before.session_config);
        assert!(matches!(
            fixture
                .service
                .begin_acp_anchor_reset_with_transport(
                    USER,
                    &cid,
                    reset_request("legacy", &ticket),
                    Some(AntigravityTransport::AgyAcp),
                )
                .await
                .unwrap(),
            AcpAnchorResetOutcome::Cleared(_)
        ));
        let AgentSessionKind::Antigravity(context) = fixture.options(&cid).await.context.kind else {
            unreachable!()
        };
        assert!(context.session_id.is_none());
        let key = if seed_source == "extra" { "effort" } else { key };
        let snapshot = context.session_snapshot.unwrap();
        assert_eq!(
            snapshot
                .config_selections
                .get(&aionui_ai_agent::shared_kernel::ConfigKey::new(key))
                .unwrap()
                .as_str(),
            "high"
        );
    }
}

#[tokio::test]
async fn delayed_old_model_error_leaves_the_replacement_task_and_model_intact() {
    let fixture = ResetFixture::new().await;
    let (cid, old_ticket) = fixture.create_bound("acp", "codex").await;
    let old = AgentInstance::Mock(Arc::new(MockAgent::new(&cid)));
    fixture.task_manager.insert_agent(&cid, old.clone());
    fixture.seed_assistant_snapshot(&cid, "model-a", None).await;
    let AcpAnchorResetOutcome::Cleared(new_ticket) = fixture
        .service
        .begin_acp_anchor_reset(USER, &cid, reset_request("takeover", &old_ticket))
        .await
        .unwrap()
    else {
        panic!("takeover did not clear the old anchor")
    };
    let new = AgentInstance::Mock(Arc::new(MockAgent::new(&cid)));
    fixture.task_manager.insert_agent(&cid, new.clone());
    drop(
        fixture
            .service
            .persist_confirmed_model(USER, &cid, "model-b", Some(&new_ticket))
            .await
            .unwrap(),
    );
    let manager: Arc<dyn IWorkerTaskManager> = fixture.task_manager.clone();
    let outcome = RelayOutcome {
        terminal: RelayTerminal::Error {
            code: Some(AgentErrorCode::UserLlmProviderModelNotFound),
            retryable: Some(true),
        },
        ..Default::default()
    };
    assert!(
        !fixture
            .service
            .evict_acp_task_after_terminal_error(
                USER,
                &cid,
                AgentType::Acp,
                &outcome,
                &manager,
                None,
                Some(&old_ticket),
                Some(&old),
                None,
            )
            .await
    );
    assert!(fixture.task_manager.kill_records().is_empty());
    assert!(manager.get_task(&cid).unwrap().is_same_task(&new));
    assert_preserved_model(&fixture, &cid, "model-b").await;

    // The same task identity is current, but the failed session ID is stale.
    // A zero-row cleanup must leave both the seed and the snapshot alone.
    let wrong_sid = AcpAnchorTicket {
        expected_prev_session_id: Some("stale-sid".into()),
        ..new_ticket
    };
    assert!(
        fixture
            .service
            .evict_acp_task_after_terminal_error(
                USER,
                &cid,
                AgentType::Acp,
                &outcome,
                &manager,
                None,
                Some(&wrong_sid),
                Some(&new),
                None,
            )
            .await
    );
    assert_eq!(fixture.task_manager.kill_records().len(), 1);
    assert_preserved_model(&fixture, &cid, "model-b").await;
}

async fn assert_preserved_model(fixture: &ResetFixture, cid: &str, expected: &str) {
    let row = fixture.conversations.get(USER, cid).await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&row.extra).unwrap()["current_model_id"],
        expected
    );
    let snapshot = fixture
        .conversations
        .get_assistant_snapshot(USER, cid)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.resolved_model_id.as_deref(), Some(expected));
    let row = fixture.anchors.get_for_user(USER, cid).await.unwrap().unwrap();
    assert_eq!(AcpAnchorControl::decode(&row.session_config).unwrap().anchor_epoch, 1);
    let runtime = PersistedSessionState::decode(&row.session_config).unwrap();
    assert_eq!(runtime.current_model_id.as_deref(), Some(expected));
}
