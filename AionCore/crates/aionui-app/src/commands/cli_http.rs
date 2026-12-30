use std::time::Duration;

const TIMEOUT_MESSAGE: &str = "AionUi backend request timed out. Check state before retrying any write.";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn request(
    client: &reqwest::Client,
    method: reqwest::Method,
    base: &str,
    path: &str,
) -> reqwest::RequestBuilder {
    use reqwest::Method;

    // Keep the client deadline beyond the server's work so structured failures
    // reach the CLI. Only extend the actual operation, not its readbacks.
    let route = path.split(['?', '#']).next().unwrap_or(path);
    let request = client.request(method.clone(), format!("{base}{path}"));
    let timeout = match (method, route) {
        (Method::GET, "/api/mcp/agent-configs") => Duration::from_secs(195), // serial CLI probes
        (Method::POST, "/api/mcp/oauth/login") => Duration::from_secs(135),  // 120s callback + token exchange
        (Method::POST, "/api/runtime/team-tools/call") => super::cmd_team_stdio::CALL_RESPONSE_TIMEOUT,
        (Method::POST, "/api/mcp/test-connection" | "/api/agents/provider-health-check") => Duration::from_secs(45),
        // A model fetch can retry with URL fixes (two 30s rounds). Protocol
        // detection also tries several endpoints before testing extra keys.
        (Method::POST, "/api/providers/fetch-models" | "/api/providers/detect-protocol") => Duration::from_secs(75),
        (Method::POST, path) if is_provider_models_path(path) => Duration::from_secs(75),
        _ => return request,
    };
    request.timeout(timeout)
}

fn is_provider_models_path(path: &str) -> bool {
    path.strip_prefix("/api/providers/")
        .and_then(|rest| rest.strip_suffix("/models"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

pub(super) fn builder() -> reqwest::ClientBuilder {
    with_timeout(DEFAULT_TIMEOUT)
}

fn with_timeout(timeout: Duration) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
}

pub(super) fn message(error: reqwest::Error) -> String {
    if error.is_timeout() {
        TIMEOUT_MESSAGE.to_owned()
    } else {
        error.to_string()
    }
}

pub(super) fn message_or(error: reqwest::Error, fallback: &'static str) -> &'static str {
    if error.is_timeout() { TIMEOUT_MESSAGE } else { fallback }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    #[test]
    fn slow_routes_allow_service_and_io_time_without_extending_other_requests() {
        use reqwest::Method;
        let client = builder().build().unwrap();
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(5));
        assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(30));
        for (method, path, seconds) in [
            (Method::POST, "/api/mcp/oauth/login", 135),
            (Method::GET, "/api/mcp/agent-configs", 195),
            (Method::GET, "/api/mcp/agent-configs?refresh=true", 195),
            (Method::POST, "/api/mcp/test-connection", 45),
            (Method::POST, "/api/agents/provider-health-check", 45),
            (Method::POST, "/api/providers/fetch-models", 75),
            (Method::POST, "/api/providers/a%2Fb/models", 75),
            (Method::POST, "/api/providers/detect-protocol", 75),
            (Method::POST, "/api/runtime/team-tools/call", 65),
            (Method::GET, "/health", 30),
            (Method::GET, "/api/providers/a/models", 30),
            (Method::POST, "/api/providers/a/b/models", 30),
            (Method::GET, "/api/runtime/team-tools/context", 30),
            (Method::POST, "/api/mcp/oauth/check-status", 30),
        ] {
            let req = request(&client, method, "http://localhost", path).build().unwrap();
            assert_eq!(
                req.timeout().copied().unwrap_or(DEFAULT_TIMEOUT),
                Duration::from_secs(seconds),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn bounds_stalled_headers_and_body() {
        for send_headers in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/api/runtime/team-tools/call", listener.local_addr().unwrap());
            let client = with_timeout(Duration::from_millis(300)).no_proxy().build().unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                let request = async { client.post(url).body("{}").send().await?.text().await };
                let accept = async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    if send_headers {
                        socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n{")
                            .await
                            .unwrap();
                    }
                    socket
                };
                let (result, _socket) = tokio::join!(request, accept);
                let error = result.unwrap_err();
                assert!(error.is_timeout(), "{error:?}");
                assert!(message(error).contains("timed out"));
            })
            .await
            .expect("HTTP deadline did not fire");
        }
    }
}
