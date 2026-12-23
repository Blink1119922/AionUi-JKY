use super::*;
use crate::AgentInstance;
use crate::shared_kernel::{ConfigKey, ConfigValue};
use aionui_db::AcpResetConfigSeed;
use aionui_session::{Admission, Capabilities, CommandReceipt, SessionSpec};
use futures_util::{StreamExt, stream};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

const USER: &str = "user-1";
const CID: &str = "conv-1";
const TIMEOUT: Duration = Duration::from_secs(5);

struct ControlledBackend {
    initial_sid: Option<String>,
    first_turn_sid: Option<String>,
    events: std::sync::Mutex<Option<mpsc::UnboundedReceiver<SessionEnvelope>>>,
    tx: mpsc::UnboundedSender<SessionEnvelope>,
    commands: std::sync::Mutex<Vec<Command>>,
}

impl ControlledBackend {
    fn new(initial_sid: Option<&str>, first_turn_sid: Option<&str>) -> Arc<Self> {
        let (tx, events) = mpsc::unbounded_channel();
        Arc::new(Self {
            initial_sid: initial_sid.map(str::to_owned),
            first_turn_sid: first_turn_sid.map(str::to_owned),
            events: std::sync::Mutex::new(Some(events)),
            tx,
            commands: Default::default(),
        })
    }

    fn emit_bound(&self, sid: &str) {
        self.emit(SessionEvent::BackendBound {
            backend_session_id: Some(sid.into()),
        });
    }

    fn emit(&self, event: SessionEvent) {
        self.tx
            .send(SessionEnvelope {
                session_id: CID.into(),
                turn_gen: 1,
                event,
            })
            .unwrap();
    }
}

