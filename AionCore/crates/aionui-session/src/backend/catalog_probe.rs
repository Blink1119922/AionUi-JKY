//! Short-lived discovery probes. No thread, conversation or user input.
use crate::capability::ModelInfo;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncWrite, AsyncWriteExt, Lines};

async fn send(out: &mut (impl AsyncWrite + Unpin), frame: Value) -> Option<()> {
    out.write_all(format!("{frame}\n").as_bytes()).await.ok()?;
    out.flush().await.ok()
}

async fn reply(lines: &mut Lines<impl AsyncBufRead + Unpin>, id: u64) -> Option<Value> {
    loop {
        let mut frame: Value = serde_json::from_str(&lines.next_line().await.ok()??).ok()?;
        if frame["id"] == id {
            return (frame["error"].is_null() && frame["result"].is_object()).then(|| frame["result"].take());
        }
    }
}

async fn codex(
    lines: &mut Lines<impl AsyncBufRead + Unpin>,
    out: &mut (impl AsyncWrite + Unpin),
) -> Option<Vec<ModelInfo>> {
    send(out, super::codex_conn::catalog_initialize()).await?;
    reply(lines, 1).await?;
    send(out, json!({"jsonrpc":"2.0","method":"initialized"})).await?;
    send(
        out,
        json!({"jsonrpc":"2.0","id":2,"method":"account/read","params":{"refreshToken":false}}),
    )
    .await?;
    reply(lines, 2).await?["account"].as_object()?;
    let mut models = Vec::new();
    let mut params = json!({"includeHidden":false});
    let mut cursors = std::collections::HashSet::new();
    for id in 3.. {
        send(
            out,
            json!({"jsonrpc":"2.0","id":id,"method":"model/list","params":params}),
        )
        .await?;
        let page = reply(lines, id).await?;
        let rows = page.get("data").or_else(|| page.get("models"))?.as_array()?;
        let parsed = super::codex_conn::catalog_models(&page);
        if parsed.len() != rows.len() || parsed.is_empty() {
            return None;
        }
        models.extend(parsed);
        if page["nextCursor"].is_null() {
            return Some(models);
        }
        let cursor = page["nextCursor"].as_str()?;
        if cursor.is_empty() || !cursors.insert(cursor.to_owned()) {
            return None;
        }
        params["cursor"] = json!(cursor);
    }
    None
}

async fn claude(
    lines: &mut Lines<impl AsyncBufRead + Unpin>,
    out: &mut (impl AsyncWrite + Unpin),
) -> Option<Vec<ModelInfo>> {
    send(
        out,
        json!({"type":"control_request","request_id":"catalog","request":{"subtype":"initialize"}}),
    )
    .await?;
    loop {
        let frame: Value = serde_json::from_str(&lines.next_line().await.ok()??).ok()?;
        let response = &frame["response"];
        if frame["type"] != "control_response" || response["request_id"] != "catalog" {
            continue;
        }
        if response["subtype"] != "success" {
            return None;
        }
        let inner = &response["response"];
        let account = &inner["account"];
        if !["apiKeySource", "email", "tokenSource", "subscriptionType"]
            .iter()
            .any(|key| {
                account[*key]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty() && s != "none")
            })
        {
            return None;
        }
        let rows = inner["models"].as_array()?;
        let models = super::claude_conn::catalog_models(Some(rows));
        return (models.len() == rows.len()).then_some(models);
    }
}

