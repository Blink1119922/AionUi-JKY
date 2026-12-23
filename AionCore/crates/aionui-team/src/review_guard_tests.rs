use std::time::Duration;

use aionui_api_types::{TeamAgentInput, TeamAgentResponse};
use aionui_db::{ConversationRowUpdate, IConversationRepository};
use serde_json::{Value, json};
use tokio::net::TcpStream;

use super::*;
use crate::TeamSession;
use crate::events::TEAM_CHILD_TURN_STARTED_EVENT;
use crate::mcp::protocol::{read_frame, write_frame};
use crate::test_utils::workspace_harness::{
    FullMockTeamRepo, MockConversationRepo, RecordingBroadcaster,
    setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster, single_agent_team_request,
};

const USER: &str = "review-guard-test";

#[test]
fn explicit_model_prefix_wins_over_backend() {
    for (model, expected) in [
        ("gemini-2.5-pro", ModelVendor::Google),
        ("models/gemini-3-pro", ModelVendor::Google),
        ("claude-sonnet-4-5", ModelVendor::Anthropic),
        ("anthropic/claude-sonnet-4-5", ModelVendor::Anthropic),
        ("opus-4", ModelVendor::Anthropic),
        ("sonnet", ModelVendor::Anthropic),
        ("haiku-3.5", ModelVendor::Anthropic),
        ("gpt-5", ModelVendor::OpenAi),
        ("openai:gpt-4o", ModelVendor::OpenAi),
        ("o1", ModelVendor::OpenAi),
        ("o3-pro", ModelVendor::OpenAi),
        ("o4-mini", ModelVendor::OpenAi),
        ("codex-mini", ModelVendor::OpenAi),
        ("default", ModelVendor::Google),
        (" AUTO ", ModelVendor::Google),
        ("inherit", ModelVendor::Google),
        ("Unspecified", ModelVendor::Google),
        ("none", ModelVendor::Google),
        ("", ModelVendor::Google),
    ] {
        assert_eq!(
            classify_runtime_vendor(Some(model), "antigravity", None),
            Ok(expected),
            "{model}"
        );
    }
    for model in ["qwen-max", "omni", "o3preview", "deepseek-r1"] {
        assert!(matches!(
            classify_runtime_vendor(Some(model), "antigravity", None),
            Err(VendorResolutionError::UnknownModel { .. })
        ));
    }
    assert!(matches!(
        classify_runtime_vendor(Some(""), "acp", None),
        Err(VendorResolutionError::MissingModelAndUnknownBackend { .. })
    ));
    assert_eq!(
        classify_runtime_vendor(None, " ACP ", Some(" CODEX ")),
        Ok(ModelVendor::OpenAi)
    );
}

#[test]
fn review_intent_and_metadata_are_structural() {
    assert!(is_review_fields("  @lead @worker [ReViEw]：implementation", None));
    assert!(is_review_fields("[review]", None));
    assert!(!is_review_fields("[review]ers", None));
    assert!(!is_review_fields("[reviewer] implementation", None));
    assert!(!is_review_fields("Review deployment checklist", None));
    assert!(is_review_fields("Independent check", Some(&json!({"review": {}}))));

    let original = json!({
        "write_vendors": ["openai"],
        "review": {"of_tasks": ["source"]},
        "review_gate_reason": "old",
        "custom": 7
    });
    let merged = merge_task_metadata(Some(original), &json!({"write_vendors": ["google", "openai"]}));
    let merged = merge_task_metadata(Some(merged), &review_gate_patch("passed"));
    assert_eq!(
        merged,
        json!({
            "write_vendors": ["openai", "google"],
            "review": {"of_tasks": ["source"]},
            "review_gate": "passed",
            "custom": 7
        })
    );
}

