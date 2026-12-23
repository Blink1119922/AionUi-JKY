use super::*;

#[tokio::test]
async fn send_message_evicts_acp_task_after_terminal_error() {
    let (svc, _broadcaster, _repo, _default_task_mgr) = make_service();
    let task_mgr = Arc::new(MockTaskManager::new());
    let conv = svc.create("user_1", make_create_req()).await.unwrap();

    let scripted_agent = Arc::new(ScriptedAgent::new(
        &conv.id,
        vec![vec![AgentStreamEvent::Error(ErrorEventData::legacy(
            "mock terminal error",
            Some(AgentErrorCode::UnknownUpstreamError),
        ))]],
    ));
    task_mgr.insert_agent(&conv.id, AgentInstance::Mock(scripted_agent));

    let task_mgr_dyn: Arc<dyn IWorkerTaskManager> = task_mgr.clone();
    svc.send_message("user_1", &conv.id, make_send_req(), &task_mgr_dyn)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if task_mgr.kill_count() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ACP terminal error should evict the cached task");
    wait_for_turn_released(&svc, &conv.id).await;

    assert_eq!(task_mgr.active_count(), 0);
    assert_eq!(
        task_mgr.kill_records(),
        vec![(conv.id.clone(), Some(AgentKillReason::AgentErrorRecovery))]
    );
}

