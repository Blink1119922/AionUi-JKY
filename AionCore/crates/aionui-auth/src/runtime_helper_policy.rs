use std::net::SocketAddr;

use axum::extract::{ConnectInfo, MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

use aionui_common::ApiError;
use aionui_db::UserType;

use crate::{AuthIdentityMode, AuthState, CurrentUser, RUNTIME_TOKEN_HEADER, extract_token_from_headers};

/// Identity from a conversation-scoped runtime token in non-local deployments.
#[derive(Clone, Debug)]
pub struct RuntimeHelperCaller {
    pub user_id: String,
    pub conversation_id: String,
}

pub const WEB_HOST_PROXY_HEADER: &str = "x-aionui-proxy";

pub const OWNER_ROUTES: [(&str, &str); 51] = [
    ("PUT", "/api/cross-team-inbox/{notice_id}/read"),
    ("POST", "/api/skill-governance/preview"),
    ("POST", "/api/skill-governance/apply"),
    ("POST", "/api/skill-governance/rollback"),
    ("POST", "/api/skill-governance/suggestions/refresh"),
    ("POST", "/api/skill-governance/cold-standby"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/assistant-rules/apply"),
    ("POST", "/api/teams/{id}/assistant-rules/apply"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/driver"),
    ("POST", "/api/teams"),
    ("DELETE", "/api/teams/{id}"),
    ("PATCH", "/api/teams/{id}/name"),
    ("PUT", "/api/settings/leader-idle-reset-policy"),
    ("PUT", "/api/teams/{id}/leader-idle-reset-policy"),
    ("PUT", "/api/teams/{id}/deputy"),
    ("POST", "/api/teams/{id}/session"),
    ("DELETE", "/api/teams/{id}/session"),
    ("POST", "/api/teams/{id}/active-lease"),
    ("POST", "/api/teams/{id}/session-mode"),
    ("POST", "/api/teams/{id}/messages"),
    ("POST", "/api/teams/{id}/agents"),
    ("DELETE", "/api/teams/{id}/agents/{slot_id}"),
    ("PATCH", "/api/teams/{id}/agents/{slot_id}/name"),
    ("PATCH", "/api/teams/{id}/agents/{slot_id}/model"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/messages"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/interrupt"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/attach"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/runtime/restart"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/context/reset"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/context/self-reset"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/context/handoff/retry"),
    ("POST", "/api/teams/{id}/agents/{slot_id}/context/handoff/skip"),
    (
        "PUT",
        "/api/teams/{id}/conversations/{conversation_id}/config-options/{option_id}",
    ),
    ("POST", "/api/teams/{id}/runs/{team_run_id}/cancel"),
    ("POST", "/api/teams/{id}/runs/{team_run_id}/agents/{slot_id}/cancel"),
    ("POST", "/api/teams/{id}/runs/{team_run_id}/agents/{slot_id}/pause"),
    ("POST", "/api/conversations/{id}/reset"),
    ("DELETE", "/api/conversations/{id}"),
    ("POST", "/api/conversations/{id}/runtime/restart"),
    ("POST", "/api/conversations/{id}/context/reset"),
    ("POST", "/api/conversations/{id}/context/handoff/retry"),
    ("POST", "/api/conversations/{id}/context/handoff/skip"),
    ("POST", "/api/background-tasks/refresh"),
    ("POST", "/api/background-tasks/tasks"),
    ("PUT", "/api/background-tasks/tasks/{id}"),
    ("DELETE", "/api/background-tasks/tasks/{id}"),
    ("POST", "/api/background-tasks/registry/reset-seed"),
    ("POST", "/api/background-tasks/tasks/{id}/actions/{action}"),
    ("POST", "/api/quota/refresh"),
    ("POST", "/api/quota/accounts/switch"),
    ("DELETE", "/api/quota/accounts/{provider}/{account_key}"),
];

pub struct RuntimeHelperRoutePolicy;

impl RuntimeHelperRoutePolicy {
    pub fn forbids(method: &Method, matched_path: &str) -> bool {
        let route = (method.as_str(), matched_path);
        Self::background_task_path(matched_path)
            || matched_path == "/api/settings/leader-idle-reset-policy"
            || matched_path == "/api/teams/{id}/leader-idle-reset-policy"
            || matched_path == "/api/teams/driver-options"
            || matched_path == "/api/teams/{id}/assistant-rules/status"
            || matched_path == "/api/cross-team-inbox"
            || matched_path == "/api/skill-governance"
            || matched_path.starts_with("/api/skill-governance/")
            || matched_path == "/api/quota"
            || matched_path.starts_with("/api/quota/")
            || matched_path.starts_with("/api/webui/")
            || OWNER_ROUTES.contains(&route)
            || (!matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
                && (matched_path == "/api/teams" || matched_path.starts_with("/api/teams/")))
    }

    pub fn background_task_path(path: &str) -> bool {
        path == "/api/background-tasks" || path.starts_with("/api/background-tasks/")
    }

    pub fn requires_bound_conversation(matched_path: &str) -> bool {
        matched_path == "/api/conversations/{id}" || matched_path.starts_with("/api/conversations/{id}/")
    }
}

pub(crate) fn reject_runtime_token_on_owner_route(request: &Request) -> Result<(), ApiError> {
    if request.headers().contains_key(crate::middleware::RUNTIME_TOKEN_HEADER)
        && let Some(path) = request.extensions().get::<MatchedPath>()
        && RuntimeHelperRoutePolicy::forbids(request.method(), path.as_str())
    {
        return Err(owner_route_forbidden());
    }
    Ok(())
}

fn owner_route_forbidden() -> ApiError {
    ApiError::coded(
        StatusCode::FORBIDDEN,
        "helper_forbidden_on_owner_route",
        "This operation requires the conversation or team owner.",
        None,
    )
}

#[derive(Debug, thiserror::Error)]
#[error("This operation requires the conversation or team owner")]
pub struct ContextOwnerRequired;

impl From<ContextOwnerRequired> for ApiError {
    fn from(_: ContextOwnerRequired) -> Self {
        owner_route_forbidden()
    }
}

/// Check context operations even when local auth injects the desktop user
/// or a request also carries user credentials.
pub fn check_context_owner(local_mode: bool, request: &Request) -> Result<(), ContextOwnerRequired> {
    let is_helper_token = request.headers().contains_key(crate::middleware::RUNTIME_TOKEN_HEADER);
    let is_non_loopback = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|peer| !peer.0.ip().to_canonical().is_loopback());
    if is_helper_token || (local_mode && is_non_loopback) {
        return Err(ContextOwnerRequired);
    }
    Ok(())
}

pub async fn require_context_owner(
    State(local_mode): State<bool>,
    request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    check_context_owner(local_mode, &request)?;
    Ok(next.run(request).await)
}

fn percent_decode_segment(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[idx + 1..idx + 3]).ok()?;
            let val = u8::from_str_radix(hex, 16).ok()?;
            out.push(val);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn uri_conversation_matches(uri_path: &str, bound_conversation_id: &str) -> bool {
    let Some(rest) = uri_path.strip_prefix("/api/conversations/") else {
        return false;
    };
    let segment = rest.split('/').next().unwrap_or_default();
    percent_decode_segment(segment).is_some_and(|decoded| decoded == bound_conversation_id)
}

/// Install on quota routes outside general authentication so all helper
/// requests reach the same owner-route rejection.
pub async fn reject_quota_runtime_helper(request: Request, next: Next) -> Result<Response, ApiError> {
    check_quota_helper(&request)?;
    Ok(next.run(request).await)
}

fn check_quota_helper(request: &Request) -> Result<(), ApiError> {
    if request.headers().contains_key(RUNTIME_TOKEN_HEADER)
        || request.extensions().get::<RuntimeHelperCaller>().is_some()
    {
        return Err(owner_route_forbidden());
    }
    Ok(())
}

pub async fn require_quota_owner(
    State(state): State<AuthState>,
    mut request: Request,
    next: Next,
) -> Result<Response, ApiError> {
    check_quota_helper(&request)?;
    if request.headers().contains_key(WEB_HOST_PROXY_HEADER) {
        let token = extract_token_from_headers(request.headers())
            .ok_or_else(|| ApiError::Unauthorized("Authentication required".into()))?;
        let payload = state
            .jwt_service
            .verify_access(&token)
            .map_err(|_| ApiError::Unauthorized("Invalid or expired token".into()))?;
        let user = state
            .user_repo
            .find_active_by_id(&payload.user_id)
            .await
            .map_err(|error| {
                tracing::error!(error = %error, "quota authentication user lookup failed");
                ApiError::Internal("Authentication service unavailable".into())
            })?
            .ok_or_else(|| ApiError::Unauthorized("Invalid authentication subject".into()))?;
        if state.identity_mode == AuthIdentityMode::AionPro && user.user_type != UserType::Aionpro {
            return Err(ApiError::coded(
                StatusCode::UNAUTHORIZED,
                "USER_CONTEXT_REQUIRED",
                "User context required.",
                None,
            ));
        }
        if state.identity_mode == AuthIdentityMode::Local && user.user_type != UserType::Local {
            return Err(ApiError::Unauthorized("Invalid authentication subject".into()));
        }
        if payload.session_generation != user.session_generation {
            return Err(ApiError::Unauthorized("Invalid authentication session".into()));
        }
        request.extensions_mut().insert(CurrentUser {
            id: user.id,
            username: user.username.unwrap_or_else(|| "external_user".to_owned()),
            user_type: user.user_type,
            status: user.status,
        });
    } else if state.identity_mode == AuthIdentityMode::Local {
        check_context_owner(true, &request)?;
    }
    Ok(next.run(request).await)
}

/// Runs after user authentication and before route handlers extract the body.
pub async fn runtime_helper_owner_route_guard(request: Request, next: Next) -> Result<Response, ApiError> {
    if let Some(caller) = request.extensions().get::<RuntimeHelperCaller>()
        && let Some(path) = request.extensions().get::<MatchedPath>()
    {
        if RuntimeHelperRoutePolicy::forbids(request.method(), path.as_str()) {
            return Err(owner_route_forbidden());
        }
        if RuntimeHelperRoutePolicy::requires_bound_conversation(path.as_str())
            && !uri_conversation_matches(request.uri().path(), &caller.conversation_id)
        {
            return Err(ApiError::coded(
                StatusCode::FORBIDDEN,
                "helper_forbidden_cross_conversation",
                "This runtime token is only authorized for its bound conversation.",
                None,
            ));
        }
    }
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_route_inventory_contains_only_writes() {
        assert_eq!(OWNER_ROUTES.len(), 51);
        for method in [Method::GET, Method::HEAD, Method::POST] {
            assert!(RuntimeHelperRoutePolicy::forbids(
                &method,
                "/api/skill-governance/overview"
            ));
        }
        assert!(OWNER_ROUTES.contains(&("PUT", "/api/teams/{id}/deputy")));
        for (method, path) in OWNER_ROUTES {
            assert!(matches!(method, "POST" | "PUT" | "PATCH" | "DELETE"), "{method} {path}");
        }
    }

    #[test]
    fn team_driver_options_and_rule_status_forbid_helper_reads() {
        for path in ["/api/teams/driver-options", "/api/teams/{id}/assistant-rules/status"] {
            assert!(RuntimeHelperRoutePolicy::forbids(&Method::GET, path), "{path}");
        }
        assert!(!RuntimeHelperRoutePolicy::forbids(&Method::GET, "/api/teams/{id}"));
    }

    #[test]
    fn quota_root_and_subtree_forbid_runtime_helpers_for_all_methods() {
        assert!(OWNER_ROUTES.contains(&("DELETE", "/api/quota/accounts/{provider}/{account_key}")));
        for method in [Method::GET, Method::HEAD, Method::OPTIONS, Method::POST, Method::DELETE] {
            assert!(RuntimeHelperRoutePolicy::forbids(&method, "/api/quota"));
            assert!(RuntimeHelperRoutePolicy::forbids(&method, "/api/quota/accounts/switch"));
            assert!(!RuntimeHelperRoutePolicy::forbids(&method, "/api/quota-preview"));
        }
    }

    #[test]
    fn background_tasks_forbid_all_helper_methods() {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::OPTIONS,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ] {
            for path in [
                "/api/background-tasks",
                "/api/background-tasks/",
                "/api/background-tasks/status",
            ] {
                assert!(RuntimeHelperRoutePolicy::forbids(&method, path), "{method} {path}");
            }
            assert!(!RuntimeHelperRoutePolicy::forbids(
                &method,
                "/api/background-tasks-preview"
            ));
        }
    }

    #[test]
    fn webui_management_routes_forbid_runtime_helpers() {
        assert!(RuntimeHelperRoutePolicy::forbids(
            &Method::POST,
            "/api/webui/auto-session"
        ));
        assert!(RuntimeHelperRoutePolicy::forbids(
            &Method::POST,
            "/api/webui/reset-password"
        ));
    }

    #[tokio::test]
    async fn quota_helper_rejection_precedes_request_extraction() {
        use axum::{Router, body::Body, middleware, routing::get};
        use tower::ServiceExt;

        let router = Router::new()
            .route("/api/quota", get(|| async { StatusCode::OK }))
            .route_layer(middleware::from_fn(reject_quota_runtime_helper));

        let mut helper_extension = Request::builder().uri("/api/quota").body(Body::empty()).unwrap();
        helper_extension.extensions_mut().insert(RuntimeHelperCaller {
            user_id: "fixture-user".into(),
            conversation_id: "fixture-conversation".into(),
        });

        let helper_header = Request::builder()
            .uri("/api/quota")
            .header(crate::middleware::RUNTIME_TOKEN_HEADER, "")
            .header("authorization", "Bearer fixture")
            .body(Body::empty())
            .unwrap();

        for request in [helper_extension, helper_header] {
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["code"], "helper_forbidden_on_owner_route");
        }
    }

    #[test]
    fn registered_context_routes_share_owner_guard() {
        for (method, path) in OWNER_ROUTES.into_iter().filter(|(_, path)| path.contains("/context/")) {
            assert_eq!(method, "POST");
            assert!(RuntimeHelperRoutePolicy::forbids(&Method::POST, path), "{path}");
            assert!(!RuntimeHelperRoutePolicy::forbids(&Method::GET, path), "{path}");
        }
        assert!(!RuntimeHelperRoutePolicy::forbids(
            &Method::PATCH,
            "/api/conversations/{id}"
        ));
        assert!(!RuntimeHelperRoutePolicy::forbids(
            &Method::POST,
            "/api/conversations/{id}/context/reset-preview"
        ));
    }

    #[test]
    fn helper_conversation_routes_require_bound_conversation_id() {
        assert!(RuntimeHelperRoutePolicy::requires_bound_conversation(
            "/api/conversations/{id}"
        ));
        assert!(RuntimeHelperRoutePolicy::requires_bound_conversation(
            "/api/conversations/{id}/messages"
        ));
        assert!(!RuntimeHelperRoutePolicy::requires_bound_conversation(
            "/api/conversations"
        ));
        assert!(uri_conversation_matches("/api/conversations/conv-a", "conv-a"));
        assert!(uri_conversation_matches(
            "/api/conversations/conv%2Fa/messages",
            "conv/a"
        ));
        assert!(!uri_conversation_matches("/api/conversations/conv-b", "conv-a"));
    }
}