/// Probe only the built-in direct CLIs, without opening a session.
pub async fn probe_cli_models(
    spawner: &std::sync::Arc<dyn aionui_process::Spawner>,
    backend: &str,
    program: &std::path::Path,
    env: &[aionui_common::EnvVar],
) -> Option<Vec<ModelInfo>> {
    let models = if backend == "antigravity" {
        super::antigravity::models::probe_models(spawner, program, "aionui-session", env).await
    } else {
        let args: &[&str] = match backend {
            "codex" => &["app-server"],
            "claude" => &[
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
            ],
            _ => return None,
        };
        let spec = aionui_common::CommandSpec {
            command: program.to_owned(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: env.to_vec(),
            cwd: None,
        };
        let proc = spawner.spawn(spec, &[], "aionui-session").await.ok()?;
        discover(&crate::adapter::ManagedProcessIo::new(proc), backend).await?
    };
    let mut seen = std::collections::HashSet::new();
    if models.is_empty() || models.iter().any(|m| m.id.trim().is_empty() || !seen.insert(&m.id)) {
        return None;
    }
    Some(models)
}

async fn discover(proc: &dyn crate::adapter::AgentIo, backend: &str) -> Option<Vec<ModelInfo>> {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let read = async {
        let (mut output, input) = proc.take_stdio().await?;
        let mut lines = BufReader::new(input).lines();
        if backend == "codex" {
            codex(&mut lines, &mut output).await
        } else {
            claude(&mut lines, &mut output).await
        }
    };
    let result = tokio::time::timeout(Duration::from_secs(30), read).await;
    proc.terminate().await;
    result.ok()?
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn codex_rejects_signed_out_empty_truncated_and_malformed_pages() {
        let prefix = "{\"id\":1,\"result\":{}}\n";
        for rest in [
            r#"{"id":2,"result":{"account":null}}
{"id":3,"result":{"data":[{"id":"public"}]}}"#,
            r#"{"id":2,"result":{"account":{}}}
{"id":3,"result":{"data":[]}}"#,
            r#"{"id":2,"result":{"account":{}}}
{"id":3,"result":{"data":[{"id":"partial"}],"nextCursor":"missing"}}"#,
            r#"{"id":2,"result":{"account":{}}}
{"id":3,"result":{"data":[{"id":"ok"},{}]}}"#,
        ] {
            let input = format!("{prefix}{rest}\n");
            assert!(
                super::codex(&mut BufReader::new(input.as_bytes()).lines(), &mut Vec::new())
                    .await
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn claude_only_sends_initialize_and_requires_login() {
        for (account, ok) in [
            (serde_json::json!({"email":"fake@example.invalid"}), true),
            (serde_json::json!({}), false),
            (serde_json::json!({"apiKeySource":"none"}), false),
        ] {
            let frame = serde_json::json!({"type":"control_response","response":{"subtype":"success","request_id":"catalog","response":{"account":account,"models":[{"value":"opus"}]}}});
            let input = format!("{frame}\n");
            let mut sent = Vec::new();
            let result = super::claude(&mut BufReader::new(input.as_bytes()).lines(), &mut sent).await;
            assert_eq!(result.is_some(), ok);
            let request: Value = serde_json::from_slice(&sent).unwrap();
            assert_eq!(request["request"]["subtype"], "initialize");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_probe_terminates_at_deadline() {
        let io = crate::testing::CountingTerminateIo::stalled();
        let start = tokio::time::Instant::now();
        assert!(super::discover(&io, "codex").await.is_none());
        assert!(start.elapsed() >= std::time::Duration::from_secs(30));
        assert_eq!(io.terminate_counter().load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn codex_catalog_without_thread_or_turn() {
        let input = br#"{"id":1,"result":{"userAgent":"codex"}}
{"id":2,"result":{"account":{"type":"chatgpt"}}}
{"id":3,"result":{"data":[{"id":"a"}],"nextCursor":"more"}}
{"id":4,"result":{"data":[{"id":"b"}],"nextCursor":null}}
"#;
        let mut output = Vec::new();
        let models = super::codex(&mut BufReader::new(&input[..]).lines(), &mut output)
            .await
            .unwrap();
        assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        let frames: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            frames.iter().map(|f| f["method"].as_str().unwrap()).collect::<Vec<_>>(),
            ["initialize", "initialized", "account/read", "model/list", "model/list"]
        );
        assert_eq!(frames[4]["params"]["cursor"], "more");
    }
}
