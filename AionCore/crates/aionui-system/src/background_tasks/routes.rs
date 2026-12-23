#![allow(clippy::disallowed_types)]

use super::{
    registry::{Channel, Intent},
    service::TaskCenter,
    types::{Action, TaskError, TaskSpec},
};
use aionui_api_types::ApiResponse;
use aionui_auth::CurrentUser;
use aionui_common::ApiError;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, FromRequest, Path, Request, State},
    http::{StatusCode, header},
    routing::{get, post},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::Arc;

type Center = State<Arc<TaskCenter>>;
type User = Extension<CurrentUser>;
type Response = Result<Json<ApiResponse<Value>>, ApiError>;
fn ok(value: Value) -> Response {
    Ok(Json(ApiResponse::ok(value)))
}
impl From<TaskError> for ApiError {
    fn from(e: TaskError) -> Self {
        Self::coded(
            StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            e.code,
            e.message,
            e.details,
        )
    }
}
/// Empty bodies are valid with or without Content-Type. A nonempty body must be JSON.
struct OptionalJson<T>(T);
impl<S: Send + Sync, T: Default + DeserializeOwned> FromRequest<S> for OptionalJson<T> {
    type Rejection = ApiError;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let content_type = req.headers().get(header::CONTENT_TYPE).cloned();
        let bytes = Bytes::from_request(req, state).await.map_err(|e| {
            if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::PayloadTooLarge("Request body is too large".into())
            } else {
                ApiError::BadRequest("Invalid request body".into())
            }
        })?;
        if bytes.is_empty() {
            return Ok(Self(T::default()));
        }
        let is_json = content_type
            .as_ref()
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.split(';').next())
            .map(|h| h.trim().to_ascii_lowercase())
            .is_some_and(|h| h == "application/json" || (h.starts_with("application/") && h.ends_with("+json")));
        if !is_json {
            return Err(ApiError::UnsupportedMediaType("Expected application/json".into()));
        }
        Ok(Self(Json::<T>::from_bytes(&bytes).map_err(ApiError::from)?.0))
    }
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Revision {
    expected_revision: Option<u64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WriteRequest {
    spec: TaskSpec,
    expected_revision: Option<u64>,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Refresh {
    id: Option<String>,
}
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Confirm {
    #[serde(default)]
    confirm: bool,
}

pub fn background_task_routes(center: Arc<TaskCenter>) -> Router {
    Router::new()
        .route("/api/background-tasks/summary", get(summary))
        .route("/api/background-tasks/status", get(status))
        .route("/api/background-tasks/refresh", post(refresh))
        .route("/api/background-tasks/tasks", post(add))
        .route(
            "/api/background-tasks/tasks/{id}",
            get(detail).put(update).delete(remove),
        )
        .route("/api/background-tasks/registry/reset-seed", post(reset))
        .route("/api/background-tasks/tasks/{id}/actions/{action}", post(action))
        .with_state(center)
}
async fn summary(State(s): Center, Extension(u): User) -> Response {
    ok(s.summary(&u.id).await?)
}
async fn status(State(s): Center, Extension(u): User) -> Response {
    ok(s.status(&u.id, false).await?)
}
async fn refresh(State(s): Center, Extension(u): User, OptionalJson(req): OptionalJson<Refresh>) -> Response {
    let id = req.id;
    ok(s.refresh(&u.id, id.as_deref()).await?)
}
async fn detail(State(s): Center, Extension(u): User, Path(id): Path<String>) -> Response {
    ok(s.detail(&u.id, &id).await?)
}
async fn add(State(s): Center, Json(req): Json<WriteRequest>) -> Response {
    let id = req.spec.id.clone();
    let d = s.registry.add_http(req.spec, req.expected_revision)?;
    ok(json!({"revision":d.revision,"spec":d.task(&id)?}))
}
async fn update(State(s): Center, Path(id): Path<String>, Json(req): Json<WriteRequest>) -> Response {
    let d = s.registry.update_http(&id, req.spec, req.expected_revision)?;
    ok(json!({"revision":d.revision,"spec":d.task(&id)?}))
}
async fn remove(State(s): Center, Path(id): Path<String>, OptionalJson(req): OptionalJson<Revision>) -> Response {
    let d = s
        .registry
        .maintain(Channel::OwnerHttp, Intent::Remove(id), req.expected_revision)?
        .registry;
    ok(json!({"revision":d.revision,"deleted":true}))
}
async fn reset(State(s): Center, OptionalJson(req): OptionalJson<Revision>) -> Response {
    let d = s
        .registry
        .maintain(Channel::OwnerHttp, Intent::Reset, req.expected_revision)?
        .registry;
    ok(json!({"revision":d.revision,"tasks":d.tasks}))
}
async fn action(
    State(s): Center,
    Extension(u): User,
    Path((id, key)): Path<(String, String)>,
    OptionalJson(req): OptionalJson<Confirm>,
) -> Response {
    let key = match key.as_str() {
        "run_now" => Action::RunNow,
        "pause" => Action::Pause,
        "resume" => Action::Resume,
        _ => return Err(TaskError::invalid("Unknown action").into()),
    };
    ok(s.action(&u.id, &id, key, req.confirm).await?)
}
