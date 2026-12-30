//! E2E coverage for the agent-facing `aioncore team` CLI fallback.

use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

fn team_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aioncore"));
    command.arg("team");
    command
}

#[tokio::test]
async fn team_capabilities_prints_contract_without_runtime_env() {
    let output = team_command()
        .arg("capabilities")
        .env_remove("AIONUI_BASE_URL")
        .env_remove("AIONUI_CONVERSATION_ID")
        .env_remove("AIONUI_USER_ID")
        .env_remove("AIONUI_RUNTIME_TOKEN")
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "team capabilities failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stdout["success"], true);
    assert_eq!(stdout["data"]["contract"], "agent-facing-team-cli");
    let tools = stdout["data"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 14);
    let spawn = tools.iter().find(|tool| tool["name"] == "team_spawn_agent").unwrap();
    assert_eq!(spawn["lead_only"], true);
    assert!(spawn["stdin_json_schema"]["properties"]["assistant_id"].is_object());
    for name in ["team_clear_agent_context", "team_retry_agent_handoff"] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert_eq!(tool["lead_only"], false);
        assert_eq!(tool["permission"], "lead_or_deputy");
        let schema = &tool["stdin_json_schema"];
        assert_eq!(schema["required"], serde_json::json!(["slot_id"]));
        assert_eq!(schema["additionalProperties"], false);
        for field in ["handoff_path", "idempotency_key"] {
            assert_eq!(schema["properties"][field]["type"], "string");
        }
    }
}

#[tokio::test]
async fn team_help_prints_markdown_without_runtime_env() {
    let output = team_command()
        .arg("help")
        .env_remove("AIONUI_BASE_URL")
        .env_remove("AIONUI_CONVERSATION_ID")
        .env_remove("AIONUI_USER_ID")
        .env_remove("AIONUI_RUNTIME_TOKEN")
        .output()
        .await
        .unwrap();

    assert!(output.status.success());
    let stdout: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stdout["success"], true);
    assert_eq!(stdout["data"]["format"], "markdown");
    assert!(stdout["data"]["text"].as_str().unwrap().contains("team send-message"));
}

#[tokio::test]
async fn tool_command_rejects_forged_identity_fields_before_http_call() {
    let mut child = team_command()
        .args(["send-message"])
        .env("AIONUI_BASE_URL", "http://127.0.0.1:9")
        .env("AIONUI_CONVERSATION_ID", "conv-1")
        .env("AIONUI_USER_ID", "user-1")
        .env("AIONUI_RUNTIME_TOKEN", "token-1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"to":"worker-1","message":"hi","team_id":"team-1","slot_id":"lead-1","role":"lead"}"#)
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("TEAM_CLI_SCHEMA_VALIDATION_FAILED"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stdout["success"], false);
    assert_eq!(stdout["error"]["code"], "schema_validation_failed");
    assert!(stdout["error"]["details"]["expected_schema"].is_object());
}

#[tokio::test]
async fn team_context_requires_runtime_env_and_prints_json_error() {
    let output = team_command()
        .arg("context")
        .env_remove("AIONUI_BASE_URL")
        .env_remove("AIONUI_CONVERSATION_ID")
        .env_remove("AIONUI_USER_ID")
        .env_remove("AIONUI_RUNTIME_TOKEN")
        .output()
        .await
        .unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("TEAM_CLI_ENV_MISSING"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stdout["success"], false);
    assert_eq!(stdout["error"]["code"], "runtime_context_missing");
    assert_eq!(stdout["meta"]["command"], "team context");
}

#[tokio::test]
async fn unknown_team_command_returns_json_error_envelope() {
    let output = team_command().arg("does-not-exist").output().await.unwrap();

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("TEAM_CLI_UNKNOWN_COMMAND"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(stdout["success"], false);
    assert_eq!(stdout["error"]["code"], "unknown_tool");
    assert_eq!(stdout["meta"]["command"], "team does-not-exist");
}

#[tokio::test]
async fn members_bounds_a_pipe_left_open_before_http() {
    assert_open_pipe_times_out("members").await;
}

#[tokio::test]
async fn list_assistants_bounds_a_pipe_left_open_before_http() {
    assert_open_pipe_times_out("list-assistants").await;
}

async fn assert_open_pipe_times_out(command: &str) {
    let mut child = team_command()
        .arg(command)
        .env("AIONUI_BASE_URL", "http://127.0.0.1:9")
        .env("AIONUI_CONVERSATION_ID", "conv-1")
        .env("AIONUI_USER_ID", "user-1")
        .env("AIONUI_RUNTIME_TOKEN", "token-1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let _open_pipe = child.stdin.take().unwrap();
    let output = tokio::time::timeout(std::time::Duration::from_secs(12), child.wait_with_output())
        .await
        .expect("team command hung before reaching HTTP")
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("TEAM_CLI_STDIN_READ_FAILED") && stderr.contains("timed out"),
        "{stderr}"
    );
}
