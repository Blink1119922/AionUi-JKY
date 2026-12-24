use super::runtime_team_tools::RuntimeTeamToolsState;
use aionui_ai_agent::{RuntimeTokenError, RuntimeTokenScope, team_seat::TeamSeatIdentity};
use aionui_auth::CurrentUser;
use aionui_team::{
    TeamSessionService,
    service::cross_team::{Error, Request, Result},
};
use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, put},
};
use serde_json::{Value, json};
use std::sync::Arc;
type Reply = (StatusCode, Json<Value>);

pub fn owner_routes(service: Arc<TeamSessionService>) -> Router {
    Router::new()
        .route("/api/cross-team-inbox", get(snapshot))
        .route("/api/cross-team-inbox/{notice_id}/read", put(mark))
        // Local auth injects the desktop owner without setting RuntimeHelperCaller.
        // Reject runtime headers here too, without changing owner network access.
        .route_layer(axum::middleware::from_fn_with_state(
            false,
            aionui_auth::require_context_owner,
        ))
        .with_state(service)
}
fn reply(out: Result<Value>) -> Reply {
    match out {
        Ok(v) => {
            let queued = v["status"].as_str().is_some_and(|s| s.starts_with("queued_"));
            (if queued { StatusCode::ACCEPTED } else { StatusCode::OK }, Json(v))
        }
        Err(e) => {
            let (status, code) = match e {
                Error::Forbidden => (403, "FORBIDDEN"),
                Error::Hop => (403, "HOP_LIMIT"),
                Error::Auth => (401, "AUTH_REQUIRED"),
                Error::Invalid => (400, "INVALID_REQUEST"),
                Error::Large => (413, "TOO_LARGE"),
                Error::Conflict(code) => (409, code),
                Error::Rate(code, _) => (429, code),
                Error::Unavailable => (503, "STORE_UNAVAILABLE"),
                Error::Corrupt => (503, "STORE_CORRUPT"),
                Error::Unknown => (503, "COMMIT_UNKNOWN"),
            };
            let mut body =
                json!({"status":"failed","persisted":(e!=Error::Unknown).then_some(false),"error_code":code});
            if let Error::Rate(_, ms) = e {
                body["retry_after_ms"] = ms.into()
            }
            (StatusCode::from_u16(status).unwrap(), Json(body))
        }
    }
}
async fn snapshot(State(s): State<Arc<TeamSessionService>>, Extension(u): Extension<CurrentUser>) -> Reply {
    reply(s.notice_snapshot(&u.id, None).await)
}
async fn mark(
    State(s): State<Arc<TeamSessionService>>,
    Extension(u): Extension<CurrentUser>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Reply {
    if body != json!({}) {
        return reply(Err(Error::Invalid));
    }
    reply(s.notice_snapshot(&u.id, Some(id)).await)
}
fn identity(state: &RuntimeTeamToolsState, h: &HeaderMap) -> Result<TeamSeatIdentity> {
    let header = |key: &str| {
        h.get(key)
            .filter(|_| h.get_all(key).iter().count() == 1)
            .and_then(|v| v.to_str().ok())
            .ok_or(Error::Auth)
    };
    let user = header("x-aionui-user-id")?;
    let conversation = header("x-aionui-conversation-id")?;
    state
        .runtime_token_service
        .validate_for_runtime(
            Some(header("x-aionui-runtime-token")?),
            user,
            conversation,
            RuntimeTokenScope::TeamCall,
        )
        .map_err(|e| match e {
            RuntimeTokenError::Unknown | RuntimeTokenError::Missing => Error::Auth,
            _ => Error::Forbidden,
        })?
        .team_seat
        .filter(|seat| seat.user_id == user && seat.conversation_id == conversation)
        .ok_or(Error::Forbidden)
}
pub async fn post_notice(State(s): State<RuntimeTeamToolsState>, h: HeaderMap, body: axum::body::Body) -> Reply {
    let seat = match identity(&s, &h) {
        Ok(v) => v,
        Err(e) => return reply(Err(e)),
    };
    let Ok(bytes) = axum::body::to_bytes(body, 32768).await else {
        return reply(Err(Error::Large));
    };
    let req = match Request::parse(&bytes) {
        Ok(v) => v,
        Err(e) => return reply(Err(e)),
    };
    let svc = s.team_service.clone();
    reply(
        tokio::spawn(async move {
            svc.post_notice(seat.clone(), req, move || identity(&s, &h) == Ok(seat))
                .await
        })
        .await
        .unwrap_or(Err(Error::Unknown)),
    )
}

pub async fn mark_read_runtime(
    State(s): State<RuntimeTeamToolsState>,
    h: HeaderMap,
    path: std::result::Result<Path<String>, axum::extract::rejection::PathRejection>,
    body: axum::body::Body,
) -> Reply {
    let seat = match identity(&s, &h) {
        Ok(v) => v,
        Err(e) => return reply(Err(e)),
    };
    let Ok(bytes) = axum::body::to_bytes(body, 4096).await else {
        return reply(Err(Error::Large));
    };
    let Ok(Path(id)) = path else {
        return reply(Err(Error::Invalid));
    };
    if !matches!(serde_json::from_slice::<Value>(&bytes), Ok(Value::Object(obj)) if obj.is_empty()) {
        return reply(Err(Error::Invalid));
    }
    let svc = s.team_service.clone();
    reply(
        tokio::spawn(async move {
            svc.mark_notice_read_runtime(seat.clone(), id, move || identity(&s, &h) == Ok(seat))
                .await
        })
        .await
        .unwrap_or(Err(Error::Unknown)),
    )
}
