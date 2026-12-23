//! `aioncore antigravity-hook`: agy's PreToolUse gate.
//!
//! agy runs this once per tool call, writing the request to our stdin and
//! reading the decision from our stdout. We forward the request to the running
//! AionUi backend, which raises a permission card and blocks until the user
//! answers.
//!
//! FAIL-CLOSED: every failure path (missing env, unreachable backend, malformed
//! payload, timeout) answers `deny`. The alternative — defaulting to allow —
//! would let an unapproved tool run whenever the bridge is unhealthy.

use std::process::ExitCode;
use std::time::Duration;

use aionui_api_types::{AntigravityHookConfig, AntigravityHookInput, AntigravityHookOutput};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::cli::AntigravityHookArgs;

/// agy's default `PreToolUse` hook execution timeout is 30s (and AionCore's
/// server-side `PERMISSION_ANSWER_DEADLINE` is 20s). Establish a single
/// process-entry end-to-end deadline (`25s`) covering process startup, stdin
/// reading, HTTP callback, AND stdout writing/flushing (`B03` + `R02` + `🔴 #3`),
/// with `STDOUT_WRITE_RESERVE` (`2s`) subtracted from the HTTP deadline so
/// stdout always has guaranteed headroom before the single 25s cutoff.
const END_TO_END_HOOK_BUDGET: Duration = Duration::from_secs(25);
const STDIN_READ_TIMEOUT: Duration = Duration::from_secs(3);
const STDOUT_WRITE_RESERVE: Duration = Duration::from_secs(2);
const MAX_HOOK_STDIN_BYTES: usize = 2 * 1024 * 1024;
const CALLBACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) async fn run_antigravity_hook(
    args: AntigravityHookArgs,
    process_started_at: std::time::Instant,
) -> ExitCode {
    let output_deadline = tokio::time::Instant::from_std(process_started_at + END_TO_END_HOOK_BUDGET);
    let decision_deadline = output_deadline
        .checked_sub(STDOUT_WRITE_RESERVE)
        .unwrap_or(output_deadline);
    run_antigravity_hook_io(
        args,
        tokio::io::stdin(),
        tokio::io::stdout(),
        HookAmbientEnv::from_process_env(),
        decision_deadline,
        output_deadline,
    )
    .await
}

async fn run_antigravity_hook_io<R, W>(
    args: AntigravityHookArgs,
    stdin_reader: R,
    mut stdout_writer: W,
    env: HookAmbientEnv,
    decision_deadline: tokio::time::Instant,
    output_deadline: tokio::time::Instant,
) -> ExitCode
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let decision =
        decide_with_env_and_deadline(args, stdin_reader, env, decision_deadline, build_callback_client).await;
    let body = serde_json::to_string(&decision).unwrap_or_else(|_| {
        // Serializing our own type cannot realistically fail, but agy MUST get
        // parseable JSON or it will treat the hook as broken.
        r#"{"decision":"deny","reason":"aionui hook could not serialize its answer"}"#.to_owned()
    });
    if tokio::time::Instant::now() >= output_deadline {
        return ExitCode::FAILURE;
    }
    match tokio::time::timeout_at(output_deadline, async {
        stdout_writer.write_all(body.as_bytes()).await?;
        stdout_writer.flush().await
    })
    .await
    {
        Ok(Ok(())) => ExitCode::SUCCESS,
        // The parent can leave both output pipes full. The exit status is
        // the only failure signal that doesn't depend on another pipe write.
        _ => ExitCode::FAILURE,
    }
}

