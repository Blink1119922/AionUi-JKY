use super::*;
use aionui_db::ITeamRepository;
use aionui_team::{TaskBoard, TaskStatus, TaskUpdate};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn create_review_checks_sources_before_notifying() {
    exercise_assignment("team_task_create").await;
}

#[tokio::test]
async fn update_review_checks_sources_before_notifying() {
    exercise_assignment("team_task_update").await;
}

async fn completed_source(board: &TaskBoard, team_id: &str, vendor: &str) -> String {
    let source = board
        .create_task_with_metadata(
            team_id,
            "Implementation",
            None,
            None,
            &[],
            Some(json!({"write_vendors": [vendor]})),
        )
        .await
        .unwrap();
    let update = TaskUpdate {
        status: Some(TaskStatus::Completed),
        ..Default::default()
    };
    board.update_task(team_id, &source.id, &update).await.unwrap();
    source.id
}

async fn read_response(output: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>, id: u64) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(5), output.next_line())
        .await
        .expect("timed out waiting for stdio response")
        .unwrap()
        .expect("unexpected stdio EOF");
    let response: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(response["id"], id);
    response
}

async fn exercise_assignment(tool: &str) {
    // Only the model workers are inert. The live session owns the TCP server,
    // review guard, scheduler and mailbox used by the real stdio subprocess.
    let (mut app, services) = build_app_with_mock_agents().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;
    mark_claude_backend_team_mcp_stdio_capable(&services).await;
    let team = create_team(&mut app, &services, &token, &csrf).await;
    let team_id = team["id"].as_str().unwrap();
    let lead = team["assistants"][0]["conversation_id"].as_str().unwrap();
    let reviewer = team["assistants"][1]["slot_id"].as_str().unwrap();
    let req = json_with_token(
        "POST",
        &format!("/api/teams/{team_id}/session"),
        json!({}),
        &token,
        &csrf,
    );
    assert_eq!(app.clone().oneshot(req).await.unwrap().status(), StatusCode::OK);

    let user = services.conversation_repo.owner_user_id(lead).await.unwrap().unwrap();
    let repo = Arc::new(aionui_db::SqliteTeamRepository::new(services.database.pool().clone()));
    let board = TaskBoard::new_for_user(repo.clone(), &user);
    let same = completed_source(&board, team_id, "anthropic").await;
    let cross = completed_source(&board, team_id, "openai").await;
    let subject = "[review] Check implementation";
    let mut args = if tool == "team_task_update" {
        let pending = board.create_task(team_id, subject, None, None, &[]).await.unwrap();
        json!({"task_id": pending.id, "owner": reviewer})
    } else {
        json!({"subject": subject, "owner": reviewer})
    };
    let before = board.list_tasks(team_id).await.unwrap();

    let extra = conversation_extra(&services, lead).await;
    let config: TeamMcpStdioConfig = serde_json::from_value(extra["team_mcp_stdio_config"].clone()).unwrap();
    let seats = services.runtime_token_service.team_seats();
    let seat = seats.current(&user, lead).unwrap();
    let ticket = seats.runtime_mcp_config(&seat, &config, true).unwrap();
    let mut cmd = aionui_runtime::Builder::clean_cli(env!("CARGO_BIN_EXE_aioncore"));
    cmd.arg("mcp-team-stdio")
        .env(TeamMcpStdioConfig::ENV_PORT, config.port.to_string())
        .env(TeamMcpStdioConfig::ENV_SLOT_ID, &config.slot_id)
        .env(TeamMcpStdioConfig::ENV_CLAIM_TICKET, &ticket.token)
        .env_remove(TeamMcpStdioConfig::ENV_TOKEN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let init = json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{
        "protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"review","version":"1"}
    }});
    input.write_all(format!("{init}\n").as_bytes()).await.unwrap();
    let response = read_response(&mut output, 1).await;
    assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
    let ready = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    input.write_all(format!("{ready}\n").as_bytes()).await.unwrap();

    for (id, source, error) in [
        (2, None, Some("TEAM_REVIEW_SOURCE_MISSING")),
        (3, Some(&same), Some("TEAM_REVIEW_SAME_VENDOR_FORBIDDEN")),
        (4, Some(&cross), None),
    ] {
        if let Some(source) = source {
            args["review"] = json!({"of_tasks":[source]});
        }
        let request = json!({"jsonrpc":"2.0","method":"tools/call","id":id,"params":{"name":tool,"arguments":args}});
        input.write_all(format!("{request}\n").as_bytes()).await.unwrap();
        let response = read_response(&mut output, id).await;
        let tasks = board.list_tasks(team_id).await.unwrap();
        let messages = repo.list_messages_by_team(team_id, 100).await.unwrap();
        let notices: Vec<_> = messages.iter().filter(|m| m.to_agent_id == reviewer).collect();
        if let Some(code) = error {
            assert_eq!(response["result"]["isError"], true, "{response}");
            assert_eq!(
                response["result"]["structuredContent"]["domainCode"], code,
                "{response}"
            );
            assert_eq!(tasks, before);
            assert!(notices.is_empty(), "rejected {tool} notified reviewer");
            continue;
        }

        assert_eq!(response["result"]["isError"], false, "{response}");
        let result: Value = serde_json::from_str(mcp_text(&response)).unwrap();
        assert_eq!(result["status"], "ok");
        let task_id = result["task"]["task_id"].as_str().unwrap();
        if tool == "team_task_update" {
            assert_eq!(args["task_id"], task_id);
        }
        let task = tasks.iter().find(|task| task.id == task_id).unwrap();
        assert_eq!(task.owner.as_deref(), Some(reviewer));
        let metadata = task.metadata.as_ref().unwrap();
        assert_eq!(metadata["review"]["of_tasks"], json!([cross]));
        assert_eq!(metadata["review_gate"], "passed");
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].from_agent_id, config.slot_id);
        assert!(notices[0].content.contains(task_id));
    }
    drop(input);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}