#[tokio::test]
async fn stale_config_changed_cas_keeps_catalog_overrides_and_stream_unchanged() {
    use aionui_session::{ModeInfo, ModelInfo};

    let (repo, _db) = super::persist_tests::seeded_repo().await;
    let backend = ControlledBackend::new(Some("old"), None);
    let instance = task(backend.clone(), Some(repo.clone()), prepare(Default::default(), false));
    observed_binding(&instance).await.unwrap();
    let AgentInstance::Session(agent) = &instance else {
        unreachable!()
    };
    agent.runtime.set_model_override("model-a".into());
    agent.runtime.set_mode_override("mode-a".into());
    let mut frames = instance.as_task().subscribe();
    backend.emit(SessionEvent::CatalogUpdated {
        modes: vec![ModeInfo {
            id: "mode-a".into(),
            name: "A".into(),
            description: None,
        }],
        models: vec![ModelInfo {
            id: "model-a".into(),
            name: "A".into(),
            ..Default::default()
        }],
        slash_commands: vec![],
    });
    assert!(matches!(
        tokio::time::timeout(TIMEOUT, frames.recv()).await.unwrap().unwrap(),
        AgentStreamEvent::AcpConfigOption(_)
    ));
    let a = instance.as_task().acp_anchor_ticket().await.unwrap();
    let b = AcpAnchorControl {
        active_reset_request_id: Some("config-takeover".into()),
        anchor_epoch: 1,
        active_attach_attempt: 1,
        ..Default::default()
    };
    {
        let _commit = lock_acp_session_anchor(CID).await;
        assert!(
            repo.compare_and_swap_anchor_for_user(
                USER,
                CID,
                &a,
                AcpAnchorWrite::ClearForReset {
                    control: &b,
                    seed: &AcpResetConfigSeed::default()
                },
            )
            .await
            .unwrap()
        );
        assert!(
            repo.compare_and_swap_anchor_for_user(USER, CID, &b.ticket(None), AcpAnchorWrite::Bind("sid-b"),)
                .await
                .unwrap()
        );
        assert!(
            repo.compare_and_swap_anchor_for_user(
                USER,
                CID,
                &b.ticket(Some("sid-b".into())),
                AcpAnchorWrite::SaveRuntime(SaveRuntimeStateParams {
                    current_mode_id: Some(Some("mode-b")),
                    current_model_id: Some(Some("model-b")),
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
        );
    }
    // Simulate a change visible only in SQLite so A must reach the CAS.
    backend.emit(SessionEvent::ConfigChanged {
        mode: Some("late-mode".into()),
        model: Some("late-model".into()),
    });
    let mut outcome = instance.as_task().binding_result_watch();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if outcome.borrow_and_update().as_ref() == Some(&Err(AnchorBindingError::AnchorCasConflict)) {
                break;
            }
            outcome.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(agent.anchor_guard.is_revoked());
    assert_eq!(agent.runtime.mode_override().as_deref(), Some("mode-a"));
    assert_eq!(agent.runtime.model_override().as_deref(), Some("model-a"));
    assert!(matches!(
        frames.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let state = repo.load_runtime_state_for_user(USER, CID).await.unwrap().unwrap();
    assert_eq!(state.current_mode_id.as_deref(), Some("mode-b"));
    assert_eq!(state.current_model_id.as_deref(), Some("model-b"));
}

#[async_trait::async_trait]
impl SessionBackend for ControlledBackend {
    async fn dispatch(&self, command: Command) -> Result<CommandReceipt, BackendError> {
        if matches!(command, Command::Send { .. })
            && let Some(sid) = &self.first_turn_sid
        {
            self.emit_bound(sid);
        }
        self.commands.lock().unwrap().push(command);
        Ok(CommandReceipt {
            accepted: true,
            admission: Admission::Started,
            turn_gen: 1,
        })
    }

    fn events(&self) -> BoxStream<'static, SessionEnvelope> {
        let rx = self.events.lock().unwrap().take().unwrap();
        stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|frame| (frame, rx)) }).boxed()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    fn current_backend_session_id(&self) -> Option<String> {
        self.initial_sid.clone()
    }
}

fn task(
    backend: Arc<ControlledBackend>,
    repo: Option<Arc<dyn IAcpSessionRepository>>,
    anchor: PreparedAnchor,
) -> AgentInstance {
    AgentInstance::Session(SessionAgentTask::build_with_anchor(
        AgentType::Antigravity,
        CID.into(),
        USER.into(),
        ".".into(),
        backend,
        repo,
        CatalogPreload::default(),
        None,
        None,
        anchor,
    ))
}

fn prepare(ticket: AcpAnchorTicket, deferred: bool) -> PreparedAnchor {
    PreparedAnchor::new(
        CID,
        SessionAnchorOrigin::Captured {
            resume_session_id: ticket.expected_prev_session_id.clone(),
            ticket,
            requires_first_turn: deferred,
        },
    )
}

async fn observed_binding(agent: &AgentInstance) -> AnchorBindingResult {
    let mut rx = agent.as_task().binding_result_watch();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Some(result) = rx.borrow_and_update().clone() {
                return result;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("binding result")
}

#[tokio::test]
async fn delayed_attempt_a_cannot_bind_after_b_takes_over_and_only_b_publishes() {
    let (repo, _db) = super::persist_tests::seeded_repo().await;
    let mut control = AcpAnchorControl {
        active_reset_request_id: Some("r4-inflight".into()),
        anchor_epoch: 1,
        active_attach_attempt: 1,
        ..Default::default()
    };
    {
        let _commit = lock_acp_session_anchor(CID).await;
        assert!(
            repo.compare_and_swap_anchor_for_user(
                USER,
                CID,
                &AcpAnchorTicket::default(),
                AcpAnchorWrite::ClearForReset {
                    control: &control,
                    seed: &AcpResetConfigSeed::default(),
                },
            )
            .await
            .unwrap()
        );
    }
    let ticket_a = control.ticket(None);
    let anchor_a = prepare(ticket_a.clone(), false);
    let guard_a = anchor_a.guard.clone();
    let backend_a = ControlledBackend::new(None, None);
    let task_a = task(backend_a.clone(), Some(repo.clone()), anchor_a);

    let (ready_tx, ready_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let delayed_open = tokio::spawn(async move {
        let new_id = "late-a";
        assert!(!guard_a.is_revoked());
        ready_tx.send(()).unwrap();
        release_rx.await.unwrap();
        assert!(guard_a.is_revoked());
        backend_a.emit_bound(new_id);
    });
    ready_rx.await.unwrap();
    {
        let _commit = lock_acp_session_anchor(CID).await;
        control.active_attach_attempt = 2;
        assert!(
            repo.compare_and_swap_anchor_for_user(USER, CID, &ticket_a, AcpAnchorWrite::AdvanceAttempt(&control),)
                .await
                .unwrap()
        );
        aionui_db::invalidate_acp_attach_attempt(CID, &ticket_a);
        assert!(
            !repo
                .compare_and_swap_anchor_for_user(USER, CID, &ticket_a, AcpAnchorWrite::Bind("early-a"))
                .await
                .unwrap()
        );
    }
    let ticket_b = control.ticket(None);
    let task_b = task(
        ControlledBackend::new(Some("sid-b"), None),
        Some(repo.clone()),
        prepare(ticket_b.clone(), false),
    );
    let bound_b = observed_binding(&task_b).await.unwrap();
    assert!(bound_b.matches_attempt(&ticket_b));
    assert!(bound_b.persisted);

    release_tx.send(()).unwrap();
    delayed_open.await.unwrap();
    assert_eq!(
        observed_binding(&task_a).await,
        Err(AnchorBindingError::AnchorCasConflict)
    );
    assert!(task_a.bound_session_watch().borrow().is_none());
    let row = repo.get_for_user(USER, CID).await.unwrap().unwrap();
    assert_eq!(row.session_id.as_deref(), Some("sid-b"));
    assert_eq!(AcpAnchorControl::decode(&row.session_config).unwrap(), control);
    assert_eq!(task_b.bound_session_watch().borrow().as_ref(), Some(&bound_b));
}

#[tokio::test]
async fn fast_binding_is_replayable_and_legacy_waits_for_first_turn() {
    let (repo, _db) = super::persist_tests::seeded_repo().await;
    let legacy = task(
        ControlledBackend::new(None, Some("legacy-id")),
        Some(repo.clone()),
        prepare(Default::default(), true),
    );
    assert_eq!(
        legacy.wait_for_context_binding(TIMEOUT).await.unwrap(),
        crate::ContextBindingProgress::AnchorClearedAwaitingFirstTurn
    );
    assert!(legacy.bound_session_watch().borrow().is_none());
    assert!(
        repo.get_for_user(USER, CID)
            .await
            .unwrap()
            .unwrap()
            .session_id
            .is_none()
    );

    legacy
        .send_message(SendMessageData {
            content: "first turn".into(),
            msg_id: "msg-1".into(),
            turn_id: None,
            files: vec![],
            inject_skills: vec![],
        })
        .await
        .unwrap();
    let first = observed_binding(&legacy).await.unwrap();
    assert_eq!(first.backend_session_id, "legacy-id");
    assert!(first.persisted);
    assert_eq!(
        legacy.wait_for_context_binding(TIMEOUT).await.unwrap(),
        crate::ContextBindingProgress::BackendBound(first)
    );

    let fast = task(
        ControlledBackend::new(Some("fast-id"), None),
        None,
        prepare(Default::default(), false),
    );
    let bound = observed_binding(&fast).await.unwrap();
    assert_eq!(bound.backend_session_id, "fast-id");
    assert!(!bound.persisted);
    assert_eq!(fast.bound_session_watch().borrow().as_ref(), Some(&bound));
    assert_eq!(
        fast.wait_for_context_binding(TIMEOUT).await,
        Err(AnchorBindingError::Persistence)
    );
}

#[tokio::test]
async fn missing_row_binding_reports_conflict_without_local_anchor() {
    let (repo, _db) = super::persist_tests::seeded_repo().await;
    assert!(repo.delete_for_user(USER, CID).await.unwrap());
    let agent = task(
        ControlledBackend::new(Some("unconfirmed"), None),
        Some(repo),
        prepare(Default::default(), false),
    );
    assert_eq!(
        observed_binding(&agent).await,
        Err(AnchorBindingError::AnchorCasConflict)
    );
    assert!(agent.bound_session_watch().borrow().is_none());
}

#[tokio::test]
async fn confirmed_commands_survive_reset_and_seed_fresh_backend_configuration() {
    let (repo, _db) = super::persist_tests::seeded_repo().await;
    let seed = AcpResetConfigSeed {
        current_model_id: Some("initial-model".into()),
        current_mode_id: Some("initial-mode".into()),
        config_selections: [("effort".into(), "low".into())].into(),
        ..Default::default()
    };
    let backend = ControlledBackend::new(Some("old-sid"), None);
    let agent = task(backend.clone(), Some(repo.clone()), prepare(Default::default(), false));
    observed_binding(&agent).await.unwrap();
    for (key, value) in [
        ("model", "chosen-model"),
        ("mode", "chosen-mode"),
        ("custom", "compact"),
        ("thought_level", "high"),
    ] {
        agent.set_config_option(key, value).await.unwrap();
    }
    assert!(matches!(&backend.commands.lock().unwrap()[..], [
        Command::SetModel { model }, Command::SetMode { mode },
        Command::SetConfigOption { option_id: custom, value: custom_value },
        Command::SetConfigOption { option_id: effort, value: effort_value },
    ] if model == "chosen-model" && mode == "chosen-mode" && custom == "custom" && custom_value == "compact"
        && effort == "thought_level" && effort_value == "high"));
    let ticket = AcpAnchorTicket {
        expected_prev_session_id: Some("old-sid".into()),
        ..Default::default()
    };
    {
        let _commit = lock_acp_session_anchor(CID).await;
        assert!(
            repo.compare_and_swap_anchor_for_user(
                USER,
                CID,
                &ticket,
                AcpAnchorWrite::SaveRuntime(SaveRuntimeStateParams {
                    context_usage_json: Some(Some(r#"{"used":20}"#)),
                    ..Default::default()
                })
            )
            .await
            .unwrap()
        );
        assert!(
            repo.compare_and_swap_anchor_for_user(
                USER,
                CID,
                &ticket,
                AcpAnchorWrite::ClearForReset {
                    control: &AcpAnchorControl {
                        anchor_epoch: 1,
                        active_attach_attempt: 1,
                        active_reset_request_id: Some("r2".into()),
                        ..Default::default()
                    },
                    seed: &seed,
                }
            )
            .await
            .unwrap()
        );
    }
    let snapshot = crate::AcpSessionSyncService::new(repo)
        .load_snapshot_state(USER, CID)
        .await
        .unwrap();
    assert!(snapshot.context_usage.is_none());
    let config = AcpBuildExtra {
        current_model_id: seed.current_model_id,
        session_mode: seed.current_mode_id,
        thought_level: Some("low".into()),
        ..Default::default()
    };
    for backend in ["antigravity", "claude", "codex"] {
        let metadata = super::build_mapping_tests::test_metadata(Some(backend), None);
        let (spec, mode, model) = spec_mode_model(CID, None, &config, Some(&snapshot), &metadata);
        assert!(matches!(spec, SessionSpec::Fresh { .. }));
        assert_eq!(mode.as_deref(), Some("chosen-mode"));
        assert_eq!(model.as_deref(), Some("chosen-model"));
        assert_eq!(resolved_effort(&config, Some(&snapshot)).as_deref(), Some("high"));
        if backend == "antigravity" {
            assert_eq!(
                resolve_antigravity_model_and_mcp_specs(&config, Some(&snapshot), vec![])
                    .0
                    .as_deref(),
                Some("chosen-model")
            );
        }
    }
    let fresh = ControlledBackend::new(None, None);
    restore_acp_config_options(fresh.as_ref(), Some(&snapshot))
        .await
        .unwrap();
    assert_eq!(
        fresh.commands.lock().unwrap().as_slice(),
        &[Command::SetConfigOption {
            option_id: "custom".into(),
            value: "compact".into(),
        }]
    );
}

#[tokio::test]
async fn real_legacy_reattach_passes_confirmed_model_and_mode_to_the_first_turn() {
    use aionui_session::testing::FakeSpawner;

    let (repo, _db) = super::persist_tests::seeded_repo().await;
    let workspace = tempfile::tempdir().unwrap();
    let mut metadata = super::build_mapping_tests::test_metadata(Some("antigravity"), Some("yolo"));
    let config = AcpBuildExtra {
        current_model_id: Some("old-model".into()),
        session_mode: Some("yolo".into()),
        ..Default::default()
    };
    metadata.handshake.available_models = Some(serde_json::json!({
        "available_models": [{"id": "old-model", "label": "Old model"}],
        "current_model_id": "old-model",
    }));
    let hook = crate::antigravity_hook::session_hook_registration(
        workspace.path(),
        Some("http://127.0.0.1:12345"),
        workspace.path(),
        &std::env::current_exe().unwrap(),
        CID,
    );
    let build_inputs = |snapshot, ticket: AcpAnchorTicket| SessionBuildInputs {
        dynamic_mcp_server: None,
        conversation_id: CID.into(),
        user_id: USER.into(),
        workspace: workspace.path().to_string_lossy().into_owned(),
        config: &config,
        metadata: &metadata,
        skill_delivery: Default::default(),
        session_snapshot: snapshot,
        backend_session_id: ticket.expected_prev_session_id.clone(),
        anchor_ticket: Some(ticket),
        mcp_server_repo: None,
        runtime_env: &[],
        broadcaster: Arc::new(aionui_realtime::BroadcastEventBus::new(16)),
        catalog_writeback: None,
        acp_session_repo: Some(repo.clone()),
        prompt_dump_dir: None,
        permission_hook_body: None,
        antigravity_hook: Some(hook.clone()),
    };
    assert!(repo.update_session_id_for_user(USER, CID, "legacy-old").await.unwrap());
    let old_ticket = AcpAnchorTicket {
        expected_prev_session_id: Some("legacy-old".into()),
        ..Default::default()
    };
    let old = build_antigravity_instance_with_transport(
        build_inputs(None, old_ticket.clone()),
        Arc::new(FakeSpawner::new()),
        false,
        true,
    )
    .await
    .unwrap();
    let new_model = "gemini-3.1-pro-high";
    old.set_config_option("model", new_model).await.unwrap();
    old.set_config_option("mode", "plan").await.unwrap();
    let control = AcpAnchorControl {
        active_reset_request_id: Some("legacy-reattach".into()),
        anchor_epoch: 1,
        active_attach_attempt: 1,
        ..Default::default()
    };
    {
        let _commit = lock_acp_session_anchor(CID).await;
        assert!(
            repo.compare_and_swap_anchor_for_user(
                USER,
                CID,
                &old_ticket,
                AcpAnchorWrite::ClearForReset {
                    control: &control,
                    seed: &AcpResetConfigSeed::default()
                },
            )
            .await
            .unwrap()
        );
    }
    old.kill_and_wait_checked(None).await.unwrap();
    let snapshot = crate::AcpSessionSyncService::new(repo.clone())
        .load_snapshot_state(USER, CID)
        .await
        .unwrap();
    assert_eq!(
        snapshot.current_model_id.as_ref().map(|id| id.as_str()),
        Some(new_model)
    );
    assert_eq!(snapshot.current_mode_id.as_ref().map(|id| id.as_str()), Some("plan"));

    let spawner = Arc::new(FakeSpawner::new());
    let fresh = build_antigravity_instance_with_transport(
        build_inputs(Some(&snapshot), control.ticket(None)),
        spawner.clone(),
        false,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        fresh.wait_for_context_binding(TIMEOUT).await.unwrap(),
        crate::ContextBindingProgress::AnchorClearedAwaitingFirstTurn,
    );
    let send = fresh
        .send_message(SendMessageData {
            content: "first turn".into(),
            msg_id: "legacy-first".into(),
            turn_id: None,
            files: vec![],
            inject_skills: vec![],
        })
        .await;
    assert!(send.is_err(), "FakeSpawner records the turn without starting a process");
    let commands = spawner.commands().await;
    let argv = &commands
        .iter()
        .find(|cmd| cmd.args.iter().any(|arg| arg == "-p"))
        .expect("turn spawn")
        .args;
    assert!(argv.windows(2).any(|pair| pair[0] == "--model" && pair[1] == new_model));
    assert!(argv.windows(2).any(|pair| pair[0] == "--mode" && pair[1] == "plan"));
    assert!(argv.iter().any(|arg| arg == "--new-project"));
    assert!(!argv.iter().any(|arg| arg == "--conversation"));

    let mut unsupported = snapshot.clone();
    unsupported
        .config_selections
        .insert(ConfigKey::new("effort"), ConfigValue::new("high"));
    // An ordinary Legacy resume of an existing session that has never cleared
    // its anchor must NOT be blocked by historical generic selections.
    let ordinary_resume = build_antigravity_instance_with_transport(
        build_inputs(Some(&unsupported), old_ticket),
        spawner.clone(),
        false,
        false,
    )
    .await;
    assert!(ordinary_resume.is_ok(), "ordinary Legacy resume must still build");
    let rejected = build_antigravity_instance_with_transport(
        build_inputs(Some(&unsupported), control.ticket(None)),
        spawner,
        false,
        false,
    )
    .await;
    assert!(
        matches!(rejected, Err(AgentError::BadRequest(message)) if message == "legacy_fallback_unsupported_config")
    );
}

#[tokio::test]
async fn legacy_fresh_after_a_dead_anchor_is_not_a_new_context_reset() {
    tokio::time::timeout(TIMEOUT, async {
        use aionui_session::testing::FakeSpawner;
        let (repo, _db) = super::persist_tests::seeded_repo().await;
        let workspace = tempfile::tempdir().unwrap();
        let metadata = super::build_mapping_tests::test_metadata(Some("antigravity"), Some("yolo"));
        let config = AcpBuildExtra::default();
        let control = AcpAnchorControl {
            active_reset_request_id: Some("historical-reset".into()),
            anchor_epoch: 1,
            active_attach_attempt: 1,
            ..Default::default()
        };
        let seed = AcpResetConfigSeed {
            config_selections: [("effort".into(), "high".into())].into(),
            ..Default::default()
        };
        {
            let _commit = lock_acp_session_anchor(CID).await;
            assert!(
                repo.compare_and_swap_anchor_for_user(
                    USER,
                    CID,
                    &Default::default(),
                    AcpAnchorWrite::ClearForReset {
                        control: &control,
                        seed: &seed,
                    }
                )
                .await
                .unwrap()
            );
            assert!(
                repo.compare_and_swap_anchor_for_user(
                    USER,
                    CID,
                    &control.ticket(None),
                    AcpAnchorWrite::Bind("historical")
                )
                .await
                .unwrap()
            );
            assert!(
                repo.compare_and_swap_anchor_for_user(
                    USER,
                    CID,
                    &control.ticket(Some("historical".into())),
                    AcpAnchorWrite::ClearDeadAnchor
                )
                .await
                .unwrap()
            );
        }
        let row = repo.get_for_user(USER, CID).await.unwrap().unwrap();
        let ticket = AcpAnchorControl::decode(&row.session_config)
            .unwrap()
            .ticket(row.session_id);
        assert_eq!(ticket.anchor_epoch, 1);
        assert!(ticket.request_id.is_none());
        let snapshot = crate::AcpSessionSyncService::new(repo.clone())
            .load_snapshot_state(USER, CID)
            .await
            .unwrap();
        let agent = build_antigravity_instance_with_transport(
            SessionBuildInputs {
                conversation_id: CID.into(),
                user_id: USER.into(),
                workspace: workspace.path().to_string_lossy().into_owned(),
                config: &config,
                metadata: &metadata,
                skill_delivery: Default::default(),
                session_snapshot: Some(&snapshot),
                backend_session_id: None,
                anchor_ticket: Some(ticket),
                mcp_server_repo: None,
                dynamic_mcp_server: None,
                runtime_env: &[],
                broadcaster: Arc::new(aionui_realtime::BroadcastEventBus::new(16)),
                catalog_writeback: None,
                acp_session_repo: Some(repo),
                prompt_dump_dir: None,
                permission_hook_body: None,
                antigravity_hook: None,
            },
            Arc::new(FakeSpawner::new()),
            false,
            true,
        )
        .await
        .expect("historical effort does not block ordinary Legacy recovery");
        assert_eq!(
            agent.wait_for_context_binding(TIMEOUT).await.unwrap(),
            crate::ContextBindingProgress::AnchorClearedAwaitingFirstTurn
        );
        agent.kill_and_wait_checked(None).await.unwrap();
    })
    .await
    .expect("ordinary Legacy rebuild");
}