#[tokio::test]
async fn external_sources_use_only_the_configured_directory() {
    const CHILD: &str = "AIONUI_REVIEW_GUARD_TEST_CHILD";

    if let Ok(mode) = std::env::var(CHILD) {
        let metadata = json!({"review": {"external_run_ids": ["run-1"]}});
        let result = collect_review_sources("", Some(&metadata), &[]).await;
        if mode == "configured" {
            let sources = result.unwrap();
            assert_eq!(
                sources.get(&ModelVendor::Google).unwrap(),
                &BTreeSet::from(["external_run_ids:run-1".to_owned()])
            );

            let directory = sources_directory().unwrap();
            assert!(read_external_vendors(&directory, "../run-1").await.is_err());
            assert!(read_external_vendors(&directory, r"C:\run-1").await.is_err());
            assert!(read_external_vendors(&directory, "unknown").await.is_err());
            let vendors = read_external_vendors(&directory, "manifest-run")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(vendors, BTreeSet::from([ModelVendor::Anthropic, ModelVendor::OpenAi]));
        } else {
            let error = result.unwrap_err();
            assert!(error.to_string().contains(REVIEW_SOURCES_DIR_ENV));
        }
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("run-1.json"),
        r#"{"model":"models/gemini-3-pro"}"#,
    )
    .unwrap();
    std::fs::write(
        directory.path().join("unknown.json"),
        r#"{"vendor":"google","model":"qwen-max","backend":"antigravity"}"#,
    )
    .unwrap();
    let manifest_directory = directory.path().join("manifest-run");
    std::fs::create_dir(&manifest_directory).unwrap();
    std::fs::write(
        manifest_directory.join("manifest.json"),
        r#"{"vendors":["anthropic"],"write_vendors":["openai"]}"#,
    )
    .unwrap();

    for mode in ["configured", "unconfigured"] {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "review_guard::tests::external_sources_use_only_the_configured_directory",
            ])
            .env(CHILD, mode);
        if mode == "configured" {
            child.env(REVIEW_SOURCES_DIR_ENV, directory.path());
        } else {
            child.env_remove(REVIEW_SOURCES_DIR_ENV);
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{mode}: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

struct Harness {
    _workspace: tempfile::TempDir,
    service: std::sync::Arc<TeamSessionService>,
    session: std::sync::Arc<TeamSession>,
    repo: std::sync::Arc<FullMockTeamRepo>,
    conversations: std::sync::Arc<MockConversationRepo>,
    events: std::sync::Arc<RecordingBroadcaster>,
    team_id: String,
    lead: TeamAgentResponse,
    writer: TeamAgentResponse,
    same: TeamAgentResponse,
    independent: TeamAgentResponse,
    ordinary: TeamAgentResponse,
}

impl Harness {
    async fn start() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let (service, repo, _, conversations, events) =
            setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
        let mut request = single_agent_team_request("Review guard");
        request.workspace = Some(workspace.path().to_string_lossy().into_owned());
        for (name, model) in [
            ("Writer", "gpt-5"),
            ("Same", "gpt-5"),
            ("Independent", "gemini-2.5-pro"),
            ("Ordinary", "claude-sonnet-4-5"),
        ] {
            request.agents.push(TeamAgentInput {
                name: name.into(),
                role: "teammate".into(),
                backend: Some("acp".into()),
                model: model.into(),
                assistant_id: None,
                conversation_id: None,
            });
        }

        let team = service.create_team(USER, request).await.unwrap();
        let find = |name: &str| team.assistants.iter().find(|agent| agent.name == name).unwrap().clone();
        service.ensure_session(USER, &team.id).await.unwrap();
        let session = service.published_session(&team.id).unwrap();
        Self {
            _workspace: workspace,
            service,
            session,
            repo,
            conversations,
            events,
            team_id: team.id.clone(),
            lead: find("Lead"),
            writer: find("Writer"),
            same: find("Same"),
            independent: find("Independent"),
            ordinary: find("Ordinary"),
        }
    }

    async fn exchange(stream: &mut TcpStream, request: Value) -> Value {
        write_frame(stream, &serde_json::to_vec(&request).unwrap())
            .await
            .unwrap();
        serde_json::from_slice(&read_frame(stream).await.unwrap()).unwrap()
    }

    async fn connect(&self, caller: &TeamAgentResponse) -> TcpStream {
        let seats = self.session.seats();
        let seat = seats.rotate(&caller.slot_id, &caller.conversation_id, true).unwrap();
        let persisted = self.session.mcp_stdio_config(&caller.slot_id);
        let runtime = seats.runtime_mcp_config(&seat, &persisted, false).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", runtime.port)).await.unwrap();
        let response = Self::exchange(
            &mut stream,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"auth_token": runtime.token, "slot_id": caller.slot_id}
            }),
        )
        .await;
        assert!(response["result"]["serverInfo"]["name"].is_string());
        stream
    }

    async fn call_on(stream: &mut TcpStream, tool: &str, arguments: Value) -> Value {
        Self::exchange(
            stream,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}
            }),
        )
        .await["result"]
            .clone()
    }

    async fn call(&self, caller: &TeamAgentResponse, tool: &str, arguments: Value) -> Value {
        let mut stream = self.connect(caller).await;
        Self::call_on(&mut stream, tool, arguments).await
    }

    async fn create(&self, arguments: Value) -> String {
        let reply = self.call(&self.lead, "team_task_create", arguments).await;
        success(&reply)["task"]["task_id"].as_str().unwrap().to_owned()
    }

    async fn tasks(&self) -> Vec<TeamTask> {
        self.session.scheduler().list_tasks().await.unwrap()
    }

    async fn task(&self, id: &str) -> TeamTask {
        self.tasks().await.into_iter().find(|task| task.id == id).unwrap()
    }

    async fn switch(&self, target: &TeamAgentResponse, model: &str) {
        self.service
            .update_agent_model(USER, &self.team_id, &target.slot_id, model)
            .await
            .unwrap();
    }

    async fn complete_write(&self, writer: &TeamAgentResponse) -> String {
        let task_id = self.create(json!({"subject": "Implement"})).await;
        let mut stream = self.connect(writer).await;
        success(
            &Self::call_on(
                &mut stream,
                "team_task_update",
                json!({"task_id": task_id, "status": "in_progress", "owner": writer.slot_id}),
            )
            .await,
        );
        success(
            &Self::call_on(
                &mut stream,
                "team_task_update",
                json!({"task_id": task_id, "status": "completed"}),
            )
            .await,
        );
        task_id
    }

    fn turns(&self, agent: &TeamAgentResponse) -> usize {
        self.events
            .events_by_name(TEAM_CHILD_TURN_STARTED_EVENT)
            .iter()
            .filter(|event| event.data["slot_id"] == agent.slot_id.as_str())
            .count()
    }

    async fn wait_for_turns(&self, agent: &TeamAgentResponse, minimum: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.turns(agent) < minimum {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the expected agent turn must start");

        tokio::time::timeout(Duration::from_secs(10), async {
            while self
                .session
                .work_coordinator()
                .active_batch_id(&agent.slot_id)
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the test agent turn must settle");
    }

    fn messages_for(&self, agent: &TeamAgentResponse) -> usize {
        self.repo
            .messages_snapshot()
            .iter()
            .filter(|message| message.to_agent_id == agent.slot_id)
            .count()
    }

    fn saw_message(&self, agent: &TeamAgentResponse, content: &str) -> bool {
        self.repo
            .messages_snapshot()
            .iter()
            .any(|message| message.to_agent_id == agent.slot_id && message.content.contains(content))
    }
}

fn success(reply: &Value) -> Value {
    assert_ne!(reply["isError"], true, "{reply}");
    serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn rejection(reply: &Value, code: &str, text: &str) {
    assert_eq!(reply["isError"], true, "{reply}");
    let error = &reply["structuredContent"];
    assert_eq!(error["details"]["code"], code, "{reply}");
    assert!(error["message"].as_str().unwrap().contains(text), "{reply}");
}

fn metadata(task: &TeamTask) -> &Value {
    task.metadata.as_ref().unwrap()
}

#[tokio::test]
async fn confirmed_model_then_seed_then_roster() {
    let h = Harness::start().await;
    let agent = h.session.scheduler().get_agent(&h.same.slot_id).await.unwrap();
    for (confirmed, seed, expected) in [
        ("models/gemini-3-pro", "claude-sonnet", ModelVendor::Google),
        ("inherit", "claude-sonnet", ModelVendor::Anthropic),
        ("default", "auto", ModelVendor::OpenAi),
    ] {
        let mut extra = h.conversations.get_extra(&agent.conversation_id).unwrap();
        extra["confirmed_model_id"] = json!(confirmed);
        extra["current_model_id"] = json!(seed);
        h.conversations
            .update(
                USER,
                &agent.conversation_id,
                &ConversationRowUpdate {
                    extra: Some(extra.to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let resolved = resolve_agent_runtime_vendor(Some(&h.service), &agent).await.unwrap();
        assert_eq!(resolved.vendor, expected);
    }
}

#[tokio::test]
async fn create_checks_provenance_before_persistence_and_wake() {
    let h = Harness::start().await;
    let written = h.complete_write(&h.writer).await;
    assert_eq!(metadata(&h.task(&written).await)["write_vendors"], json!(["openai"]));
    assert_eq!(h.turns(&h.writer), 0);

    h.service
        .rename_agent(USER, &h.team_id, &h.same.slot_id, "Gemini-Pro-Reviewer")
        .await
        .unwrap();
    let before = h.tasks().await.len();
    let reply = h
        .call(
            &h.ordinary,
            "team_task_create",
            json!({"subject": "[review] implementation", "owner": h.same.slot_id, "review": {"of_tasks": [written]}}),
        )
        .await;
    rejection(&reply, REVIEW_SAME_VENDOR_ERROR_CODE, "openai");
    assert_eq!(h.tasks().await.len(), before);
    assert_eq!(h.turns(&h.same), 0);
    assert_eq!(h.messages_for(&h.same), 0);

    let review = h
        .create(
            json!({"subject": "[review] implementation", "owner": h.independent.slot_id,
                      "review": {"of_tasks": [written]}}),
        )
        .await;
    assert_eq!(metadata(&h.task(&review).await)["review_gate"], "passed");
    h.wait_for_turns(&h.independent, 1).await;

    let anthropic_work = h.complete_write(&h.ordinary).await;
    assert_eq!(
        metadata(&h.task(&anthropic_work).await)["write_vendors"],
        json!(["anthropic"])
    );
    h.create(json!({"subject": "Independent check", "owner": h.same.slot_id,
                    "review": {"of_tasks": [anthropic_work]}}))
        .await;
    h.wait_for_turns(&h.same, 1).await;

    let before = h.tasks().await.len();
    let absent_spec = h
        .call(
            &h.lead,
            "team_task_create",
            json!({"subject": "[review]", "owner": h.independent.slot_id}),
        )
        .await;
    rejection(&absent_spec, REVIEW_SOURCE_MISSING_ERROR_CODE, "review.of_tasks");
    assert_eq!(h.tasks().await.len(), before);

    let unwritten = h.create(json!({"subject": "Unwritten implementation"})).await;
    let reply = h
        .call(
            &h.lead,
            "team_task_create",
            json!({"subject": "[review] mixed sources", "owner": h.independent.slot_id,
                   "review": {"of_tasks": [written, unwritten]}}),
        )
        .await;
    rejection(&reply, REVIEW_SOURCE_MISSING_ERROR_CODE, "write_vendors");
    assert_eq!(reply["structuredContent"]["details"]["task_id"], unwritten);

    let ordinary = h
        .create(json!({"subject": "Review deployment checklist", "owner": h.same.slot_id}))
        .await;
    assert!(h.task(&ordinary).await.metadata.is_none());
}

#[tokio::test]
async fn unblock_rejects_clears_owner_and_allows_independent_reassignment() {
    let h = Harness::start().await;
    let write = h.create(json!({"subject": "Implement before review"})).await;
    success(
        &h.call(
            &h.writer,
            "team_task_update",
            json!({"task_id": write, "owner": h.writer.slot_id, "status": "in_progress"}),
        )
        .await,
    );
    let review = h
        .create(
            json!({"subject": "[review] dependent", "owner": h.same.slot_id, "blocked_by": [write],
                      "review": {"of_tasks": [write]}}),
        )
        .await;
    assert_eq!(metadata(&h.task(&review).await)["review_gate"], "pending");
    assert_eq!(h.messages_for(&h.same), 0);

    success(
        &h.call(
            &h.writer,
            "team_task_update",
            json!({"task_id": write, "status": "completed"}),
        )
        .await,
    );
    let rejected = h.task(&review).await;
    assert_eq!(rejected.owner, None);
    assert_eq!(metadata(&rejected)["review_gate"], "rejected");
    assert_eq!(metadata(&rejected)["rejected_owner"], h.same.slot_id);
    assert!(h.saw_message(&h.lead, &review));
    assert_eq!(h.turns(&h.same), 0);
    assert_eq!(h.messages_for(&h.same), 0);

    let claimed = h
        .call(
            &h.same,
            "team_task_update",
            json!({"task_id": review, "status": "in_progress"}),
        )
        .await;
    rejection(&claimed, REVIEW_SAME_VENDOR_ERROR_CODE, "openai");
    assert_eq!(h.task(&review).await, rejected);

    success(
        &h.call(
            &h.lead,
            "team_task_update",
            json!({"task_id": review, "owner": h.independent.slot_id}),
        )
        .await,
    );
    h.wait_for_turns(&h.independent, 1).await;
    let passed = h.task(&review).await;
    assert_eq!(metadata(&passed)["review_gate"], "passed");
    assert!(metadata(&passed).get("review_gate_reason").is_none());
    assert!(metadata(&passed).get("rejected_owner").is_none());

    let reassigned = h
        .call(
            &h.lead,
            "team_task_update",
            json!({"task_id": review, "owner": h.same.slot_id}),
        )
        .await;
    rejection(&reassigned, REVIEW_SAME_VENDOR_ERROR_CODE, "openai");
    assert_eq!(h.task(&review).await, passed);
}

#[tokio::test]
async fn model_switch_blocks_direct_broadcast_and_interrupt_but_keeps_user_delivery() {
    let h = Harness::start().await;
    let write = h.complete_write(&h.writer).await;
    h.create(json!({"subject": "[review] live", "owner": h.independent.slot_id, "review": {"of_tasks": [write]}}))
        .await;
    h.wait_for_turns(&h.independent, 1).await;
    h.switch(&h.independent, "gpt-5").await;
    let turns = h.turns(&h.independent);
    let messages = h.messages_for(&h.independent);

    for (tool, arguments) in [
        (
            "team_send_message",
            json!({"to": h.independent.slot_id, "message": "continue review"}),
        ),
        (
            "team_send_message",
            json!({"to": "*", "message": "[fix] atomic broadcast probe"}),
        ),
        (
            "team_interrupt_agent",
            json!({"slot_id": h.independent.slot_id, "message": "interrupt review"}),
        ),
    ] {
        let reply = h.call(&h.lead, tool, arguments).await;
        rejection(&reply, REVIEW_SAME_VENDOR_ERROR_CODE, "openai");
        assert_eq!(h.turns(&h.independent), turns);
        assert_eq!(h.messages_for(&h.independent), messages);
        assert!(!h.saw_message(&h.same, "atomic broadcast probe"));
        assert!(!h.saw_message(&h.ordinary, "atomic broadcast probe"));
        assert!(!h.saw_message(&h.writer, "atomic broadcast probe"));
    }

    h.session
        .send_message_to_agent(&h.independent.slot_id, "Owner direct probe", None)
        .await
        .unwrap();
    h.wait_for_turns(&h.independent, turns + 1).await;
    assert!(h.saw_message(&h.independent, "Owner direct probe"));

    h.switch(&h.independent, "gemini-2.5-pro").await;
    success(
        &h.call(
            &h.lead,
            "team_send_message",
            json!({"to": h.independent.slot_id, "message": "Independent follow-up"}),
        )
        .await,
    );
    h.wait_for_turns(&h.independent, turns + 2).await;
}

#[tokio::test]
async fn subsequent_batch_and_fix_append_the_current_writer_vendor() {
    let h = Harness::start().await;
    let write = h.create(json!({"subject": "Writer model changes"})).await;
    success(
        &h.call(
            &h.writer,
            "team_task_update",
            json!({"task_id": write, "owner": h.writer.slot_id, "status": "in_progress"}),
        )
        .await,
    );
    h.switch(&h.writer, "gemini-2.5-pro").await;
    h.session
        .send_message_to_agent(&h.writer.slot_id, "Continue implementation", None)
        .await
        .unwrap();
    h.wait_for_turns(&h.writer, 1).await;
    assert_eq!(
        metadata(&h.task(&write).await)["write_vendors"],
        json!(["openai", "google"])
    );

    success(
        &h.call(
            &h.writer,
            "team_task_update",
            json!({"task_id": write, "status": "completed"}),
        )
        .await,
    );
    h.switch(&h.writer, "claude-sonnet-4-5").await;
    success(
        &h.call(
            &h.lead,
            "team_send_message",
            json!({"to": h.writer.slot_id, "message": "[fix] patch the module"}),
        )
        .await,
    );
    h.wait_for_turns(&h.writer, 2).await;
    assert_eq!(
        metadata(&h.task(&write).await)["write_vendors"],
        json!(["openai", "google", "anthropic"])
    );

    for (reviewer, vendor) in [
        (&h.same, "openai"),
        (&h.independent, "google"),
        (&h.ordinary, "anthropic"),
    ] {
        let reply = h
            .call(
                &h.lead,
                "team_task_create",
                json!({"subject": "[review] mixed", "owner": reviewer.slot_id, "review": {"of_tasks": [write]}}),
            )
            .await;
        rejection(&reply, REVIEW_SAME_VENDOR_ERROR_CODE, vendor);
    }
}

#[tokio::test]
async fn completed_review_fix_is_checked_against_new_writer_vendor() {
    let h = Harness::start().await;
    let writer = h.complete_write(&h.writer).await;
    let review = h
        .create(json!({"subject": "[review] follow-up", "owner": h.independent.slot_id,
                      "review": {"of_tasks": [writer]}}))
        .await;
    h.wait_for_turns(&h.independent, 1).await;
    success(
        &h.call(
            &h.independent,
            "team_task_update",
            json!({"task_id": review, "status": "completed"}),
        )
        .await,
    );

    h.switch(&h.writer, "gemini-2.5-pro").await;
    let writer_turns = h.turns(&h.writer);
    success(
        &h.call(
            &h.lead,
            "team_send_message",
            json!({"to": h.writer.slot_id, "message": "[fix] add patch"}),
        )
        .await,
    );
    h.wait_for_turns(&h.writer, writer_turns + 1).await;
    let reviewer_turns = h.turns(&h.independent);
    let reply = h
        .call(
            &h.lead,
            "team_send_message",
            json!({"to": h.independent.slot_id, "message": "[fix] review the patch"}),
        )
        .await;
    rejection(&reply, REVIEW_SAME_VENDOR_ERROR_CODE, "google");
    assert_eq!(h.turns(&h.independent), reviewer_turns);
    assert!(!h.saw_message(&h.independent, "[fix] review the patch"));
}

#[tokio::test]
async fn deferred_review_rechecks_online_and_offline() {
    for online in [true, false] {
        let h = Harness::start().await;
        let source = h.create(json!({"subject": "Deferred implementation"})).await;
        success(
            &h.call(
                &h.writer,
                "team_task_update",
                json!({"task_id": source, "owner": h.writer.slot_id, "status": "in_progress"}),
            )
            .await,
        );
        h.service
            .lock_agent_after_module_completion(
                USER,
                &h.team_id,
                &h.independent.slot_id,
                "other-module",
                "Other module",
            )
            .await
            .unwrap();
        let review = h
            .create(json!({"subject": "[review] deferred", "owner": h.independent.slot_id,
                          "blocked_by": [source], "review": {"of_tasks": [source]}}))
            .await;
        success(
            &h.call(
                &h.writer,
                "team_task_update",
                json!({"task_id": source, "status": "completed"}),
            )
            .await,
        );
        let agent = h.session.scheduler().get_agent(&h.independent.slot_id).await.unwrap();
        assert_eq!(
            agent.context_governance.deferred_wake_task_ids.as_slice(),
            std::slice::from_ref(&review)
        );
        assert_eq!(h.messages_for(&h.independent), 0);
        h.switch(&h.independent, "gpt-5").await;
        if !online {
            h.service.stop_session(USER, &h.team_id).await.unwrap();
        }
        let unlocked = h
            .service
            .unlock_agent_after_task_reopen(USER, &h.team_id, &h.independent.slot_id)
            .await
            .unwrap();
        assert!(unlocked.context_governance.deferred_wake_task_ids.contains(&review));
        let current = h
            .service
            .load_owned_team_for_review_test(USER, &h.team_id)
            .await
            .unwrap();
        let agent = current
            .agents
            .iter()
            .find(|agent| agent.slot_id == h.independent.slot_id)
            .unwrap();
        assert!(agent.context_governance.deferred_wake_task_ids.is_empty());
        let task = h.task(&review).await;
        assert_eq!(task.owner, None);
        assert_eq!(metadata(&task)["review_gate"], "rejected");
        assert_eq!(metadata(&task)["rejected_owner"], h.independent.slot_id);
        assert!(h.saw_message(&h.lead, "已清空 owner"));
        assert_eq!(h.messages_for(&h.independent), 0);
        assert_eq!(h.turns(&h.independent), 0);
    }
}
