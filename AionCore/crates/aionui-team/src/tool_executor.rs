use aionui_ai_agent::team_seat::{TeamSeatGeneration, TeamSeatIdentity};
use std::sync::{Arc, Weak};
use std::time::Instant;

use aionui_api_types::{
    TeamToolCall, TeamToolDescriptor, TeamToolErrorCode, TeamToolErrorPayload, TeamToolName, TeamToolRole,
    TeamToolTransport,
};
use serde_json::Value;
use tracing::{info, warn};

use crate::mcp::server::ToolCallError;
use crate::scheduler::TeammateManager;
use crate::service::TeamSessionService;
use crate::types::TeammateRole;

#[derive(Clone)]
pub struct TeamToolContext {
    pub seat: TeamSeatIdentity,
    pub caller_role: TeammateRole,
    pub transport: TeamToolTransport,
    pub(crate) seats: Arc<TeamSeatGeneration>,
}

impl std::fmt::Debug for TeamToolContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeamToolContext")
            .field("seat", &self.seat)
            .field("caller_role", &self.caller_role)
            .field("transport", &self.transport)
            .finish()
    }
}

impl TeamToolContext {
    pub(crate) async fn current_role(&self, scheduler: &TeammateManager) -> Option<TeamToolRole> {
        let caller = scheduler.get_agent(&self.seat.slot_id).await.ok()?;
        (caller.conversation_id == self.seat.conversation_id && self.seats.is_current(&self.seat))
            .then(|| crate::runtime_tools::role_to_tool_role(&caller))
    }

    pub(crate) async fn check_commit(&self, scheduler: &TeammateManager, tool: &str) -> Result<(), ToolCallError> {
        let role = self.current_role(scheduler).await.ok_or_else(ToolCallError::revoked)?;
        crate::mcp::tools::authorize_tool(role, tool).map_err(ToolCallError::from_message)
    }
}

pub struct TeamToolExecutor<'a> {
    scheduler: &'a TeammateManager,
    service: &'a Weak<TeamSessionService>,
}

impl<'a> TeamToolExecutor<'a> {
    pub fn new(scheduler: &'a TeammateManager, service: &'a Weak<TeamSessionService>) -> Self {
        Self { scheduler, service }
    }

    pub async fn list_tools(&self, context: &TeamToolContext) -> Vec<TeamToolDescriptor> {
        context
            .current_role(self.scheduler)
            .await
            .map_or_else(Vec::new, aionui_api_types::team_tool_descriptors_for_role)
    }

    pub async fn execute(&self, context: &TeamToolContext, call: TeamToolCall) -> Result<Value, TeamToolErrorPayload> {
        let started = Instant::now();
        let tool = call.tool.as_str();
        let result = crate::mcp::server::dispatch_tool(tool, &call.arguments, self.scheduler, self.service, context)
            .await
            .map(|text| serde_json::from_str(&text).unwrap_or(Value::String(text)))
            .map_err(map_tool_error);

        let duration_ms = started.elapsed().as_millis();
        match &result {
            Ok(_) => info!(
                transport = ?context.transport,
                team_id = %context.seat.team_id,
                caller_slot_id = %context.seat.slot_id,
                conversation_id = %context.seat.conversation_id,
                tool,
                result = "success",
                duration_ms,
                "Team tool call completed"
            ),
            Err(error) => warn!(
                transport = ?context.transport,
                team_id = %context.seat.team_id,
                caller_slot_id = %context.seat.slot_id,
                conversation_id = %context.seat.conversation_id,
                tool,
                error_code = ?error.code,
                classification = error.details.as_ref().and_then(|details| details.get("classification")).and_then(|value| value.as_str()).unwrap_or("business_error"),
                duration_ms,
                "Team tool call failed"
            ),
        }
        result
    }
}

pub fn team_tool_call_from_name(tool_name: &str, arguments: Value) -> Result<TeamToolCall, TeamToolErrorPayload> {
    let tool = TeamToolName::parse(tool_name).ok_or_else(|| {
        TeamToolErrorPayload::new(TeamToolErrorCode::UnknownTool, format!("Unknown tool: {tool_name}"))
    })?;
    Ok(TeamToolCall { tool, arguments })
}

fn map_tool_error(error: ToolCallError) -> TeamToolErrorPayload {
    let code = if error.domain_code == Some("team_seat_credential_revoked") {
        TeamToolErrorCode::RuntimeAuthFailed
    } else if error.domain_code == Some("TEAM_TOOL_SELF_TARGET_FORBIDDEN") {
        TeamToolErrorCode::SelfTargetForbidden
    } else if error.message.starts_with("Unknown tool:") {
        TeamToolErrorCode::UnknownTool
    } else if error.message.starts_with("Only Lead") {
        TeamToolErrorCode::PermissionDenied
    } else if error.message.starts_with("Invalid params")
        || error.message.starts_with("Missing required field")
        || error.message.contains("does not accept arguments")
        || error.message.contains("is no longer accepted")
    {
        TeamToolErrorCode::SchemaValidationFailed
    } else if error.message.contains("Invalid agent target") {
        TeamToolErrorCode::AgentNotFound
    } else if error.message.contains("No active session") {
        TeamToolErrorCode::TeamNotFound
    } else if error.message.contains("Team service not available") {
        TeamToolErrorCode::TransportUnavailable
    } else {
        TeamToolErrorCode::RuntimeContextMissing
    };

    let mut payload = TeamToolErrorPayload::new(code, error.message);
    if let Some(details) = error.details {
        payload = payload.with_details(details);
    }
    payload
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_tool_maps_to_shared_error_payload() {
        let err = team_tool_call_from_name("missing_tool", json!({})).unwrap_err();
        assert_eq!(err.code, TeamToolErrorCode::UnknownTool);
        assert!(err.message.contains("Unknown tool"));
    }
}