async fn assert_terminal_model_error_clears_persisted_acp_model(error_code: AgentErrorCode, error_label: &str) {
    let acp_session_repo = Arc::new(StubAcpSessionRepo::default());
    let (svc, _broadcaster, repo, _default_task_mgr) = make_service_with_resolver_and_acp_session_repo(
        Arc::new(FixedSkillResolver { names: vec![] }),
        acp_session_repo.clone(),
    );
    let task_mgr = Arc::new(MockTaskManager::new());
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    let workspace = ensure_test_workspace_path();
    repo.update(
        "user_1",
        &conv.id,
        &ConversationRowUpdate {
            extra: Some(
                serde_json::to_string(&json!({
                    "workspace": workspace,
                    "current_model_id": "deepseek-v4-pro",
                }))
                .unwrap(),
            ),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let scripted_agent = Arc::new(ScriptedAgent::new(
        &conv.id,
        vec![vec![AgentStreamEvent::Error(ErrorEventData::legacy(
            "The configured model cannot be used with the provider.",
            Some(error_code),
        ))]],
    ));
    task_mgr.insert_agent(&conv.id, AgentInstance::Mock(scripted_agent));

    let task_mgr_dyn: Arc<dyn IWorkerTaskManager> = task_mgr.clone();
    svc.send_message("user_1", &conv.id, make_send_req(), &task_mgr_dyn)
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let saves = acp_session_repo.runtime_state_saves();
            if saves
                .iter()
                .any(|call| call.conversation_id == conv.id && call.current_model_id == Some(None))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{error_label} should clear persisted ACP model"));
    wait_for_turn_released(&svc, &conv.id).await;

    assert_eq!(task_mgr.active_count(), 0);
    assert_eq!(
        acp_session_repo.runtime_state_saves(),
        vec![RuntimeStateSaveCall {
            conversation_id: conv.id.clone(),
            current_mode_id: None,
            current_model_id: Some(None),
            config_selections_json: None,
        }]
    );

    let row = repo.get("user_1", &conv.id).await.unwrap().unwrap();
    let extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
    assert!(extra.get("workspace").is_some());
    assert!(
        extra.get("current_model_id").is_none(),
        "{error_label} must clear conversation.extra.current_model_id so rebuild cannot reseed stale desired model"
    );
}

#[tokio::test]
async fn send_message_clears_persisted_acp_model_after_model_not_found() {
    assert_terminal_model_error_clears_persisted_acp_model(
        AgentErrorCode::UserLlmProviderModelNotFound,
        "model_not_found",
    )
    .await;
}

#[tokio::test]
async fn send_message_clears_persisted_acp_model_after_unsupported_model() {
    assert_terminal_model_error_clears_persisted_acp_model(
        AgentErrorCode::UserLlmProviderUnsupportedModel,
        "unsupported_model",
    )
    .await;
}

#[tokio::test]
async fn send_message_does_not_clear_persisted_acp_model_for_other_terminal_errors() {
    let acp_session_repo = Arc::new(StubAcpSessionRepo::default());
    let (svc, _broadcaster, _repo, _default_task_mgr) = make_service_with_resolver_and_acp_session_repo(
        Arc::new(FixedSkillResolver { names: vec![] }),
        acp_session_repo.clone(),
    );
    let task_mgr = Arc::new(MockTaskManager::new());
    let conv = svc.create("user_1", make_create_req()).await.unwrap();

    let scripted_agent = Arc::new(ScriptedAgent::new(
        &conv.id,
        vec![vec![AgentStreamEvent::Error(ErrorEventData::legacy(
            "Unknown upstream error.",
            Some(AgentErrorCode::UnknownUpstreamError),
        ))]],
    ));
    task_mgr.insert_agent(&conv.id, AgentInstance::Mock(scripted_agent));

    let task_mgr_dyn: Arc<dyn IWorkerTaskManager> = task_mgr.clone();
    svc.send_message("user_1", &conv.id, make_send_req(), &task_mgr_dyn)
        .await
        .unwrap();
    wait_for_turn_released(&svc, &conv.id).await;

    assert_eq!(task_mgr.active_count(), 0);
    assert!(acp_session_repo.runtime_state_saves().is_empty());
}

#[tokio::test]
async fn bound_resume_business_error_preserves_anchor_but_failed_handshake_replays_fresh() {
    use aionui_ai_agent::WorkerTaskManagerImpl;
    use aionui_ai_agent::session_agent::{SessionAgentTask, SessionAnchorOrigin};
    use aionui_ai_agent::task_manager::AgentFactory;
    use aionui_session::testing::{FakeAgentIo, FakeSpawner};
    use aionui_session::{AcpConnection, BackendConnection, BackendError, SessionConfig, SessionSpec};
    use futures_util::FutureExt as _;

    for handshake_fails in [false, true] {
        let acp_repo = Arc::new(StubAcpSessionRepo::with_session_id("sid-valid"));
        let (svc, _broadcaster, _repo, _) = make_service_with_resolver_and_acp_session_repo(
            Arc::new(FixedSkillResolver { names: vec![] }),
            acp_repo.clone(),
        );
        let conv = svc.create("user_1", make_create_req()).await.unwrap();
        let dead_session_error = json!({"code": -32602, "message": "session not found: sid-valid"});
        let init = json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}});
        let open = if handshake_fails {
            json!({"jsonrpc":"2.0","id":2,"error":dead_session_error})
        } else {
            json!({"jsonrpc":"2.0","id":2,"result":{}})
        };
        let prompt_failure = json!({"jsonrpc":"2.0","id":3,"error":dead_session_error});
        let wire = FakeAgentIo::never_exits(Vec::new()).with_gated_segments(vec![
            format!("{init}\n{open}\n").into_bytes(),
            format!("{prompt_failure}\n").into_bytes(),
            b"\n".to_vec(),
        ]);
        let input = wire.captured_stdin();
        let release = wire.segment_releaser();
        let wire = Arc::new(Mutex::new(Some(wire)));
        let observed_anchors = Arc::new(Mutex::new(Vec::new()));
        let first_backend_was_bound = Arc::new(AtomicBool::new(false));
        let fresh = Arc::new(ScriptedAgent::new(
            &conv.id,
            vec![vec![AgentStreamEvent::Finish(FinishEventData::default())]],
        ));
        let factory: AgentFactory = Arc::new({
            let fresh = fresh.clone();
            let anchors = observed_anchors.clone();
            let was_bound = first_backend_was_bound.clone();
            let acp_repo = acp_repo.clone();
            move |options| {
                let wire = wire.clone();
                let fresh = fresh.clone();
                let was_bound = was_bound.clone();
                let acp_repo = acp_repo.clone();
                let AgentSessionKind::Acp(context) = &options.context.kind else {
                    panic!("the test conversation must build ACP options");
                };
                let sid = context.session_id.clone();
                let first = {
                    let mut anchors = anchors.lock().unwrap();
                    let first = anchors.is_empty();
                    anchors.push(sid.clone());
                    first
                };
                async move {
                    if !first {
                        return Ok(AgentInstance::Mock(fresh));
                    }
                    let sid = sid.expect("the first build must resume the stored session");
                    let ctx = options.context.conversation;
                    let connection = AcpConnection::new(
                        Arc::new(FakeSpawner::new()),
                        aionui_common::CommandSpec {
                            command: "test-only-acp".into(),
                            args: vec![],
                            env: vec![],
                            cwd: None,
                        },
                    )
                    .with_startup_io_for_test(move || Box::new(wire.lock().unwrap().take().unwrap()));
                    let backend = connection
                        .open_session(
                            SessionSpec::Resume {
                                session_id: ctx.conversation_id.clone(),
                                backend_session_id: Some(sid.clone()),
                            },
                            SessionConfig::default(),
                        )
                        .await
                        .map_err(|error| match error {
                            BackendError::SessionNotFound(_) => AcpError::SessionNotFound {
                                session_id: sid.clone(),
                            }
                            .into(),
                            other => AgentError::bad_gateway(other.to_string()),
                        })?;
                    assert_eq!(backend.current_backend_session_id().as_deref(), Some(sid.as_str()));
                    was_bound.store(true, Ordering::SeqCst);
                    Ok(AgentInstance::Session(SessionAgentTask::new_with_preload_and_origin(
                        AgentType::Acp,
                        ctx.conversation_id,
                        "user_1".into(),
                        ensure_test_workspace_path(),
                        backend,
                        Some(acp_repo),
                        &aionui_api_types::AgentHandshake::default(),
                        None,
                        None,
                        SessionAnchorOrigin::Resume(sid),
                    )))
                }
                .boxed()
            }
        });
        let manager: Arc<dyn IWorkerTaskManager> = Arc::new(WorkerTaskManagerImpl::new(factory));
        let wait_for_method = |method: &'static str| {
            let input = input.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(3), async move {
                    loop {
                        let found = input.lock().await.split(|byte| *byte == b'\n').any(|line| {
                            serde_json::from_slice::<serde_json::Value>(line)
                                .is_ok_and(|value| value["method"] == method)
                        });
                        if found {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("missing ACP request {method}"));
            }
        };
        svc.send_message("user_1", &conv.id, make_send_req(), &manager)
            .await
            .unwrap();
        wait_for_method("session/load").await;
        release();
        if !handshake_fails {
            wait_for_method("session/prompt").await;
            release();
        }
        wait_for_turn_released(&svc, &conv.id).await;
        let anchors = observed_anchors.lock().unwrap().clone();
        assert_eq!(first_backend_was_bound.load(Ordering::SeqCst), !handshake_fails);
        if handshake_fails {
            assert_eq!(anchors, vec![Some("sid-valid".to_owned()), None]);
            assert_eq!(acp_repo.session_id.lock().unwrap().as_deref(), None);
            assert_eq!(fresh.sent_contents(), vec!["Hello"]);
        } else {
            assert_eq!(anchors.first().unwrap().as_deref(), Some("sid-valid"));
            assert!(anchors.iter().all(|sid| sid.as_deref() == Some("sid-valid")));
            assert_eq!(acp_repo.session_id.lock().unwrap().as_deref(), Some("sid-valid"));
        }
        release();
        release();
        manager.kill_and_wait_checked(&conv.id, None).await.unwrap();
    }
}

