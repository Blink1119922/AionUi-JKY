//! Conversation-only maintenance. Never infer identity from owner auth or local mode.
#![allow(clippy::disallowed_types)]

use aionui_ai_agent::{RuntimeTokenScope, RuntimeTokenService};
use aionui_api_types::ApiResponse;
use aionui_common::ApiError;
use aionui_system::background_tasks::{
    registry::{Channel, Intent, Registry},
    types::TaskSpec,
};
use axum::{
    Json, Router,
    extract::{Extension, Path, Request, State},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

type Reply = Result<Json<ApiResponse<Value>>, ApiError>;

pub(super) fn routes(registry: Registry, tokens: Arc<RuntimeTokenService>) -> Router {
    // Leave method fallbacks (405) outside authentication.
    let secure = |method: axum::routing::MethodRouter<Registry>| {
        method.route_layer(middleware::from_fn_with_state(tokens.clone(), authenticate))
    };
    Router::new()
        .route("/api/runtime/background-tasks/registry", secure(get(list)))
        .route("/api/runtime/background-tasks/tasks/{id}", secure(get(task)))
        .route("/api/runtime/background-tasks/plan", secure(get(plan)))
        .route("/api/runtime/background-tasks/validate", secure(post(validate)))
        .route("/api/runtime/background-tasks/tasks/{id}/retire", secure(post(retire)))
        .route("/api/runtime/background-tasks/artifacts/prune", secure(post(prune)))
        .with_state(registry)
}

async fn authenticate(
    State(tokens): State<Arc<RuntimeTokenService>>,
    mut req: Request,
    next: Next,
) -> Result<Response, ApiError> {
    let channel = caller(&tokens, req.headers())?;
    req.extensions_mut().insert(channel);
    Ok(next.run(req).await)
}
fn caller(tokens: &RuntimeTokenService, headers: &axum::http::HeaderMap) -> Result<Channel, ApiError> {
    let denied = || ApiError::Unauthorized("Runtime authentication failed".into());
    let header = |key: &'static str| {
        let mut values = headers.get_all(key).iter();
        let value = values
            .next()
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(denied)?;
        if values.next().is_some() {
            return Err(denied());
        }
        Ok(value.to_owned())
    };
    let user_id = header("x-aionui-user-id")?;
    let conversation_id = header("x-aionui-conversation-id")?;
    let token = header("x-aionui-runtime-token")?;
    tokens
        .validate_for_runtime(
            Some(&token),
            &user_id,
            &conversation_id,
            RuntimeTokenScope::ConversationHelper,
        )
        .map_err(|_| denied())?;
    Ok(Channel::Conversation {
        user_id,
        conversation_id,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Validate {
    spec: TaskSpec,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Retirement {
    reason: String,
    expected_revision: Option<u64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Prune {
    #[serde(default)]
    apply: bool,
    expected_revision: Option<u64>,
}

async fn list(State(r): State<Registry>) -> Reply {
    Ok(Json(ApiResponse::ok(json!(r.read_existing()?))))
}
async fn task(State(r): State<Registry>, Path(id): Path<String>) -> Reply {
    Ok(Json(ApiResponse::ok(json!(r.read_existing()?.task(&id)?))))
}
async fn validate(State(r): State<Registry>, Json(req): Json<Validate>) -> Reply {
    r.read_existing()?.validate_task(&req.spec)?;
    Ok(Json(ApiResponse::ok(json!({"valid":true}))))
}
async fn plan(State(r): State<Registry>) -> Reply {
    Ok(Json(ApiResponse::ok(r.plan()?)))
}
async fn retire(
    State(r): State<Registry>,
    Extension(c): Extension<Channel>,
    Path(id): Path<String>,
    Json(req): Json<Retirement>,
) -> Reply {
    let outcome = r.maintain(c, Intent::Retire { id, reason: req.reason }, req.expected_revision)?;
    Ok(Json(ApiResponse::ok(outcome.receipt())))
}
async fn prune(State(r): State<Registry>, Extension(c): Extension<Channel>, Json(req): Json<Prune>) -> Reply {
    let outcome = r.maintain(c, Intent::PruneArtifacts { apply: req.apply }, req.expected_revision)?;
    Ok(Json(ApiResponse::ok(outcome.receipt())))
}
