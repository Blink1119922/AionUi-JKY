#![allow(clippy::disallowed_types)]

use std::sync::Arc;

use aionui_api_types::ApiResponse;
use aionui_auth::CurrentUser;
use aionui_common::ApiError;
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use serde_json::json;

use super::providers::QuotaService;
use super::switcher::QuotaError;
use super::types::{QuotaProvider, QuotaSnapshot, RefreshQuotaRequest, SwitchQuotaAccountRequest};
use super::vault::valid_account_key;

#[derive(Clone)]
pub struct QuotaRouterState {
    pub service: Arc<QuotaService>,
}

pub fn quota_routes(state: QuotaRouterState) -> Router {
    Router::new()
        .route("/api/quota", get(get_quota))
        .route("/api/quota/refresh", post(refresh_quota))
        .route("/api/quota/accounts/switch", post(switch_account))
        .route("/api/quota/accounts/{provider}/{account_key}", delete(remove_account))
        .with_state(state)
}

type QuotaResponse = Result<Json<ApiResponse<QuotaSnapshot>>, ApiError>;

async fn get_quota(State(state): State<QuotaRouterState>) -> QuotaResponse {
    Ok(Json(ApiResponse::ok(state.service.get_quota().await?)))
}

async fn refresh_quota(
    State(state): State<QuotaRouterState>,
    body: Result<Json<RefreshQuotaRequest>, JsonRejection>,
) -> QuotaResponse {
    let Json(request) = body.map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(state.service.refresh(request.provider).await?)))
}

async fn switch_account(
    State(state): State<QuotaRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<SwitchQuotaAccountRequest>, JsonRejection>,
) -> QuotaResponse {
    let Json(request) = body.map_err(ApiError::from)?;
    Ok(Json(ApiResponse::ok(state.service.switch(user.id, request).await?)))
}

async fn remove_account(
    State(state): State<QuotaRouterState>,
    Path((provider, account_key)): Path<(String, String)>,
) -> QuotaResponse {
    let provider = QuotaProvider::ALL
        .into_iter()
        .find(|item| item.as_str() == provider)
        .ok_or(QuotaError::UnknownProvider)?;
    if !valid_account_key(&account_key) {
        return Err(ApiError::BadRequest("invalid account key".into()));
    }
    Ok(Json(ApiResponse::ok(
        state.service.remove_account(provider, &account_key).await?,
    )))
}

impl From<QuotaError> for ApiError {
    fn from(error: QuotaError) -> Self {
        let message = error.to_string();
        match error {
            QuotaError::NotFound => Self::NotFound(message),
            QuotaError::UnknownProvider
            | QuotaError::ActiveAccount
            | QuotaError::Unsupported
            | QuotaError::StorageMode => Self::BadRequest(message),
            QuotaError::Isolated => Self::coded(StatusCode::FORBIDDEN, "ISOLATED_RUNTIME_FORBIDDEN", message, None),
            QuotaError::Corrupt => Self::UnprocessableEntity(message),
            QuotaError::Busy => Self::Conflict(message),
            QuotaError::Lookup | QuotaError::Rollback => Self::Internal(message),
            QuotaError::Precondition(details) => Self::coded(
                StatusCode::CONFLICT,
                "ACCOUNT_SWITCH_PRECONDITION",
                message,
                Some(json!({
                    "inFlightConversations": details.in_flight_conversations,
                    "externalProcesses": details.external_processes,
                })),
            ),
        }
    }
}