#[tokio::test]
async fn continuation_failure_keeps_anchor_and_uses_the_full_attempt_for_replay() {
    struct OneSkill;

    #[async_trait::async_trait]
    impl SkillResolver for OneSkill {
        async fn auto_inject_names(&self) -> Vec<String> {
            vec!["test-skill".into()]
        }

        async fn resolve_skills(&self, _names: &[String]) -> Vec<ResolvedAgentSkill> {
            Vec::new()
        }

        async fn load_skill_bodies_for_user(
            &self,
            _user_id: &str,
            names: &[String],
        ) -> Vec<crate::skill_resolver::LoadedAgentSkill> {
            assert_eq!(names, &["test-skill"]);
            vec![crate::skill_resolver::LoadedAgentSkill {
                name: "test-skill".into(),
                body: "Test skill body".into(),
                source_path: std::env::temp_dir(),
            }]
        }
    }

    let acp_repo = Arc::new(StubAcpSessionRepo::with_session_id("sid-valid"));
    let (svc, _broadcaster, repo, _) =
        make_service_with_resolver_and_acp_session_repo(Arc::new(OneSkill), acp_repo.clone());
    let conv = svc.create("user_1", make_create_req()).await.unwrap();
    let mut agent = ScriptedAgent::new(
        &conv.id,
        vec![
            vec![
                AgentStreamEvent::Text(TextEventData {
                    content: "Visible first segment [LOAD_SKILL: test-skill]".into(),
                }),
                AgentStreamEvent::Finish(FinishEventData::default()),
            ],
            vec![AgentStreamEvent::Error(ErrorEventData {
                antigravity_attempt: None,
                retryable: Some(true),
                ..ErrorEventData::legacy(
                    "session not found: sid-valid",
                    Some(AgentErrorCode::UserAgentSessionNotFound),
                )
            })],
        ],
    );
    // Even positive per-instance proof cannot overrule a visible earlier segment.
    agent.proven_resume_failure_sid = Some("sid-valid".into());
    let agent = Arc::new(agent);
    let manager = Arc::new(RebuildingScriptedTaskManager::new(vec![AgentInstance::Mock(
        agent.clone(),
    )]));
    let handle: Arc<dyn IWorkerTaskManager> = manager.clone();

    svc.send_message("user_1", &conv.id, make_send_req(), &handle)
        .await
        .unwrap();
    wait_for_turn_released(&svc, &conv.id).await;

    let sent = agent.sent_contents();
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("[Skill: test-skill]"));
    assert!(
        repo_messages_asc(&repo, &conv.id, 20)
            .await
            .iter()
            .any(|msg| msg.content.contains("Visible first segment"))
    );
    assert_eq!(manager.build_count(), 1);
    assert_eq!(manager.kill_count(), 1);
    assert_eq!(acp_repo.session_id.lock().unwrap().as_deref(), Some("sid-valid"));
}
