//! Only this HTTP adapter maps governance failures to the shared API envelope.
#![allow(clippy::disallowed_types)]
use super::*;
use aionui_api_types::ApiResponse;
use aionui_auth::CurrentUser;
use aionui_common::ApiError;
use axum::{
    Extension, Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};

type Reply = Result<Json<ApiResponse<Value>>, ApiError>;
async fn handle(s: Arc<SkillGovernanceService>, u: CurrentUser, r: Request) -> Reply {
    // Complete pending file/DB protocols even when an HTTP client disconnects.
    let result = tokio::spawn(async move { s.run(&u.id, r).await })
        .await
        .map_err(|_| ApiError::Internal("Skill governance task interrupted".into()))?;
    result
        .map(|v| Json(ApiResponse::ok(v)))
        .map_err(|e| match e.downcast::<Failure>() {
            Ok(Failure::Invalid(message)) => ApiError::BadRequest(message),
            Ok(Failure::LocalOnly) => ApiError::Forbidden("Local desktop only".into()),
            Ok(Failure::Conflict(code, details)) => ApiError::coded(StatusCode::CONFLICT, code, code, details),
            Err(e) => {
                tracing::warn!(%e,"skill governance failure");
                ApiError::Internal("Skill governance unavailable".into())
            }
        })
}
type Service = Arc<SkillGovernanceService>;
async fn overview(State(s): State<Service>, Extension(u): Extension<CurrentUser>) -> Reply {
    handle(s, u, Request::Overview).await
}
async fn preview(State(s): State<Service>, Extension(u): Extension<CurrentUser>, Json(v): Json<Change>) -> Reply {
    handle(s, u, Request::Preview(v)).await
}
async fn apply(State(s): State<Service>, Extension(u): Extension<CurrentUser>, Json(v): Json<Change>) -> Reply {
    handle(s, u, Request::Apply(v)).await
}
async fn rollback(State(s): State<Service>, Extension(u): Extension<CurrentUser>, Json(v): Json<Undo>) -> Reply {
    handle(s, u, Request::Rollback(v)).await
}
async fn refresh(
    State(s): State<Service>,
    Extension(u): Extension<CurrentUser>,
    Json(_): Json<Map<String, Value>>,
) -> Reply {
    handle(s, u, Request::Refresh).await
}
async fn cold_standby(
    State(s): State<Service>,
    Extension(u): Extension<CurrentUser>,
    headers: axum::http::HeaderMap,
    Json(v): Json<cold::Cold>,
) -> Reply {
    if headers.contains_key(aionui_auth::WEB_HOST_PROXY_HEADER) {
        return Err(ApiError::Forbidden("Local desktop only".into()));
    }
    handle(s, u, Request::Cold(v)).await
}
pub(in crate::router) fn routes(service: Service) -> Router {
    Router::new()
        .route("/api/skill-governance/overview", get(overview))
        .route("/api/skill-governance/preview", post(preview))
        .route("/api/skill-governance/apply", post(apply))
        .route("/api/skill-governance/rollback", post(rollback))
        .route("/api/skill-governance/suggestions/refresh", post(refresh))
        .route("/api/skill-governance/cold-standby", post(cold_standby))
        .with_state(service)
}