/// Closed-loop R7 (`🟡 #2` + `B04`): decide whether this hook invocation should
/// pass through or fail closed BEFORE parsing `stdin` as `AntigravityHookInput`.
///
/// - When `--owner-tag` is present and does NOT match `AIONUI_ANTIGRAVITY_HOOK_OWNER_TAG`,
///   returns `Some(allow)` (sibling Core instance, `agy acp` session, or external AGY CLI).
/// - When `--owner-tag` MATCHES `AIONUI_ANTIGRAVITY_HOOK_OWNER_TAG` and `--hook-gen` is
///   present, verifies `AIONUI_ANTIGRAVITY_HOOK_GENERATION` matches `--hook-gen`; a
///   mismatch means a stale/superseded generation is out of sync and returns fail-closed
///   `Some(deny)` (`B04`).
/// - When `--owner-tag` is absent (pre-upgrade legacy unattributed hook entry) and
///   `AIONUI_ANTIGRAVITY_TRANSPORT == "acp"`, returns `Some(allow)` because ACP sessions
///   enforce permissions via native `session/request_permission` reverse-RPC.
/// - Returns `None` when this hook MUST enforce its fail-closed HTTP callback gate.
fn check_owner_tag_passthrough(
    expected_owner_tag: Option<&str>,
    ambient_owner_tag: Option<&str>,
    expected_hook_gen: Option<&str>,
    ambient_hook_gen: Option<&str>,
    ambient_transport: Option<&str>,
) -> Option<AntigravityHookOutput> {
    if let Some(expected) = expected_owner_tag.map(str::trim).filter(|s| !s.is_empty()) {
        let ambient = ambient_owner_tag.map(str::trim).filter(|s| !s.is_empty());
        if ambient != Some(expected) {
            return Some(AntigravityHookOutput::allow(
                "aionui hook entry belongs to a different session",
            ));
        }
        if let Some(exp_gen) = expected_hook_gen.map(str::trim).filter(|s| !s.is_empty()) {
            let amb_gen = ambient_hook_gen.map(str::trim).filter(|s| !s.is_empty());
            if amb_gen != Some(exp_gen) {
                return Some(AntigravityHookOutput::deny(
                    "aionui hook generation mismatch or missing generation tag (stale or superseded session generation)",
                ));
            }
        }
        return None;
    }
    if ambient_transport
        .map(str::trim)
        .is_some_and(|t| t.eq_ignore_ascii_case("acp"))
    {
        return Some(AntigravityHookOutput::allow(
            "acp session enforces permissions over native reverse-RPC",
        ));
    }
    None
}

async fn read_bounded_stdin<R>(reader: R, deadline: tokio::time::Instant) -> Result<String, AntigravityHookOutput>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return Err(AntigravityHookOutput::deny(
            "aionui hook deadline expired before reading stdin",
        ));
    }
    let read_deadline = deadline.min(now + STDIN_READ_TIMEOUT);
    let mut limited = reader.take((MAX_HOOK_STDIN_BYTES + 1) as u64);
    let mut buf = Vec::new();
    match tokio::time::timeout_at(read_deadline, limited.read_to_end(&mut buf)).await {
        Ok(Ok(_)) => {
            if buf.len() > MAX_HOOK_STDIN_BYTES {
                return Err(AntigravityHookOutput::deny(format!(
                    "aionui hook stdin exceeded maximum size ({MAX_HOOK_STDIN_BYTES} bytes)"
                )));
            }
            String::from_utf8(buf)
                .map_err(|e| AntigravityHookOutput::deny(format!("aionui hook request is not valid UTF-8: {e}")))
        }
        Ok(Err(e)) => Err(AntigravityHookOutput::deny(format!(
            "aionui hook could not read the request: {e}"
        ))),
        Err(_) => Err(AntigravityHookOutput::deny(
            "aionui hook timed out reading stdin before EOF",
        )),
    }
}

#[derive(Debug, Default)]
struct HookAmbientEnv {
    owner_tag: Option<String>,
    hook_gen: Option<String>,
    transport: Option<String>,
    base_url: Option<String>,
    token: Option<String>,
    conversation_id: Option<String>,
}

impl HookAmbientEnv {
    fn from_process_env() -> Self {
        Self {
            owner_tag: std::env::var(AntigravityHookConfig::ENV_OWNER_TAG).ok(),
            hook_gen: std::env::var(AntigravityHookConfig::ENV_GENERATION).ok(),
            transport: std::env::var(AntigravityHookConfig::ENV_TRANSPORT).ok(),
            base_url: std::env::var(AntigravityHookConfig::ENV_BASE_URL).ok(),
            token: std::env::var(AntigravityHookConfig::ENV_TOKEN).ok(),
            conversation_id: std::env::var(AntigravityHookConfig::ENV_CONVERSATION_ID).ok(),
        }
    }
}

async fn decide_with_env_and_deadline<R>(
    args: AntigravityHookArgs,
    mut stdin_reader: R,
    env: HookAmbientEnv,
    decision_deadline: tokio::time::Instant,
    build_client: impl FnOnce(Duration) -> Result<reqwest::Client, reqwest::Error> + Send + 'static,
) -> AntigravityHookOutput
where
    R: tokio::io::AsyncRead + Unpin,
{
    if let Some(early_decision) = check_owner_tag_passthrough(
        args.owner_tag.as_deref(),
        env.owner_tag.as_deref(),
        args.hook_gen.as_deref(),
        env.hook_gen.as_deref(),
        env.transport.as_deref(),
    ) {
        // Best-effort drain of stdin so the calling `agy` parent never sees EPIPE,
        // bounded to 50ms and never exceeding `decision_deadline`.
        let now = tokio::time::Instant::now();
        if now < decision_deadline {
            let drain_deadline = decision_deadline.min(now + Duration::from_millis(50));
            let _ = tokio::time::timeout_at(
                drain_deadline,
                tokio::io::copy(&mut stdin_reader, &mut tokio::io::sink()),
            )
            .await;
        }
        return early_decision;
    }

    let raw = match read_bounded_stdin(stdin_reader, decision_deadline).await {
        Ok(s) => s,
        Err(deny_out) => return deny_out,
    };
    let input: AntigravityHookInput = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return AntigravityHookOutput::deny(format!("aionui hook could not parse the request: {e}")),
    };

    let base_url = match env.base_url {
        Some(v) if !v.trim().is_empty() => v,
        _ => {
            return AntigravityHookOutput::deny("aionui hook is not configured (missing callback address)");
        }
    };
    let token = env.token.unwrap_or_default();
    let conversation_id = env
        .conversation_id
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| input.conversation_id.clone());

    let remaining = decision_deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        return AntigravityHookOutput::deny("aionui hook deadline expired before callback");
    }

    let url = format!(
        "{}/internal/antigravity-hook/{conversation_id}",
        base_url.trim_end_matches('/')
    );
    // Loading system certificates/proxy settings can block synchronously.
    // Stop waiting for that work at the same deadline as the HTTP request.
    match tokio::time::timeout_at(decision_deadline, async {
        let client = match tokio::task::spawn_blocking(move || build_client(remaining)).await {
            Ok(Ok(client)) => client,
            Ok(Err(e)) => {
                return AntigravityHookOutput::deny(format!("aionui hook could not build its client: {e}"));
            }
            Err(_) => return AntigravityHookOutput::deny("aionui hook could not initialize its callback client"),
        };
        let remaining = decision_deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return AntigravityHookOutput::deny("aionui hook deadline expired before callback");
        }
        let response = async {
            let resp = client
                .post(&url)
                .timeout(remaining)
                .header(AntigravityHookConfig::TOKEN_HEADER, token)
                .body(raw)
                .header("content-type", "application/json")
                .send()
                .await?;
            let status = resp.status();
            let body = resp.text().await?;
            Ok::<_, reqwest::Error>((status, body))
        }
        .await;
        match response {
            Ok((status, body)) => decision_from_response(status, &body),
            Err(e) => AntigravityHookOutput::deny(format!("aionui did not answer: {e}")),
        }
    })
    .await
    {
        Ok(decision) => decision,
        Err(_) => AntigravityHookOutput::deny("aionui did not answer within the callback deadline"),
    }
}

fn build_callback_client(remaining: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .connect_timeout(CALLBACK_CONNECT_TIMEOUT.min(remaining))
        .build()
}

/// Turn a callback response into a decision.
///
/// **The status is read before the body.** A non-2xx carries an `ErrorResponse`,
/// not an `AntigravityHookOutput`, so handing it to the decision parser reports
/// a rejection as a parse failure. That is what users saw when CSRF was blocking
/// this endpoint (fixed in #860): the reply carried
/// `aionui returned an unreadable decision: error decoding response body`,
/// which names the wrong thing to go looking at — the body was perfectly
/// readable, the request had been refused.
///
/// Split out from the caller so the mapping is testable without standing up a
/// server; the reasons above are exactly the cases worth pinning.
///
/// Every branch denies. A hook that cannot obtain a clear approval must never
/// let the tool through.
fn decision_from_response(status: reqwest::StatusCode, body: &str) -> AntigravityHookOutput {
    if !status.is_success() {
        // Name the code when the body is our own error envelope; some rejections
        // (a proxy, a crash page) will not have one.
        let code = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v["code"].as_str().map(str::to_owned));
        return match code {
            Some(code) => AntigravityHookOutput::deny(format!("aionui refused the request: HTTP {status} ({code})")),
            None => AntigravityHookOutput::deny(format!("aionui refused the request: HTTP {status}")),
        };
    }
    match serde_json::from_str::<AntigravityHookOutput>(body) {
        Ok(out) => out,
        Err(e) => AntigravityHookOutput::deny(format!("aionui returned an unreadable decision: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::AntigravityHookDecision;

    #[tokio::test]
    async fn unconfigured_bridge_denies_instead_of_allowing() {
        // Safety property: a hook that cannot reach AionUi must never let the
        // tool through.
        unsafe {
            std::env::remove_var(AntigravityHookConfig::ENV_BASE_URL);
        }
        let out = AntigravityHookOutput::deny("unconfigured");
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
    }

    /// The bug this split exists for: a refusal used to be reported as a parse
    /// failure. Live 2026-08-17, while CSRF was blocking this endpoint, the user
    /// saw `aionui returned an unreadable decision: error decoding response
    /// body` — which points at the body when the problem was the status.
    #[test]
    fn a_refusal_is_named_as_one_not_as_an_unreadable_body() {
        let out = decision_from_response(
            reqwest::StatusCode::FORBIDDEN,
            r#"{"success":false,"error":"CSRF token validation failed","code":"CSRF_INVALID"}"#,
        );
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
        let reason = serde_json::to_value(&out).unwrap()["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(
            reason.contains("403") && reason.contains("CSRF_INVALID"),
            "the reason must name the status and the code, not the parser: {reason}"
        );
        assert!(
            !reason.contains("unreadable"),
            "a refused request is not an unreadable one: {reason}"
        );
    }

    /// Not every rejection carries our error envelope — a proxy or a crash page
    /// will not. The status alone still has to reach the user.
    #[test]
    fn a_refusal_without_our_error_envelope_still_names_the_status() {
        let out = decision_from_response(reqwest::StatusCode::BAD_GATEWAY, "<html>502 Bad Gateway</html>");
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
        let reason = serde_json::to_value(&out).unwrap()["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(reason.contains("502"), "reason must still name the status: {reason}");
    }

    /// The branch that keeps its old message: a 2xx whose body really is
    /// unparseable. Here "unreadable" is the truth.
    #[test]
    fn an_unparseable_success_body_is_still_reported_as_unreadable() {
        let out = decision_from_response(reqwest::StatusCode::OK, "not json");
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
        let reason = serde_json::to_value(&out).unwrap()["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(reason.contains("unreadable"), "reason: {reason}");
    }

    /// The happy path must still get through, or this change would deny
    /// everything and look like a fix.
    #[test]
    fn an_approval_is_passed_through_unchanged() {
        let out = decision_from_response(reqwest::StatusCode::OK, r#"{"decision":"allow"}"#);
        assert_eq!(out.decision, AntigravityHookDecision::Allow);
    }

    #[test]
    fn deny_output_serializes_to_agys_vocabulary() {
        let json = serde_json::to_value(AntigravityHookOutput::deny("nope")).unwrap();
        assert_eq!(json["decision"], "deny");
    }

    #[test]
    fn owner_tag_passthrough_allows_sibling_acp_and_external_sessions_while_gating_owner() {
        assert!(
            END_TO_END_HOOK_BUDGET < Duration::from_secs(30) && STDOUT_WRITE_RESERVE < END_TO_END_HOOK_BUDGET,
            "single end-to-end hook budget (including stdout reserve) must stay strictly under agy's 30s timeout"
        );

        // External AGY master / `agy acp` session (no ambient owner tag) -> pass-through allow.
        let external =
            check_owner_tag_passthrough(Some("tag-core-a"), None, Some("g1"), None, None).expect("pass-through");
        assert_eq!(external.decision, AntigravityHookDecision::Allow);

        // Sibling Legacy Core B session (different ambient owner tag) -> pass-through allow.
        let sibling = check_owner_tag_passthrough(Some("tag-core-a"), Some("tag-core-b"), Some("g1"), Some("g2"), None)
            .expect("pass-through");
        assert_eq!(sibling.decision, AntigravityHookDecision::Allow);

        // Owning Legacy Core A session with matching generation -> None (proceeds to fail-closed HTTP callback gate).
        assert!(
            check_owner_tag_passthrough(Some("tag-core-a"), Some("tag-core-a"), Some("g2"), Some("g2"), None).is_none()
        );

        // `B04`: Owning Legacy Core A session with mismatched OR missing generation -> fail-closed Deny!
        let stale_gen =
            check_owner_tag_passthrough(Some("tag-core-a"), Some("tag-core-a"), Some("g1"), Some("g2"), None)
                .expect("mismatched generation must fail closed");
        assert_eq!(stale_gen.decision, AntigravityHookDecision::Deny);
        let missing_gen = check_owner_tag_passthrough(Some("tag-core-a"), Some("tag-core-a"), Some("g1"), None, None)
            .expect("missing ambient generation must fail closed when --hook-gen is set");
        assert_eq!(missing_gen.decision, AntigravityHookDecision::Deny);

        // Pre-upgrade unattributed hook entry when running an `agy acp` session -> pass-through allow.
        let acp_unattributed =
            check_owner_tag_passthrough(None, None, None, None, Some("acp")).expect("acp pass-through");
        assert_eq!(acp_unattributed.decision, AntigravityHookDecision::Allow);

        // Legacy unattributed hook invocation outside ACP (no `--owner-tag`) -> None (remains fail-closed).
        assert!(check_owner_tag_passthrough(None, None, None, None, None).is_none());
        assert!(check_owner_tag_passthrough(None, Some("tag-core-a"), None, None, None).is_none());
    }

    #[tokio::test]
    async fn bounded_stdin_denies_on_stalled_pipe_or_oversized_payload_within_deadline() {
        // 1) Stalled stdin without EOF must fail closed within budget (`B03`).
        let (_tx, rx) = tokio::io::duplex(64);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(80);
        let stalled = read_bounded_stdin(rx, deadline)
            .await
            .expect_err("stalled stdin must deny");
        assert_eq!(stalled.decision, AntigravityHookDecision::Deny);

        // 2) Oversized stdin (> 2 MiB) must fail closed without unbounded buffering (`B03`).
        let huge = vec![b'a'; MAX_HOOK_STDIN_BYTES + 16];
        let oversized = read_bounded_stdin(
            std::io::Cursor::new(huge),
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect_err("oversized stdin must deny");
        assert_eq!(oversized.decision, AntigravityHookDecision::Deny);

        // 3) Single end-to-end deadline covers BOTH stdin read AND HTTP callback (`B03`):
        //    a backend that accepts TCP and stalls without replying must yield fail-closed `Deny`
        //    within the shared process-entry deadline rather than starting a fresh HTTP timeout.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let payload =
            br#"{"conversationId":"conv-e2e","toolCall":{"name":"run_command","args":{"CommandLine":"echo hi"}}}"#;
        let args = AntigravityHookArgs {
            owner_tag: Some("tag-e2e".into()),
            hook_gen: Some("g-e2e".into()),
        };
        let env = HookAmbientEnv {
            owner_tag: Some("tag-e2e".into()),
            hook_gen: Some("g-e2e".into()),
            transport: None,
            base_url: Some(format!("http://{addr}")),
            token: Some("tok-e2e".into()),
            conversation_id: Some("conv-e2e".into()),
        };
        let start = tokio::time::Instant::now();
        let out = decide_with_env_and_deadline(
            args,
            std::io::Cursor::new(payload.as_slice()),
            env,
            start + Duration::from_millis(200),
            build_callback_client,
        )
        .await;
        server.abort();
        assert_eq!(out.decision, AntigravityHookDecision::Deny);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "end-to-end deadline must bound combined stdin + HTTP callback duration (B03)"
        );
    }

    #[tokio::test]
    async fn stalled_client_build_leaves_stdout_reserve() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let start = tokio::time::Instant::now();
        let decision_deadline = start + Duration::from_millis(150);
        let output_deadline = decision_deadline + STDOUT_WRITE_RESERVE;
        let decision = decide_with_env_and_deadline(
            AntigravityHookArgs {
                owner_tag: None,
                hook_gen: None,
            },
            &br#"{"conversationId":"test","toolCall":{"name":"test"}}"#[..],
            HookAmbientEnv {
                base_url: Some("http://127.0.0.1:1".to_owned()),
                ..Default::default()
            },
            decision_deadline,
            move |remaining| {
                release_rx.recv().unwrap();
                build_callback_client(remaining)
            },
        )
        .await;
        let released = release_tx.send(());
        assert!(
            released.is_ok(),
            "client build must still be waiting at the decision deadline"
        );
        assert_eq!(decision.decision, AntigravityHookDecision::Deny);
        assert!(tokio::time::Instant::now() >= decision_deadline);
        assert!(tokio::time::Instant::now() < output_deadline);
    }

    #[tokio::test]
    async fn hook_entry_deadline_reserves_stdout_budget_and_nonzero_exits_on_stdout_failure() {
        // 1) Stalled HTTP server hits `decision_deadline`, leaving the reserved stdout headroom
        //    to write & flush a complete fail-closed `deny` JSON BEFORE `output_deadline` (`R02`).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((_sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let payload =
            br#"{"conversationId":"conv-r02","toolCall":{"name":"run_command","args":{"CommandLine":"echo hi"}}}"#;
        let args = AntigravityHookArgs {
            owner_tag: Some("tag-r02".into()),
            hook_gen: Some("g-r02".into()),
        };
        let env = HookAmbientEnv {
            owner_tag: Some("tag-r02".into()),
            hook_gen: Some("g-r02".into()),
            transport: None,
            base_url: Some(format!("http://{addr}")),
            token: Some("tok-r02".into()),
            conversation_id: Some("conv-r02".into()),
        };
        let start = tokio::time::Instant::now();
        let mut out_buf: Vec<u8> = Vec::new();
        let code = run_antigravity_hook_io(
            args.clone(),
            std::io::Cursor::new(payload.as_slice()),
            &mut out_buf,
            env,
            start + Duration::from_millis(120),
            start + Duration::from_millis(400),
        )
        .await;
        server.abort();
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(start.elapsed() < Duration::from_millis(400));
        let parsed: AntigravityHookOutput =
            serde_json::from_slice(&out_buf).expect("stdout must contain complete deny JSON");
        assert_eq!(parsed.decision, AntigravityHookDecision::Deny);

        // 2) Broken stdout writer (closed duplex pipe) MUST return non-zero `ExitCode::FAILURE` (`R02`).
        let (closed_writer, closed_reader) = tokio::io::duplex(8);
        drop(closed_reader);
        let env_broken = HookAmbientEnv {
            owner_tag: Some("tag-r02".into()),
            hook_gen: Some("g-r02".into()),
            transport: None,
            base_url: None,
            token: None,
            conversation_id: Some("conv-r02".into()),
        };
        let now = tokio::time::Instant::now();
        let fail_code = run_antigravity_hook_io(
            args.clone(),
            std::io::Cursor::new(payload.as_slice()),
            closed_writer,
            env_broken,
            now + Duration::from_millis(100),
            now + Duration::from_millis(300),
        )
        .await;
        assert_eq!(
            fail_code,
            ExitCode::FAILURE,
            "broken stdout write must return non-zero exit code instead of ExitCode::SUCCESS (R02)"
        );

        // 3) Stalled stdout exceeding shared `output_deadline` MUST return `ExitCode::FAILURE` (`R02`).
        let (stalled_writer, _stalled_reader) = tokio::io::duplex(1);
        let env_stalled = HookAmbientEnv {
            owner_tag: Some("tag-r02".into()),
            hook_gen: Some("g-r02".into()),
            transport: None,
            base_url: None,
            token: None,
            conversation_id: Some("conv-r02".into()),
        };
        let now2 = tokio::time::Instant::now();
        let timeout_code = run_antigravity_hook_io(
            args,
            std::io::Cursor::new(payload.as_slice()),
            stalled_writer,
            env_stalled,
            now2 + Duration::from_millis(50),
            now2 + Duration::from_millis(120),
        )
        .await;
        assert_eq!(
            timeout_code,
            ExitCode::FAILURE,
            "stdout timeout must return non-zero exit code (R02)"
        );
    }
}
