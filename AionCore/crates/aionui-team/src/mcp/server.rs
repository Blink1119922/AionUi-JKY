use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::Duration;

use futures_util::StreamExt;
use std::sync::{Arc, Weak};
use tokio::sync::oneshot;
use tokio::time::timeout;

use aionui_ai_agent::team_seat::{TeamSeatGeneration, TeamSeatIdentity};
use aionui_api_types::{ContextHandoffState, ContextResetReceipt, TeamSendMessageQueuedResponse};
use aionui_realtime::EventBroadcaster;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, error, info, warn};

use crate::context_governance::{
    MODULE_COMPLETION_LOCKED_ERROR_CODE, format_broadcast_module_completion_lock_error,
    format_deferred_wake_leader_notice, format_module_completion_lock_error, format_task_assignment_notice,
    has_fix_prefix, has_in_progress_task, is_task_eligible_for_deferred_wake, is_teammate_locked_for_dispatch,
};
use crate::error::{TeamError, classify_public_error};
use crate::prompt_dump::{TeamPromptDumpConfig, TeamToolsListDump, dump_team_tools_list};
use crate::review_guard::{
    has_incomplete_blockers, incomplete_review_blockers, is_review_fields, is_review_task, merge_task_metadata,
    rejected_review_update, rejection_notice, resolve_agent_runtime_vendor, review_gate_patch,
    verify_review_assignment, write_vendor_patch,
};
use crate::scheduler::TeammateManager;
use crate::service::TeamSessionService;
use crate::session::{AgentMessageQueueResult, SpawnAgentRequest};
use crate::task_board::TaskUpdate;
use crate::tool_executor::{TeamToolContext, TeamToolExecutor, team_tool_call_from_name};
use crate::types::{MailboxMessage, TaskStatus, TeamAgent, TeamTask, TeammateRole, TeammateStatus};
use crate::work_source::WorkSource;

use super::protocol::{
    INVALID_PARAMS, INVALID_REQUEST, JsonRpcRequest, JsonRpcResponse, METHOD_NOT_FOUND, PROTOCOL_VERSION, SERVER_NAME,
    SERVER_VERSION, read_request, write_response,
};
use super::tools::{
    ClearAgentContextInput, InterruptAgentInput, ReadMessagesInput, RenameAgentInput, SendMessageInput,
    ShutdownAgentInput, SpawnAgentInput, TaskCreateInput, TaskListInput, TaskListStatusInput, TaskUpdateInput,
    authorize_tool_target,
};

// ---------------------------------------------------------------------------
// TeamMcpServer
// ---------------------------------------------------------------------------

pub struct TeamMcpServer {
    addr: SocketAddr,
    http_addr: SocketAddr,
    seats: Arc<TeamSeatGeneration>,
}

const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSPORT_IO_TIMEOUT: Duration = Duration::from_secs(10);
pub const CALL_TIMEOUT_CODE: i64 = -32001;
const CALL_TIMEOUT_MESSAGE: &str = "Team MCP call timed out; outcome unknown. Check state before retrying any write.";

// HTTP has one connection per message. A server belongs to one team generation.
type HttpCallKey = (String, u64, String);
type HttpCalls = std::sync::Mutex<HashMap<HttpCallKey, Option<oneshot::Sender<()>>>>;

struct McpServerState {
    http_calls: HttpCalls,
    seats: Arc<TeamSeatGeneration>,
    scheduler: Arc<TeammateManager>,
    service: Weak<TeamSessionService>,
    team_id: String,
    prompt_dump: TeamPromptDumpConfig,
}

impl McpServerState {
    async fn context(&self, seat: TeamSeatIdentity) -> Option<TeamToolContext> {
        let agent = self.scheduler.get_agent(&seat.slot_id).await.ok()?;
        if agent.conversation_id != seat.conversation_id || !self.seats.is_current(&seat) {
            return None;
        }
        Some(TeamToolContext {
            seat,
            caller_role: agent.role,
            transport: aionui_api_types::TeamToolTransport::Mcp,
            seats: self.seats.clone(),
        })
    }
}

impl TeamMcpServer {
    pub async fn start(
        seats: Arc<TeamSeatGeneration>,
        scheduler: Arc<TeammateManager>,
        team_id: String,
        broadcaster: Arc<dyn EventBroadcaster>,
        service: Weak<TeamSessionService>,
    ) -> Result<Self, TeamError> {
        Self::start_with_prompt_dump(seats, scheduler, team_id, broadcaster, service, None).await
    }

    pub async fn start_with_prompt_dump(
        seats: Arc<TeamSeatGeneration>,
        scheduler: Arc<TeammateManager>,
        team_id: String,
        _broadcaster: Arc<dyn EventBroadcaster>,
        service: Weak<TeamSessionService>,
        prompt_dump: Option<TeamPromptDumpConfig>,
    ) -> Result<Self, TeamError> {
        async fn listen() -> Result<(TcpListener, SocketAddr), TeamError> {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|error| TeamError::InvalidRequest(format!("Failed to start Team MCP listener: {error}")))?;
            let addr = listener
                .local_addr()
                .map_err(|error| TeamError::InvalidRequest(format!("Failed to get Team MCP address: {error}")))?;
            Ok((listener, addr))
        }
        let (listener, addr) = listen().await?;
        let (http_listener, http_addr) = listen().await?;
        let state = Arc::new(McpServerState {
            http_calls: HttpCalls::default(),
            seats: seats.clone(),
            scheduler,
            service,
            team_id,
            prompt_dump: prompt_dump.unwrap_or_else(TeamPromptDumpConfig::disabled),
        });

        tokio::spawn(accept_loop(listener, state.clone()));
        tokio::spawn(http_mcp_loop(http_listener, state));
        debug!(
            tcp_port = addr.port(),
            http_port = http_addr.port(),
            "Team MCP Server started"
        );
        Ok(Self { addr, http_addr, seats })
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn http_port(&self) -> u16 {
        self.http_addr.port()
    }

    pub(crate) fn seats(&self) -> &Arc<TeamSeatGeneration> {
        &self.seats
    }

    pub fn stop(&self) {
        self.seats.stop();
        debug!(port = self.addr.port(), "Team MCP Server stop requested");
    }
}

impl Drop for TeamMcpServer {
    fn drop(&mut self) {
        self.seats.stop();
    }
}

async fn accept_loop(listener: TcpListener, state: Arc<McpServerState>) {
    let shutdown = state.seats.shutdown_signal();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            result = listener.accept() => match result {
                Ok((stream, _)) => { tokio::spawn(handle_connection(stream, state.clone())); }
                Err(error) => error!(%error, "Team MCP accept failed"),
            }
        }
    }
}

fn auth_failed(id: Option<u64>) -> JsonRpcResponse {
    JsonRpcResponse::error(
        id,
        INVALID_REQUEST,
        "Authentication failed: invalid or revoked seat credential",
    )
}

fn initialize_response(id: Option<u64>) -> JsonRpcResponse {
    JsonRpcResponse::success(
        id,
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
            "capabilities": { "tools": {} }
        }),
    )
}

fn tcp_slot_matches(params: &Value, slot_id: &str) -> bool {
    ["slot_id", "slotId"].into_iter().all(|key| {
        params
            .get(key)
            .is_none_or(|value| value.as_str().is_some_and(|slot| slot.is_empty() || slot == slot_id))
    })
}

async fn handle_connection(stream: TcpStream, state: Arc<McpServerState>) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let shutdown = state.seats.shutdown_signal();
    let request = tokio::select! {
        _ = shutdown.cancelled() => return,
        request = read_request(&mut reader) => match request {
            Ok(request) => request,
            Err(_) => return,
        },
    };
    let params = request.params.as_ref().unwrap_or(&Value::Null);
    if request.method == "mcp/claim_stdio_credential" {
        let response = match (
            params.get("slot_id").and_then(Value::as_str),
            params.get("claim_ticket").and_then(Value::as_str),
        ) {
            (Some(slot), Some(ticket)) => state
                .seats
                .claim(slot, ticket)
                .map(|token| JsonRpcResponse::success(request.id, json!({ "token": token })))
                .unwrap_or_else(|| auth_failed(request.id)),
            _ => auth_failed(request.id),
        };
        let _ = write_response(&mut writer, &response).await;
        return;
    }

    if request.method != "initialize" {
        let _ = write_response(
            &mut writer,
            &JsonRpcResponse::error(request.id, INVALID_REQUEST, "Expected 'initialize' as first request"),
        )
        .await;
        return;
    }

    let auth = params
        .get("auth_token")
        .or_else(|| params.get("authToken"))
        .and_then(Value::as_str)
        .and_then(|token| state.seats.authenticate(token))
        .filter(|(seat, _)| tcp_slot_matches(params, &seat.slot_id));

    let Some((seat, revoked)) = auth else {
        let _ = write_response(&mut writer, &auth_failed(request.id)).await;
        return;
    };
    if state.context(seat.clone()).await.is_none() {
        let _ = write_response(&mut writer, &auth_failed(request.id)).await;
        return;
    }
    let init = initialize_response(request.id);
    let sent = tokio::select! {
        biased;
        _ = revoked.cancelled() => return,
        result = write_response(&mut writer, &init) => result,
    };
    if sent.is_err() {
        return;
    }

    // Keep partial frame reads alive while a tool finishes. Preserve sequential
    // dispatch for pipelined writes, but consume cancellation immediately.
    let frames = futures_util::stream::try_unfold(reader, |mut reader| async move {
        read_request(&mut reader).await.map(|request| Some((request, reader)))
    });
    tokio::pin!(frames);
    let mut queued = VecDeque::new();
    loop {
        let request = match queued.pop_front() {
            Some(request) => request,
            None => tokio::select! {
                biased;
                _ = revoked.cancelled() => return,
                frame = frames.next() => match frame {
                    Some(Ok(request)) => request,
                    _ => return,
                },
            },
        };
        let Some(id) = request.id else { continue };
        let call = run_request(state.clone(), seat.clone(), request, Wire::Tcp);
        tokio::pin!(call);
        loop {
            tokio::select! {
                biased;
                _ = revoked.cancelled() => return,
                response = &mut call => {
                    let Some(response) = response else { return };
                    tokio::select! {
                        biased;
                        _ = revoked.cancelled() => return,
                        result = timeout(TRANSPORT_IO_TIMEOUT, write_response(&mut writer, &response)) => {
                            if !matches!(result, Ok(Ok(()))) { return; }
                        }
                    }
                    break;
                }
                frame = frames.next() => {
                    let Some(Ok(next)) = frame else { return };
                    if next.id.is_none() {
                        if next.method == "notifications/cancelled"
                            && let Some(cancelled) = next.params.as_ref().and_then(|p| p["requestId"].as_u64()) {
                            if cancelled == id { break; }
                            queued.retain(|r| r.id != Some(cancelled));
                        }
                    } else if queued.len() < 8 {
                        queued.push_back(next);
                    } else {
                        return;
                    }
                }
            }
        }
    }
}

// Signal the point of no return from dispatch_tool without changing the
// non-MCP executor. A closed receiver cancels pre-commit work, never half of
// a multi-step mutation. The transport still stops waiting at its deadline.
tokio::task_local! {
    static COMMIT_STARTED: Cell<bool>;
}

async fn guarded_call(
    id: Option<u64>,
    work: impl Future<Output = JsonRpcResponse> + Send + 'static,
) -> Option<JsonRpcResponse> {
    let (mut tx, rx) = oneshot::channel();
    tokio::spawn(COMMIT_STARTED.scope(Cell::new(false), async move {
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = tx.closed() => {
                if COMMIT_STARTED.with(Cell::get) {
                    work.await;
                }
            }
            result = &mut work => { let _ = tx.send(result); }
        }
    }));
    match timeout(TOOL_TIMEOUT, rx).await {
        Ok(result) => result.ok(),
        Err(_) => {
            warn!(?id, "Team MCP call timed out; verify state before retrying");
            Some(JsonRpcResponse::error(id, CALL_TIMEOUT_CODE, CALL_TIMEOUT_MESSAGE))
        }
    }
}

#[derive(Clone, Copy)]
enum Wire {
    Tcp,
    Http,
}

async fn run_request(
    state: Arc<McpServerState>,
    seat: TeamSeatIdentity,
    request: JsonRpcRequest,
    wire: Wire,
) -> Option<JsonRpcResponse> {
    guarded_call(request.id, async move {
        let Some(context) = state.context(seat).await else {
            return auth_failed(request.id);
        };
        match request.method.as_str() {
            "initialize" if matches!(wire, Wire::Http) => initialize_response(request.id),
            "notifications/initialized" => JsonRpcResponse::success(request.id, json!({})),
            "tools/list" => handle_tools_list(request.id, &state.scheduler, &context, &state.prompt_dump, wire).await,
            "tools/call" => handle_tools_call(&request, &state.scheduler, &state.service, &context).await,
            _ => JsonRpcResponse::error(request.id, METHOD_NOT_FOUND, "Unknown MCP method"),
        }
    })
    .await
}

async fn handle_tools_list(
    id: Option<u64>,
    scheduler: &TeammateManager,
    context: &TeamToolContext,
    prompt_dump: &TeamPromptDumpConfig,
    wire: Wire,
) -> JsonRpcResponse {
    let team_id = &context.seat.team_id;
    let caller_slot_id = &context.seat.slot_id;
    let caller_role = context.caller_role;
    let empty_service = Weak::new();
    let executor = TeamToolExecutor::new(scheduler, &empty_service);
    let tools = executor.list_tools(context).await;
    let tools_for_dump = tool_descriptors_to_mcp_json(&tools);
    if let Err(error) = dump_team_tools_list(
        prompt_dump,
        TeamToolsListDump {
            team_id,
            caller_slot_id,
            caller_role,
            tools: &tools_for_dump,
        },
    ) {
        warn!(
            team_id,
            caller_slot_id,
            error = %error,
            "team tools/list prompt dump failed"
        );
    }
    // TCP uses numeric IDs and the native Team descriptors. HTTP restores
    // its (possibly string) ID at the edge and requires MCP inputSchema.
    if matches!(wire, Wire::Http) {
        JsonRpcResponse::success(id, json!({ "tools": tools_for_dump }))
    } else {
        JsonRpcResponse::success(id, json!({ "tools": tools }))
    }
}

fn tool_descriptors_to_mcp_json(tools: &[super::tools::ToolDescriptor]) -> Vec<Value> {
    tools
        .iter()
        .map(|d| {
            json!({
                "name": d.name,
                "description": d.description,
                "inputSchema": d.input_schema,
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// tools/call dispatcher
// ---------------------------------------------------------------------------

async fn handle_tools_call(
    request: &super::protocol::JsonRpcRequest,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    context: &TeamToolContext,
) -> JsonRpcResponse {
    let params = match request.params.as_ref() {
        Some(p) => p,
        None => {
            return JsonRpcResponse::error(request.id, INVALID_PARAMS, "Missing params for tools/call");
        }
    };

    let tool_name = match params.get("name").and_then(|v| v.as_str()) {
        Some(n) => n,
        None => {
            return JsonRpcResponse::error(request.id, INVALID_PARAMS, "Missing 'name' in tools/call params");
        }
    };

    let arguments = params.get("arguments").cloned().unwrap_or(json!({}));

    let result = match team_tool_call_from_name(tool_name, arguments) {
        Ok(call) => TeamToolExecutor::new(scheduler, service).execute(context, call).await,
        Err(error) => Err(error),
    };

    match result {
        Ok(content) => JsonRpcResponse::success(
            request.id,
            json!({
                "content": [{ "type": "text", "text": serde_json::to_string(&content).unwrap_or_else(|_| content.to_string()) }]
            }),
        ),
        Err(err) => {
            let mut result = json!({
                "content": [{ "type": "text", "text": err.message }],
                "isError": true
            });
            result["structuredContent"] = serde_json::to_value(&err).unwrap_or_else(|_| json!({}));
            JsonRpcResponse::success(request.id, result)
        }
    }
}

// ---------------------------------------------------------------------------
// Tool dispatch
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolCallError {
    pub message: String,
    pub domain_code: Option<&'static str>,
    pub details: Option<Value>,
}

impl ToolCallError {
    fn from_team_error(error: TeamError) -> Self {
        let context_code = match &error {
            TeamError::ContextResetRejected(code) => Some(code.as_str()),
            TeamError::ToolSelfTargetForbidden => Some("TEAM_TOOL_SELF_TARGET_FORBIDDEN"),
            TeamError::ContextResetLeaderNotTargetable { .. } => Some("TEAM_CONTEXT_RESET_LEADER_NOT_TARGETABLE"),
            TeamError::MemberBusy { .. } => Some("TEAM_MEMBER_BUSY"),
            TeamError::MemberUnsupported { .. } => Some("TEAM_MEMBER_UNSUPPORTED"),
            TeamError::ContextResetInFlight => Some("IDEMPOTENCY_IN_FLIGHT_BUSY"),
            TeamError::ContextResetInterrupted => Some("TEAM_CONTEXT_RESET_INTERRUPTED"),
            TeamError::ContextHandoffUnavailable => Some("TEAM_CONTEXT_HANDOFF_NOT_PENDING"),
            _ => None,
        };
        if let Some(code) = context_code {
            return Self {
                message: error.to_string(),
                domain_code: Some(code),
                details: Some(json!({ "code": code })),
            };
        }
        match error {
            TeamError::SeatCredentialRevoked => Self::revoked(),
            TeamError::LeaderOnly(message) => Self::from_message(message),
            TeamError::ReviewGuardRejected { code, message, details } => Self {
                message,
                domain_code: Some(code),
                details,
            },
            other => Self::from_message(other.to_string()),
        }
    }

    pub(crate) fn revoked() -> Self {
        Self {
            message: "Team seat credential revoked".into(),
            domain_code: Some("team_seat_credential_revoked"),
            details: None,
        }
    }

    pub(crate) fn from_message(message: impl Into<String>) -> Self {
        let message = message.into();
        let classified = classify_public_error(&message);
        Self {
            message,
            domain_code: classified.as_ref().map(|value| value.code),
            details: classified.and_then(|value| value.details),
        }
    }

    pub(crate) fn module_completion_locked(message: String, locked_slot_ids: Vec<String>) -> Self {
        Self {
            message,
            domain_code: Some(MODULE_COMPLETION_LOCKED_ERROR_CODE),
            details: Some(json!({
                "code": MODULE_COMPLETION_LOCKED_ERROR_CODE,
                "locked_slots": locked_slot_ids,
            })),
        }
    }
}

impl std::fmt::Display for ToolCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[cfg(test)]
pub(crate) struct TestCommitPause {
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}

#[cfg(test)]
fn pause_registry() -> &'static std::sync::Mutex<std::collections::HashMap<String, Arc<TestCommitPause>>> {
    static PAUSES: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, Arc<TestCommitPause>>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    &PAUSES
}

#[cfg(test)]
pub(crate) fn register_pause_after_check_commit(conversation_id: &str) -> Arc<TestCommitPause> {
    let pause = Arc::new(TestCommitPause {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    pause_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(conversation_id.to_owned(), pause.clone());
    pause
}

#[cfg(test)]
async fn maybe_pause_after_check_commit(seat: &aionui_ai_agent::team_seat::TeamSeatIdentity) {
    let pause = pause_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&seat.conversation_id);
    if let Some(pause) = pause {
        pause.entered.notify_waiters();
        pause.release.notified().await;
    }
}

pub(crate) async fn dispatch_tool(
    tool_name: &str,
    arguments: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    context: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let team_id = context.seat.team_id.as_str();
    let caller_role = context.caller_role;
    let revoked = context.seats.cancellation_token(&context.seat);
    tokio::select! {
        biased;
        _ = revoked.cancelled() => return Err(ToolCallError::revoked()),
        checked = context.check_commit(scheduler, tool_name) => checked?,
    }
    #[cfg(test)]
    maybe_pause_after_check_commit(&context.seat).await;

    let _commit = match tool_name {
        "team_read_messages"
        | "team_send_message"
        | "team_interrupt_agent"
        | "team_spawn_agent"
        | "team_task_create"
        | "team_task_update"
        | "team_rename_agent"
        | "team_shutdown_agent" => {
            let lock = context
                .seats
                .begin_commit(&context.seat)
                .await
                .ok_or_else(ToolCallError::revoked)?;
            context.check_commit(scheduler, tool_name).await?;
            if service
                .upgrade()
                .is_some_and(|service| !service.is_current_tool_session(context))
            {
                return Err(ToolCallError::revoked());
            }
            let _ = COMMIT_STARTED.try_with(|started| started.set(true));
            Some(lock)
        }
        _ => {
            if revoked.is_cancelled() || !context.seats.is_current(&context.seat) {
                return Err(ToolCallError::revoked());
            }
            None
        }
    };

    match tool_name {
        "team_read_messages" => exec_read_messages(arguments, service, context).await,
        "team_send_message" => exec_send_message(arguments, scheduler, service, context).await,
        "team_interrupt_agent" => exec_interrupt_agent(arguments, scheduler, service, context).await,
        "team_spawn_agent" => exec_spawn_agent(arguments, service, caller_role, Some(context)).await,
        "team_task_create" => exec_task_create(arguments, scheduler, service, context).await,
        "team_task_update" => exec_task_update(arguments, scheduler, service, context).await,
        "team_task_list" => exec_task_list(arguments, scheduler).await,
        "team_members" => exec_members(scheduler, service, context).await,
        "team_rename_agent" => exec_rename_agent(arguments, scheduler, service, context).await,
        "team_clear_agent_context" | "team_retry_agent_handoff" => {
            exec_context_tool(
                arguments,
                scheduler,
                service,
                context,
                tool_name == "team_retry_agent_handoff",
            )
            .await
        }
        "team_shutdown_agent" => exec_shutdown_agent(arguments, scheduler, service, context).await,
        "team_list_assistants" => exec_list_assistants(arguments, service, team_id).await,
        "team_describe_assistant" => exec_describe_assistant(arguments, service, team_id).await,
        _ => Err(ToolCallError::from_message(format!("Unknown tool: {tool_name}"))),
    }
}

async fn exec_list_assistants(
    args: &Value,
    service: &Weak<TeamSessionService>,
    team_id: &str,
) -> Result<String, ToolCallError> {
    let props = args.as_object().cloned().unwrap_or_default();
    if !props.is_empty() {
        return Err(ToolCallError::from_message(
            "team_list_assistants does not accept arguments",
        ));
    }
    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available"))?;
    let user_id = service
        .team_owner_user_id(team_id)
        .await
        .map_err(ToolCallError::from_team_error)?;
    let assistants = service.list_team_selectable_assistants(&user_id).await;
    let value = json!({ "assistants": assistants });
    serde_json::to_string_pretty(&value).map_err(|e| ToolCallError::from_message(format!("Serialization error: {e}")))
}

async fn exec_describe_assistant(
    args: &Value,
    service: &Weak<TeamSessionService>,
    team_id: &str,
) -> Result<String, ToolCallError> {
    if args.get("custom_agent_id").is_some() {
        return Err(ToolCallError::from_message(
            "custom_agent_id is no longer accepted; use assistant_id",
        ));
    }
    let assistant_id = args
        .get("assistant_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolCallError::from_message("Missing required field: assistant_id"))?;
    let locale = args.get("locale").and_then(Value::as_str);
    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available"))?;
    let user_id = service
        .team_owner_user_id(team_id)
        .await
        .map_err(ToolCallError::from_team_error)?;

    service
        .describe_assistant(&user_id, assistant_id, locale)
        .await
        .map_err(|error| ToolCallError::from_message(error.to_string()))
}

// ---------------------------------------------------------------------------
// Individual tool handlers
// ---------------------------------------------------------------------------

const MAX_INBOX_MESSAGES: usize = 50;
const MAX_INBOX_CONTENT_CHARS: usize = 4_000;
const INBOX_TRUNCATION_MARKER: &str = "\n[truncated]";
const INBOX_TRUNCATION_NOTE: &str = "Content exceeded the inbox preview limit and was truncated. \
     This message stays unread and will be redelivered in full on a later turn; \
     do not act on this preview alone.";

/// One page of the caller's unread mailbox, oldest first.
#[derive(Debug)]
struct InboxPage {
    messages: Vec<MailboxMessage>,
    /// Every unread row the caller has, independent of cursor or page size.
    total_unread_count: usize,
    /// Unread rows after this page's cursor window that did not fit.
    remaining_after_page: usize,
}

/// A rendered page plus the subset of rows that may be acknowledged with the
/// current turn.
struct RenderedInbox {
    value: Value,
    /// Rows returned in full. Truncated rows are deliberately excluded so they
    /// stay unread and get redelivered whole through the normal delivery path.
    observable_message_ids: Vec<String>,
}

async fn exec_read_messages(
    args: &Value,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let team_id = caller.seat.team_id.as_str();
    let caller_slot_id = caller.seat.slot_id.as_str();
    let input: ReadMessagesInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;
    let since_message_id = input
        .since_message_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available"))?;
    let peek = service
        .peek_agent_messages(team_id, caller_slot_id)
        .await
        .map_err(ToolCallError::from_team_error)?;
    let page = inbox_page(peek.messages, since_message_id)?;
    let rendered = render_inbox_page(page);

    // `batch_id` is `None` when no turn owned the slot at peek time (e.g. a CLI
    // read outside a turn); nothing can be acknowledged, so every row stays unread.
    if let Some(batch_id) = &peek.batch_id
        && !rendered.observable_message_ids.is_empty()
    {
        service
            .observe_agent_messages(
                team_id,
                caller_slot_id,
                batch_id,
                &rendered.observable_message_ids,
                caller,
            )
            .await
            .map_err(ToolCallError::from_team_error)?;
    }
    json_text(&rendered.value)
}

/// Takes the **oldest** unread rows so processing order matches arrival order.
/// `since_message_id` advances the window past a row the caller already saw.
fn inbox_page(messages: Vec<MailboxMessage>, since_message_id: Option<&str>) -> Result<InboxPage, ToolCallError> {
    let total_unread_count = messages.len();
    let after_cursor = match since_message_id {
        None => messages,
        Some(cursor) => {
            let position = messages
                .iter()
                .position(|message| message.id == cursor)
                .ok_or_else(|| {
                    ToolCallError::from_message(format!(
                        "Invalid params: since_message_id '{cursor}' is not one of your unread messages. \
                         Call team_read_messages with no arguments to restart from the oldest unread message."
                    ))
                })?;
            messages.into_iter().skip(position + 1).collect()
        }
    };
    let after_cursor_count = after_cursor.len();
    let messages = after_cursor.into_iter().take(MAX_INBOX_MESSAGES).collect::<Vec<_>>();
    Ok(InboxPage {
        remaining_after_page: after_cursor_count - messages.len(),
        messages,
        total_unread_count,
    })
}

fn render_inbox_page(page: InboxPage) -> RenderedInbox {
    let InboxPage {
        messages,
        total_unread_count,
        remaining_after_page,
    } = page;
    let mut observable_message_ids = Vec::new();
    let mut last_message_id = None;
    let messages = messages
        .into_iter()
        .map(|message| {
            let (content, content_truncated) = truncate_inbox_content(&message.content);
            if content_truncated {
                // Left out of the acknowledged set on purpose — see RenderedInbox.
            } else {
                observable_message_ids.push(message.id.clone());
            }
            last_message_id = Some(message.id.clone());
            let mut item = json!({
                "message_id": message.id,
                "from_slot": message.from_agent_id,
                "type": message.msg_type,
                "content": content,
                "content_truncated": content_truncated,
                "files": message.files.unwrap_or_default(),
                "created_at": message.created_at,
            });
            if content_truncated {
                item["note"] = json!(INBOX_TRUNCATION_NOTE);
            }
            item
        })
        .collect::<Vec<_>>();
    let returned_count = messages.len();
    let has_more = remaining_after_page > 0;
    RenderedInbox {
        value: json!({
            "messages": messages,
            "returned_count": returned_count,
            "total_unread_count": total_unread_count,
            "has_more": has_more,
            "next_since_message_id": if has_more { last_message_id } else { None },
        }),
        observable_message_ids,
    }
}

fn truncate_inbox_content(content: &str) -> (String, bool) {
    let mut chars = content.chars();
    let truncated = chars.by_ref().take(MAX_INBOX_CONTENT_CHARS).collect::<String>();
    if chars.next().is_none() {
        (truncated, false)
    } else {
        (format!("{truncated}{INBOX_TRUNCATION_MARKER}"), true)
    }
}

async fn resolve_agent_target(
    scheduler: &TeammateManager,
    target: &str,
    allow_broadcast: bool,
) -> Result<String, String> {
    let agents = scheduler.list_agents().await;
    if agents.iter().any(|a| a.slot_id == target) {
        return Ok(target.to_owned());
    }
    if allow_broadcast {
        Err(format!(
            "Invalid agent target '{target}': expected slot_id or \"*\". Call team_members to get slot_id."
        ))
    } else {
        Err(format!(
            "Invalid agent target '{target}': expected slot_id. Call team_members to get slot_id."
        ))
    }
}

async fn exec_send_message(
    args: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let team_id = caller.seat.team_id.as_str();
    let caller_slot_id = caller.seat.slot_id.as_str();
    let input: SendMessageInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;

    let trimmed = input.message.trim();
    if trimmed == "shutdown_approved" {
        caller.check_commit(scheduler, "team_send_message").await?;
        debug!(from = caller_slot_id, "shutdown_approved intercepted");
        scheduler.notify_shutdown_acknowledged(caller_slot_id);

        // Deferred cleanup: kill process, delete conversation, remove from team DB.
        // Spawned so the MCP response can be sent back before the process is killed.
        let slot = caller_slot_id.to_owned();
        let tid = team_id.to_owned();
        let svc_weak = service.clone();
        let caller = caller.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            if let Some(svc) = svc_weak.upgrade() {
                if let Err(e) = svc
                    .remove_agent_with_caller(&caller.seat.user_id, &tid, &slot, Some(&caller))
                    .await
                {
                    warn!(slot_id = %slot, error = %e, "shutdown cleanup failed");
                } else {
                    info!(slot_id = %slot, "agent fully removed after shutdown_approved");
                }
            }
        });

        return Ok(json!({"status": "shutdown_approved_received"}).to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("shutdown_rejected:") {
        caller.check_commit(scheduler, "team_send_message").await?;
        let reason = rest.trim();
        scheduler
            .notify_shutdown_rejected(caller_slot_id, reason)
            .await
            .map_err(ToolCallError::from_team_error)?;
        if let Some(svc) = service.upgrade()
            && let Err(e) = svc
                .wake_leader_after_recovery_message(team_id, caller_slot_id, WorkSource::ShutdownRejected)
                .await
        {
            warn!(
                team_id,
                slot_id = %caller_slot_id,
                wake_source = %WorkSource::ShutdownRejected,
                error = %e,
                "failed to apply shutdown_rejected wake policy"
            );
        }
        debug!(from = caller_slot_id, "shutdown_rejected handled");
        return Ok(json!({
            "status": "ok",
            "action": "shutdown_rejected",
            "reason": reason,
        })
        .to_string());
    }

    let resolved_to = if input.to == "*" {
        "*".to_owned()
    } else {
        resolve_agent_target(scheduler, &input.to, true)
            .await
            .map_err(ToolCallError::from_message)?
    };

    // Both genuine shutdown protocol responses (`shutdown_approved` and
    // `shutdown_rejected:...`) returned early above; all remaining direct
    // messages and broadcasts must pass through the module completion lock.
    if resolved_to == "*" {
        let agents = scheduler.list_agents().await;
        let mut locked = agents
            .iter()
            .filter(|agent| {
                agent.slot_id != caller_slot_id
                    && agent.role == TeammateRole::Teammate
                    && is_teammate_locked_for_dispatch(agent)
            })
            .collect::<Vec<_>>();
        locked.sort_by(|a, b| a.slot_id.cmp(&b.slot_id));
        if !locked.is_empty() {
            if has_fix_prefix(&input.message) {
                for agent in &locked {
                    record_fix_pass(scheduler, service, caller, &agent.slot_id).await;
                }
            } else {
                let locked_slots = locked.iter().map(|agent| agent.slot_id.clone()).collect();
                return Err(ToolCallError::module_completion_locked(
                    format_broadcast_module_completion_lock_error(&locked),
                    locked_slots,
                ));
            }
        }
    } else if resolved_to != caller_slot_id
        && let Ok(target_agent) = scheduler.get_agent(&resolved_to).await
        && target_agent.role == TeammateRole::Teammate
        && is_teammate_locked_for_dispatch(&target_agent)
    {
        if has_fix_prefix(&input.message) {
            record_fix_pass(scheduler, service, caller, &target_agent.slot_id).await;
        } else {
            return Err(ToolCallError::module_completion_locked(
                format_module_completion_lock_error(&target_agent),
                vec![target_agent.slot_id.clone()],
            ));
        }
    }

    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available; cannot wake target"))?;

    let targets = if resolved_to == "*" {
        scheduler
            .list_agents()
            .await
            .iter()
            .filter(|a| a.slot_id != caller_slot_id)
            .map(|a| a.slot_id.clone())
            .collect::<Vec<_>>()
    } else {
        vec![resolved_to.clone()]
    };
    let target_results = if targets.len() > 1 {
        service
            .send_agent_broadcast_from_seat(caller, &targets, &input.message, Some(input.files))
            .await
            .map_err(ToolCallError::from_team_error)?
    } else if let Some(target) = targets.first() {
        vec![
            service
                .send_agent_message_from_seat(caller, target, &input.message, Some(input.files))
                .await
                .map_err(ToolCallError::from_team_error)?,
        ]
    } else {
        Vec::new()
    };

    let response = build_send_message_queued_response(target_results).map_err(ToolCallError::from_message)?;

    serde_json::to_string(&response).map_err(|e| ToolCallError::from_message(format!("Serialization error: {e}")))
}

async fn exec_interrupt_agent(
    args: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let input: InterruptAgentInput = serde_json::from_value(args.clone())
        .map_err(|error| ToolCallError::from_message(format!("Invalid params: {error}")))?;
    if input.slot_id == "*" {
        return Err(ToolCallError::from_message(
            "team_interrupt_agent requires an exact slot_id; wildcard is not supported",
        ));
    }
    if input.message.trim().is_empty() {
        return Err(ToolCallError::from_message("message must not be empty"));
    }
    let target = resolve_agent_target(scheduler, &input.slot_id, false)
        .await
        .map_err(ToolCallError::from_message)?;
    let target_agent = scheduler
        .get_agent(&target)
        .await
        .map_err(ToolCallError::from_team_error)?;
    authorize_tool_target(
        Some(caller),
        aionui_api_types::TeamToolName::TeamInterruptAgent,
        &target_agent,
    )
    .map_err(ToolCallError::from_team_error)?;
    if is_teammate_locked_for_dispatch(&target_agent) {
        if has_fix_prefix(&input.message) {
            record_fix_pass(scheduler, service, caller, &target_agent.slot_id).await;
        } else {
            return Err(ToolCallError::module_completion_locked(
                format_module_completion_lock_error(&target_agent),
                vec![target_agent.slot_id.clone()],
            ));
        }
    }
    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available"))?;
    let response = service
        .interrupt_agent_from_seat(
            caller,
            &target,
            &input.message,
            (!input.files.is_empty()).then_some(input.files),
            input.reason,
        )
        .await
        .map_err(ToolCallError::from_team_error)?;
    serde_json::to_string_pretty(&response)
        .map_err(|error| ToolCallError::from_message(format!("Serialization error: {error}")))
}

fn build_send_message_queued_response(
    target_results: Vec<AgentMessageQueueResult>,
) -> Result<TeamSendMessageQueuedResponse, String> {
    let first = target_results
        .first()
        .ok_or_else(|| "No message targets resolved".to_string())?;
    Ok(TeamSendMessageQueuedResponse {
        team_run_id: first.team_run_id.clone(),
        target: first.target.clone(),
    })
}

fn agent_json(agent: &TeamAgent, reset: Option<&ContextResetReceipt>) -> Value {
    let status = agent.status.unwrap_or(TeammateStatus::Idle);
    let governance = &agent.context_governance;
    let mut value = json!({
        "slot_id": agent.slot_id,
        "name": agent.name,
        "role": agent.role,
        "status": status,
        "assistant_id": agent.assistant_id,
        "model": agent.model,
        "awaiting_context_reset": governance.awaiting_context_reset,
        "compaction_count": governance.compaction_count,
        "context_warning": governance.warning_level(),
        "completed_module_task_id": governance.completed_module_task_id,
        "completed_module_subject": governance.completed_module_subject,
        "context_reset_epoch": governance.context_reset_epoch,
    });
    if agent.deputy {
        value["deputy"] = json!(true);
    }
    if let Some(reason) = governance.auto_reset_blocked_reason {
        value["auto_reset_blocked_reason"] = json!(reason);
    }
    if !governance.auto_reset_candidate_paths.is_empty() {
        value["auto_reset_candidate_paths"] = json!(governance.auto_reset_candidate_paths);
    }
    if let Some(reset) = reset
        && matches!(
            reset.handoff_state,
            ContextHandoffState::Dispatched
                | ContextHandoffState::PendingProbeConfirmation
                | ContextHandoffState::FailedAwaitingRetry
        )
    {
        value["handoff_state"] = json!(reset.handoff_state);
        if let Some(path) = &reset.handoff_path {
            value["handoff_path"] = json!(path);
        }
    }
    value
}

fn task_json(task: &TeamTask) -> Value {
    json!({
        "task_id": task.id,
        "subject": task.subject,
        "status": task.status,
        "owner": task.owner,
        "blocked_by": task.blocked_by,
    })
}

const MAX_TASK_LIST_LIMIT: usize = 200;

#[derive(Debug)]
struct TaskListFilters {
    owner: Option<String>,
    statuses: Option<Vec<TaskStatus>>,
    include_deleted: bool,
    limit: Option<usize>,
    brief: bool,
}

fn parse_task_list_filters(args: &Value) -> Result<TaskListFilters, ToolCallError> {
    let input: TaskListInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;
    let statuses = match input.status {
        Some(TaskListStatusInput::Single(status)) => Some(vec![parse_task_status_arg(&status)?]),
        Some(TaskListStatusInput::Many(statuses)) => {
            if statuses.is_empty() {
                return Err(ToolCallError::from_message("Invalid params: status must not be empty"));
            }
            let parsed = statuses
                .iter()
                .map(|status| parse_task_status_arg(status))
                .collect::<Result<Vec<_>, _>>()?;
            Some(parsed)
        }
        None => None,
    };
    let limit = match input.limit {
        Some(value) if value <= 0 => {
            return Err(ToolCallError::from_message(
                "Invalid params: limit must be greater than 0",
            ));
        }
        Some(value) => Some((value as usize).min(MAX_TASK_LIST_LIMIT)),
        None => None,
    };
    Ok(TaskListFilters {
        owner: input.owner,
        statuses,
        include_deleted: input.include_deleted.unwrap_or(true),
        limit,
        brief: input.brief.unwrap_or(false),
    })
}

fn parse_task_status_arg(status: &str) -> Result<TaskStatus, ToolCallError> {
    TaskStatus::parse(status)
        .ok_or_else(|| ToolCallError::from_message(format!("Invalid params: unsupported task status '{status}'")))
}

fn json_text(value: &Value) -> Result<String, ToolCallError> {
    serde_json::to_string_pretty(value).map_err(|e| ToolCallError::from_message(format!("Serialization error: {e}")))
}

async fn exec_spawn_agent(
    args: &Value,
    service: &Weak<TeamSessionService>,
    caller_role: TeammateRole,
    caller: Option<&TeamToolContext>,
) -> Result<String, ToolCallError> {
    // Lead-only at the MCP dispatch layer. `TeamSession::spawn_agent` also
    // re-checks via `TeamError::LeaderOnly`, but the dispatch-level string
    // keeps the user-visible "Only Lead ..." phrasing that the MCP client
    // (and existing protocol tests) expect.
    if caller_role != TeammateRole::Lead {
        return Err(ToolCallError::from_message("Only Lead can spawn agents"));
    }
    if args.get("backend").is_some() {
        return Err(ToolCallError::from_message(
            "backend is no longer accepted; use assistant_id",
        ));
    }
    if args.get("agent_type").is_some() {
        return Err(ToolCallError::from_message(
            "agent_type is no longer accepted; use assistant_id",
        ));
    }
    if args.get("model").is_some() {
        return Err(ToolCallError::from_message(
            "model is no longer accepted; use the assistant configuration or UI model selector",
        ));
    }

    let input: SpawnAgentInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;
    let assistant_id = input
        .assistant_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ToolCallError::from_message("Missing required field: assistant_id"))?;

    // Requested name — normalization / emptiness / uniqueness live in
    // `TeamSession::spawn_agent` so we do not double-validate here.
    let requested_name = input.name.clone();

    let req = SpawnAgentRequest {
        name: requested_name.clone(),
        assistant_id: Some(assistant_id),
    };

    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available; cannot spawn agent"))?;

    let caller = caller.ok_or_else(ToolCallError::revoked)?;
    service
        .spawn_agent_from_seat(caller, req)
        .await
        .and_then(|agent| {
            serde_json::to_string_pretty(&json!({
                "status": "ok",
                "action": "agent_spawned",
                "agent": agent_json(&agent, None),
            }))
            .map_err(TeamError::Json)
        })
        .map_err(ToolCallError::from_team_error)
}

async fn record_fix_pass(
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
    slot_id: &str,
) {
    if let Some(svc) = service.upgrade() {
        if let Err(error) = svc
            .increment_fix_pass_count(&caller.seat.user_id, &caller.seat.team_id, slot_id)
            .await
        {
            warn!(
                team_id = %caller.seat.team_id,
                slot_id,
                error = %error,
                "failed to persist [fix] pass count"
            );
        }
    } else if let Err(error) = scheduler
        .mutate_agent_context_governance_local(slot_id, false, |role, _deputy, gov| {
            if role == TeammateRole::Teammate {
                gov.fix_pass_count = gov.fix_pass_count.saturating_add(1);
            }
        })
        .await
    {
        warn!(slot_id, error = %error, "failed to increment local [fix] pass count");
    }
}

async fn lock_after_module_completion(
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
    slot_id: &str,
    task: &TeamTask,
) {
    if let Some(svc) = service.upgrade() {
        if let Err(error) = svc
            .lock_agent_after_module_completion(
                &caller.seat.user_id,
                &caller.seat.team_id,
                slot_id,
                &task.id,
                &task.subject,
            )
            .await
        {
            warn!(
                team_id = %caller.seat.team_id,
                slot_id,
                task_id = %task.id,
                error = %error,
                "failed to persist module completion lock"
            );
        }
    } else if let Err(error) = scheduler
        .mutate_agent_context_governance_local(slot_id, true, |role, deputy, gov| {
            if role != TeammateRole::Teammate || deputy || gov.awaiting_context_reset {
                return;
            }
            gov.awaiting_context_reset = true;
            gov.completed_module_task_id = Some(task.id.clone());
            gov.completed_module_subject = Some(task.subject.clone());
            gov.locked_at_ms = Some(aionui_common::now_ms());
        })
        .await
    {
        warn!(slot_id, task_id = %task.id, error = %error, "failed to apply local module completion lock");
    }
}

async fn unlock_after_task_reopen(
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
    slot_id: &str,
) {
    if let Some(svc) = service.upgrade() {
        if let Err(error) = svc
            .unlock_agent_after_task_reopen(&caller.seat.user_id, &caller.seat.team_id, slot_id)
            .await
        {
            warn!(
                team_id = %caller.seat.team_id,
                slot_id,
                error = %error,
                "failed to clear module completion lock after task reopen"
            );
        }
    } else if let Err(error) = scheduler
        .mutate_agent_context_governance_local(slot_id, true, |_role, _deputy, gov| {
            gov.deferred_wake_task_ids.clear();
            gov.awaiting_context_reset = false;
            gov.completed_module_task_id = None;
            gov.completed_module_subject = None;
            gov.locked_at_ms = None;
        })
        .await
    {
        warn!(slot_id, error = %error, "failed to clear local module completion lock after task reopen");
    }
}

async fn record_deferred_wake_and_notify_leader(
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
    owner: &TeamAgent,
    task: &TeamTask,
    trigger: &str,
) {
    let team_id = caller.seat.team_id.as_str();
    let notice = format_deferred_wake_leader_notice(task, owner);

    if let Some(svc) = service.upgrade() {
        if let Err(error) = svc
            .record_deferred_wake_task(&caller.seat.user_id, team_id, &owner.slot_id, &task.id)
            .await
        {
            warn!(
                team_id,
                owner_slot = %owner.slot_id,
                task_id = %task.id,
                trigger,
                error = %error,
                "failed to persist deferred downstream task wake"
            );
        }
        if let Err(error) = svc.notify_deferred_task_wake(team_id, &owner.slot_id, &notice).await {
            warn!(
                team_id,
                owner_slot = %owner.slot_id,
                task_id = %task.id,
                trigger,
                error = %error,
                "failed to notify lead about deferred downstream task wake"
            );
        }
    } else {
        if let Err(error) = scheduler
            .mutate_agent_context_governance_local(&owner.slot_id, false, |role, _deputy, gov| {
                if role == TeammateRole::Teammate && !gov.deferred_wake_task_ids.iter().any(|id| id == &task.id) {
                    gov.deferred_wake_task_ids.push(task.id.clone());
                }
            })
            .await
        {
            warn!(
                team_id,
                owner_slot = %owner.slot_id,
                task_id = %task.id,
                trigger,
                error = %error,
                "failed to record local deferred downstream task wake"
            );
        }
        if let Err(error) = scheduler
            .notify_governance_system_message_local(&owner.slot_id, &notice)
            .await
        {
            warn!(
                team_id,
                owner_slot = %owner.slot_id,
                task_id = %task.id,
                trigger,
                error = %error,
                "failed to write local deferred downstream task wake notice to lead mailbox"
            );
        }
    }
    info!(
        team_id,
        owner_slot = %owner.slot_id,
        task_id = %task.id,
        trigger,
        "deferred task owner wake because teammate awaits context reset"
    );
}

/// Pure eligibility gate: should `task`'s owner be notified + woken?
///
/// `owner_role` is the resolved role of the owner slot, or `None` when the slot
/// is unknown/removed. Returns `true` only for a live, non-lead teammate other
/// than the caller, on a non-terminal task with no outstanding blockers.
fn should_wake_task_owner(task: &TeamTask, from_slot_id: &str, owner_role: Option<TeammateRole>) -> bool {
    let Some(owner) = task.owner.as_deref() else {
        return false;
    };
    // Nothing to wake for a self-assignment, the fallback "user" lane, or a
    // broadcast marker.
    if owner == from_slot_id || owner == "user" || owner == "*" {
        return false;
    }
    // Only a live, non-lead teammate is a wake target. The lead is the assigner
    // and manages itself; a removed/unknown slot has no runtime to wake.
    match owner_role {
        Some(TeammateRole::Teammate) => {}
        Some(TeammateRole::Lead) | None => return false,
    }
    // Not actionable yet: terminal tasks or ones still gated by dependencies.
    !matches!(task.status, TaskStatus::Completed | TaskStatus::Deleted) && task.blocked_by.is_empty()
}

/// Notifies and lazily wakes the owner of a task that has just become
/// actionable (freshly created & unblocked, (re)assigned, or unblocked by an
/// upstream completion). Reuses the same mailbox-write + enqueue + wake path as
/// agent-to-agent messages, so an already-working owner has the notice queued
/// and drained on its next turn boundary rather than being interrupted.
///
/// When `allow_locked_fix_pass` is `false` and the teammate owner is gated by
/// the module completion lock, the wake is NOT sent to the old context: the
/// task id is appended to `deferred_wake_task_ids` and the Lead receives a
/// system notification instead.
///
/// Best-effort: skips when there is no eligible teammate owner, and logs (never
/// propagates) failures so it cannot fail the tool call whose task write has
/// already committed.
async fn maybe_notify_task_owner(
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
    task: &TeamTask,
    trigger: &str,
    allow_locked_fix_pass: bool,
) {
    let team_id = caller.seat.team_id.as_str();
    let from_slot_id = caller.seat.slot_id.as_str();
    let Some(owner) = task.owner.as_deref() else {
        return;
    };
    let owner_agent = scheduler.get_agent(owner).await.ok();
    let owner_role = owner_agent.as_ref().map(|agent| agent.role);

    if !allow_locked_fix_pass
        && let Some(owner_agent) = owner_agent.as_ref()
        && owner_agent.role == TeammateRole::Teammate
        && !owner_agent.deputy
        && is_task_eligible_for_deferred_wake(task, owner)
        && is_teammate_locked_for_dispatch(owner_agent)
    {
        record_deferred_wake_and_notify_leader(scheduler, service, caller, owner_agent, task, trigger).await;
        return;
    }

    if !should_wake_task_owner(task, from_slot_id, owner_role) {
        return;
    }
    let Some(service) = service.upgrade() else {
        return;
    };

    let notice = format_task_assignment_notice(task);
    match service.send_agent_message_from_seat(caller, owner, &notice, None).await {
        Ok(_) => info!(
            team_id,
            owner_slot = owner,
            task_id = %task.id,
            trigger,
            "task owner notified and woken"
        ),
        Err(error) => warn!(
            team_id,
            owner_slot = owner,
            task_id = %task.id,
            trigger,
            error = %error,
            "failed to notify task owner"
        ),
    }
}

async fn exec_task_create(
    args: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let input: TaskCreateInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;

    caller.check_commit(scheduler, "team_task_create").await?;
    let mut blocked_by = input.blocked_by.unwrap_or_default();
    let owner = input.owner.as_deref().map(str::trim).filter(|owner| !owner.is_empty());
    let mut metadata = input.review.as_ref().map(|review| json!({ "review": review }));

    if is_review_fields(&input.subject, metadata.as_ref()) {
        let tasks = scheduler.list_tasks().await.map_err(ToolCallError::from_team_error)?;
        verify_review_blocker_ids(&blocked_by, &tasks)?;
        let mut gate = "pending";
        if !has_incomplete_blockers(&blocked_by, &tasks) {
            blocked_by.clear();
            if let Some(owner) = owner {
                let service = service.upgrade();
                verify_review_assignment(scheduler, service.as_deref(), owner, "", metadata.as_ref(), &tasks)
                    .await
                    .map_err(ToolCallError::from_team_error)?;
                gate = "passed";
            }
        }
        metadata = Some(merge_task_metadata(
            metadata.or_else(|| Some(json!({ "review": { "of_tasks": [] } }))),
            &review_gate_patch(gate),
        ));
    }

    let mut allow_locked_fix_pass = false;
    if blocked_by.is_empty()
        && let Some(owner_slot_id) = owner
        && let Ok(owner_agent) = scheduler.get_agent(owner_slot_id).await
        && is_teammate_locked_for_dispatch(&owner_agent)
    {
        let has_fix = has_fix_prefix(&input.subject) || input.description.as_deref().is_some_and(has_fix_prefix);
        if has_fix {
            allow_locked_fix_pass = true;
            record_fix_pass(scheduler, service, caller, &owner_agent.slot_id).await;
        } else {
            return Err(ToolCallError::module_completion_locked(
                format_module_completion_lock_error(&owner_agent),
                vec![owner_agent.slot_id.clone()],
            ));
        }
    }

    let task = scheduler
        .create_task_with_metadata(
            &input.subject,
            input.description.as_deref(),
            owner,
            &blocked_by,
            metadata,
        )
        .await
        .map_err(ToolCallError::from_team_error)?;

    // Assigning a task to a teammate notifies and wakes it (gated: skips blocked
    // tasks, which wake later via the upstream-completion unblock path).
    maybe_notify_task_owner(scheduler, service, caller, &task, "create", allow_locked_fix_pass).await;

    json_text(&json!({ "status": "ok", "task": task_json(&task) }))
}

fn verify_review_blocker_ids(blocked_by: &[String], tasks: &[TeamTask]) -> Result<(), ToolCallError> {
    for id in blocked_by {
        if !tasks.iter().any(|task| task.id == *id) {
            return Err(ToolCallError::from_team_error(TeamError::BlockedTaskNotFound(
                id.clone(),
            )));
        }
    }
    Ok(())
}

async fn notify_unblocked_review(
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
    review: &TeamTask,
    tasks: &[TeamTask],
) {
    let Some(owner) = review.owner.as_deref() else {
        return;
    };
    if matches!(review.status, TaskStatus::Completed | TaskStatus::Deleted)
        || has_incomplete_blockers(&review.blocked_by, tasks)
    {
        return;
    }

    let live_service = service.upgrade();
    let check = verify_review_assignment(
        scheduler,
        live_service.as_deref(),
        owner,
        &review.id,
        review.metadata.as_ref(),
        tasks,
    )
    .await;
    let (mut update, notice) = match check {
        Ok(()) => (
            TaskUpdate {
                metadata: Some(review_gate_patch("passed")),
                ..Default::default()
            },
            None,
        ),
        Err(error) => {
            let reason = error.to_string();
            (
                rejected_review_update(owner, &reason),
                Some(rejection_notice(&review.id, owner, &reason)),
            )
        }
    };
    if !review.blocked_by.is_empty() {
        update.blocked_by = Some(Vec::new());
    }
    let updated = match scheduler.update_task_matching(review, &update).await {
        Ok(Some(updated)) => updated,
        Ok(None) => return,
        Err(error) => {
            warn!(task_id = %review.id, error = %error, "failed to persist unblocked review decision");
            return;
        }
    };
    if let Some(notice) = notice {
        let result = if let Some(live_service) = live_service {
            live_service
                .notify_deferred_task_wake(&caller.seat.team_id, owner, &notice)
                .await
        } else {
            scheduler.notify_governance_system_message_local(owner, &notice).await
        };
        if let Err(error) = result {
            warn!(task_id = %review.id, error = %error, "failed to notify lead of rejected review wake");
        }
    } else {
        maybe_notify_task_owner(scheduler, service, caller, &updated, "unblock", false).await;
    }
}

async fn exec_task_update(
    args: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let input: TaskUpdateInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;

    let reassigned = input.owner.is_some();
    let new_status = input.status.as_deref().and_then(TaskStatus::parse);
    let completed = new_status == Some(TaskStatus::Completed);

    caller.check_commit(scheduler, "team_task_update").await?;
    let all_tasks_before = scheduler.list_tasks().await.map_err(ToolCallError::from_team_error)?;
    let existing = all_tasks_before.iter().find(|task| task.id == input.task_id).cloned();

    let mut allow_locked_fix_pass = false;
    let mut reopen_unlock_slot = None;
    let mut owner_update = input.owner.as_deref().map(str::trim).map(str::to_owned);
    let mut blocked_by_update = input.blocked_by.clone();
    let mut metadata_patch = input.review.as_ref().map(|review| json!({ "review": review }));

    if let Some(existing) = existing.as_ref() {
        let new_owner = input.owner.as_deref().map(str::trim);
        let owner_changed_to_new = new_owner.is_some_and(|owner| existing.owner.as_deref() != Some(owner));
        let effective_owner = new_owner
            .or(existing.owner.as_deref())
            .filter(|owner| !owner.is_empty());
        let pushing_in_progress = new_status == Some(TaskStatus::InProgress);
        let candidate_metadata = metadata_patch
            .as_ref()
            .map(|patch| merge_task_metadata(existing.metadata.clone(), patch))
            .or_else(|| existing.metadata.clone());
        let candidate_is_review = is_review_fields(&existing.subject, candidate_metadata.as_ref());
        let live_service = service.upgrade();

        if candidate_is_review && new_status.unwrap_or(existing.status) != TaskStatus::Deleted {
            let blocked_by = input.blocked_by.as_deref().unwrap_or(&existing.blocked_by);
            verify_review_blocker_ids(blocked_by, &all_tasks_before)?;
            let incomplete = has_incomplete_blockers(blocked_by, &all_tasks_before);
            let entering = matches!(new_status, Some(TaskStatus::InProgress | TaskStatus::Completed));
            let gate = if incomplete {
                if entering {
                    return Err(ToolCallError::from_team_error(incomplete_review_blockers(&existing.id)));
                }
                "pending"
            } else if effective_owner.is_some() || entering {
                let reviewer = effective_owner.unwrap_or(caller.seat.slot_id.as_str());
                verify_review_assignment(
                    scheduler,
                    live_service.as_deref(),
                    reviewer,
                    &existing.id,
                    candidate_metadata.as_ref(),
                    &all_tasks_before,
                )
                .await
                .map_err(ToolCallError::from_team_error)?;
                if effective_owner.is_none() {
                    owner_update = Some(reviewer.to_owned());
                }
                "passed"
            } else {
                "pending"
            };
            if !incomplete && !blocked_by.is_empty() {
                blocked_by_update = Some(Vec::new());
            }
            metadata_patch = Some(merge_task_metadata(metadata_patch, &review_gate_patch(gate)));
            if let Some(patch) = metadata_patch.as_mut().and_then(Value::as_object_mut) {
                patch.insert("review_gate_reason".into(), Value::Null);
                patch.insert("rejected_owner".into(), Value::Null);
            }
        } else if !candidate_is_review
            && let Some(owner) = effective_owner
            && (pushing_in_progress || (completed && caller.seat.slot_id == owner))
            && let Ok(agent) = scheduler.get_agent(owner).await
        {
            let runtime = resolve_agent_runtime_vendor(live_service.as_deref(), &agent).await;
            metadata_patch = Some(write_vendor_patch(runtime));
        }

        // Only recognize `[fix]` from the current request payload, never from
        // existing task title/description persisted on earlier turns.
        let has_fix = input.description.as_deref().is_some_and(has_fix_prefix);

        if let Some(target_slot_id) = effective_owner
            && let Ok(target_agent) = scheduler.get_agent(target_slot_id).await
            && target_agent.role == TeammateRole::Teammate
        {
            let is_same_module_reopen = matches!(
                caller.current_role(scheduler).await,
                Some(aionui_api_types::TeamToolRole::Lead | aionui_api_types::TeamToolRole::Deputy)
            ) && !owner_changed_to_new
                && existing.status == TaskStatus::Completed
                && pushing_in_progress
                && target_agent.context_governance.awaiting_context_reset
                && target_agent
                    .context_governance
                    .completed_module_task_id
                    .as_deref()
                    .is_none_or(|completed_id| completed_id == existing.id);

            if is_same_module_reopen {
                reopen_unlock_slot = Some(target_agent.slot_id.clone());
            } else if (owner_changed_to_new || pushing_in_progress) && is_teammate_locked_for_dispatch(&target_agent) {
                if has_fix {
                    allow_locked_fix_pass = true;
                    record_fix_pass(scheduler, service, caller, &target_agent.slot_id).await;
                } else {
                    return Err(ToolCallError::module_completion_locked(
                        format_module_completion_lock_error(&target_agent),
                        vec![target_agent.slot_id.clone()],
                    ));
                }
            }
        }
    }

    let update = TaskUpdate {
        status: new_status,
        description: input.description,
        owner: owner_update,
        blocked_by: blocked_by_update,
        metadata: metadata_patch,
    };
    let task = scheduler
        .update_task_with_metadata(&input.task_id, &update)
        .await
        .map_err(ToolCallError::from_team_error)?;

    // CRITICAL ORDER: update the owner's module-completion lock state BEFORE
    // processing downstream unblocks so a teammate completing their last
    // in_progress task locks immediately and does not get woken on the old
    // context for a newly unblocked downstream task.
    if let Some(slot_id) = reopen_unlock_slot {
        unlock_after_task_reopen(scheduler, service, caller, &slot_id).await;
    } else if existing
        .as_ref()
        .is_some_and(|prev| prev.status != TaskStatus::Completed)
        && task.status == TaskStatus::Completed
        && let Some(owner_slot_id) = task.owner.as_deref()
        && let Ok(owner_agent) = scheduler.get_agent(owner_slot_id).await
        && owner_agent.role == TeammateRole::Teammate
        && !owner_agent.deputy
    {
        let all_tasks_after = scheduler.list_tasks().await.map_err(ToolCallError::from_team_error)?;
        if !has_in_progress_task(&all_tasks_after, owner_slot_id) {
            lock_after_module_completion(scheduler, service, caller, owner_slot_id, &task).await;
        }
    }

    // A (re)assignment to a teammate notifies the new owner.
    if reassigned {
        maybe_notify_task_owner(scheduler, service, caller, &task, "reassign", allow_locked_fix_pass).await;
    }

    // Completing a task can unblock downstream tasks; wake each downstream owner
    // whose task is now fully unblocked and actionable (or defer if locked).
    if completed && let Ok(all_tasks) = scheduler.list_tasks().await {
        for downstream in &all_tasks {
            let reverse_edge = task.blocks.contains(&downstream.id);
            if is_review_task(downstream) {
                if reverse_edge || downstream.blocked_by.contains(&task.id) {
                    notify_unblocked_review(scheduler, service, caller, downstream, &all_tasks).await;
                }
            } else if reverse_edge {
                maybe_notify_task_owner(scheduler, service, caller, downstream, "unblock", false).await;
            }
        }
    }

    json_text(&json!({ "status": "ok", "task": task_json(&task) }))
}

async fn exec_task_list(args: &Value, scheduler: &TeammateManager) -> Result<String, ToolCallError> {
    let filters = parse_task_list_filters(args)?;
    let tasks = scheduler.list_tasks().await.map_err(ToolCallError::from_team_error)?;
    let mut output: Vec<Value> = tasks
        .iter()
        .filter(|task| match filters.owner.as_deref() {
            Some(owner) => task.owner.as_deref() == Some(owner),
            None => true,
        })
        .filter(|task| match filters.statuses.as_ref() {
            Some(statuses) => statuses.contains(&task.status),
            None if !filters.include_deleted => task.status != TaskStatus::Deleted,
            None => true,
        })
        .map(|t| {
            let mut task = json!({
                "id": t.id,
                "subject": t.subject,
                "status": t.status,
                "owner": t.owner,
                "blocked_by": t.blocked_by,
                "blocks": t.blocks,
                "created_at": t.created_at,
                "updated_at": t.updated_at,
            });
            if !filters.brief {
                task["description"] = json!(t.description);
            }
            task
        })
        .collect();
    if let Some(limit) = filters.limit {
        output.truncate(limit);
    }
    serde_json::to_string_pretty(&output).map_err(|e| ToolCallError::from_message(format!("Serialization error: {e}")))
}

async fn exec_members(
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let mut agents = scheduler.list_agents().await;
    agents.sort_by_key(|agent| match crate::runtime_tools::role_to_tool_role(agent) {
        aionui_api_types::TeamToolRole::Lead => 0,
        aionui_api_types::TeamToolRole::Deputy => 1,
        aionui_api_types::TeamToolRole::Teammate => 2,
    });
    let service = service.upgrade();
    let mut output = Vec::with_capacity(agents.len());
    for agent in &agents {
        let reset = match &service {
            Some(service) => {
                service
                    .team_context_reset_snapshot(&caller.seat.user_id, &caller.seat.team_id, agent)
                    .await
            }
            None => None,
        };
        output.push(agent_json(agent, reset.as_ref().map(|reset| &reset.state)));
    }
    serde_json::to_string_pretty(&output).map_err(|e| ToolCallError::from_message(format!("Serialization error: {e}")))
}

async fn exec_rename_agent(
    args: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let input: RenameAgentInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;

    let resolved_slot = resolve_agent_target(scheduler, &input.slot_id, false)
        .await
        .map_err(ToolCallError::from_message)?;

    if let Some(svc) = service.upgrade() {
        svc.rename_agent_with_caller(
            &caller.seat.user_id,
            &caller.seat.team_id,
            &resolved_slot,
            &input.new_name,
            Some(caller),
        )
        .await
        .map_err(ToolCallError::from_team_error)?;
    } else {
        caller.check_commit(scheduler, "team_rename_agent").await?;
        let target = scheduler
            .get_agent(&resolved_slot)
            .await
            .map_err(ToolCallError::from_team_error)?;
        authorize_tool_target(Some(caller), aionui_api_types::TeamToolName::TeamRenameAgent, &target)
            .map_err(ToolCallError::from_team_error)?;
        scheduler
            .rename_agent(&resolved_slot, &input.new_name)
            .await
            .map_err(ToolCallError::from_team_error)?;
    }

    let agent = scheduler
        .get_agent(&resolved_slot)
        .await
        .map_err(ToolCallError::from_team_error)?;
    json_text(&json!({
        "status": "ok",
        "action": "agent_renamed",
        "agent": agent_json(&agent, None),
    }))
}

async fn exec_context_tool(
    args: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
    retry: bool,
) -> Result<String, ToolCallError> {
    let input: ClearAgentContextInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;
    let target_slot_id = resolve_agent_target(scheduler, &input.slot_id, false)
        .await
        .map_err(ToolCallError::from_message)?;
    let target = scheduler
        .get_agent(&target_slot_id)
        .await
        .map_err(ToolCallError::from_team_error)?;
    let tool = if retry {
        aionui_api_types::TeamToolName::TeamRetryAgentHandoff
    } else {
        aionui_api_types::TeamToolName::TeamClearAgentContext
    };
    authorize_tool_target(Some(caller), tool, &target).map_err(ToolCallError::from_team_error)?;
    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available"))?;
    let _ = COMMIT_STARTED.try_with(|started| started.set(true));
    let outcome = if retry {
        service
            .retry_agent_handoff_from_tool(
                caller,
                &target_slot_id,
                aionui_api_types::ContextHandoffRetryRequest {
                    handoff_path: input.handoff_path,
                    idempotency_key: input.idempotency_key,
                },
            )
            .await
    } else {
        service
            .reset_agent_context_from_tool(
                caller,
                &target_slot_id,
                aionui_api_types::ContextResetRequest {
                    handoff_path: input.handoff_path,
                    idempotency_key: input.idempotency_key,
                },
            )
            .await
    }
    .map_err(ToolCallError::from_team_error)?;
    let mut data = json!(outcome);
    data["status"] = json!("ok");
    data["action"] = json!(if retry {
        "agent_handoff_retried"
    } else {
        "agent_context_reset"
    });
    data["target_slot_id"] = json!(target_slot_id);
    json_text(&data)
}

async fn exec_shutdown_agent(
    args: &Value,
    scheduler: &TeammateManager,
    service: &Weak<TeamSessionService>,
    caller: &TeamToolContext,
) -> Result<String, ToolCallError> {
    let caller_role = caller.caller_role;
    if caller_role != TeammateRole::Lead {
        return Err(ToolCallError::from_message("Only Lead can shut down agents"));
    }
    let input: ShutdownAgentInput = serde_json::from_value(args.clone())
        .map_err(|e| ToolCallError::from_message(format!("Invalid params: {e}")))?;

    let target_slot_id = resolve_agent_target(scheduler, &input.slot_id, false)
        .await
        .map_err(ToolCallError::from_message)?;
    let service = service
        .upgrade()
        .ok_or_else(|| ToolCallError::from_message("Team service not available; cannot wake shutdown target"))?;
    let reason = input.reason.clone();
    service
        .shutdown_agent_from_seat(caller, &target_slot_id, input.reason)
        .await
        .map_err(ToolCallError::from_team_error)?;

    json_text(&json!({
        "status": "ok",
        "action": "shutdown_requested",
        "target_slot_id": target_slot_id,
        "reason": reason,
    }))
}

// ---------------------------------------------------------------------------
// HTTP MCP endpoint (Streamable HTTP transport for MCP)
// ---------------------------------------------------------------------------

async fn http_mcp_loop(listener: TcpListener, state: Arc<McpServerState>) {
    let shutdown = state.seats.shutdown_signal();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            accept = listener.accept() => {
                let Ok((stream, peer)) = accept else { continue };
                debug!(team_id = %state.team_id, ?peer, "HTTP MCP connection accepted");
                tokio::spawn(handle_http(stream, state.clone()));
            }
        }
    }
}

const BAD_REQUEST: &str = "400 Bad Request";
const NO_CONTENT: &str = "204 No Content";
const MAX_HEADERS: usize = 16 * 1024;
const MAX_BODY: usize = 10 * 1024 * 1024;

async fn read_http_with_timeout(reader: impl tokio::io::AsyncRead + Unpin) -> Result<(String, Value), &'static str> {
    timeout(TRANSPORT_IO_TIMEOUT, read_http(reader))
        .await
        .map_err(|_| "408 Request Timeout")?
}

async fn read_http(reader: impl tokio::io::AsyncRead + Unpin) -> Result<(String, Value), &'static str> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut reader = BufReader::new(reader);
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        let remaining = MAX_HEADERS - headers.len();
        if remaining == 0 {
            return Err("431 Request Header Fields Too Large");
        }
        if (&mut reader)
            .take(remaining as u64)
            .read_until(b'\n', &mut headers)
            .await
            .map_err(|_| BAD_REQUEST)?
            == 0
        {
            return Err(BAD_REQUEST);
        }
    }
    let headers = String::from_utf8(headers).map_err(|_| BAD_REQUEST)?;
    let mut length = None;
    for line in headers.lines().skip(1).take_while(|line| !line.is_empty()) {
        let (key, value) = line.split_once(':').ok_or(BAD_REQUEST)?;
        if key.trim() != key || key.eq_ignore_ascii_case("transfer-encoding") {
            return Err(BAD_REQUEST);
        }
        if key.eq_ignore_ascii_case("content-length") {
            let raw = value.trim();
            if length.is_some() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(BAD_REQUEST);
            }
            length = Some(raw.parse::<usize>().map_err(|_| BAD_REQUEST)?);
        }
    }
    let length = length.ok_or("411 Length Required")?;
    if length > MAX_BODY {
        return Err("413 Payload Too Large");
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.map_err(|_| BAD_REQUEST)?;
    Ok((headers, serde_json::from_slice(&body).map_err(|_| BAD_REQUEST)?))
}

async fn handle_http(mut stream: TcpStream, state: Arc<McpServerState>) {
    use tokio::io::AsyncWriteExt;
    let shutdown = state.seats.shutdown_signal();
    let input = tokio::select! {
        _ = shutdown.cancelled() => return,
        input = read_http_with_timeout(&mut stream) => input,
    };
    let response = match input {
        Err(status) => Err(status),
        Ok((headers, value)) => http_rpc(&headers, value, state).await,
    };
    let (status, body) = match response {
        Ok(body) => ("200 OK", body.to_string()),
        Err(status) => (status, String::new()),
    };
    let response = if status == NO_CONTENT {
        format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n")
    } else {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let _ = timeout(TRANSPORT_IO_TIMEOUT, stream.write_all(response.as_bytes())).await;
}

async fn http_rpc(headers: &str, value: Value, state: Arc<McpServerState>) -> Result<Value, &'static str> {
    let caller_slots = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.eq_ignore_ascii_case("x-slot-id"))
        .map(|(_, value)| value.trim());
    let id = &value["id"];
    let Some((seat, revoked)) = http_bearer_token(headers)
        .and_then(|token| state.seats.authenticate(token))
        .filter(|(seat, _)| caller_slots.clone().all(|slot| slot == seat.slot_id))
    else {
        return Ok(json!({"jsonrpc":"2.0", "id":id, "error":auth_failed(None).error}));
    };
    let method = value["method"].as_str().ok_or(BAD_REQUEST)?;
    let key = |id: &Value| (seat.slot_id.clone(), seat.credential_version, id.to_string());
    if method == "notifications/cancelled" && id.is_null() {
        let target = &value["params"]["requestId"];
        if let Some(tx) = state
            .http_calls
            .lock()
            .unwrap()
            .get_mut(&key(target))
            .and_then(Option::take)
        {
            let _ = tx.send(());
        }
        return Err(NO_CONTENT);
    }
    if id.is_null() && method.starts_with("notifications/") {
        return Err(NO_CONTENT);
    }
    if !id.is_number() && !id.is_string() {
        return Err(BAD_REQUEST);
    }
    let key = key(id);
    let (tx, cancel) = oneshot::channel();
    {
        let mut calls = state.http_calls.lock().unwrap();
        if calls.contains_key(&key) {
            return Err(BAD_REQUEST);
        }
        calls.insert(key.clone(), Some(tx));
    }
    let request = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        method: method.to_owned(),
        id: None,
        params: value.get("params").cloned(),
    };
    let result = tokio::select! {
        biased;
        _ = revoked.cancelled() => None,
        _ = cancel => None,
        result = run_request(state.clone(), seat, request, Wire::Http) => result,
    };
    state.http_calls.lock().unwrap().remove(&key);
    let response = result.ok_or(NO_CONTENT)?;
    let mut body = serde_json::to_value(response).map_err(|_| "500 Internal Server Error")?;
    body["id"] = id.clone();
    Ok(body)
}

fn http_bearer_token(request: &str) -> Option<&str> {
    request
        .split("\r\n\r\n")
        .next()?
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
        .and_then(|line| line.split_once(':').map(|(_, value)| value.trim()))
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------------------
// Tests — exec_spawn_agent dispatch-layer unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MailboxMessageType;
    use aionui_api_types::{TeamRunTargetRole, TeamSlotWorkPayload, TeamSlotWorkState};

    #[tokio::test(start_paused = true)]
    async fn timeout_drops_stalled_work_before_commit() {
        let (sender, receiver) = oneshot::channel::<()>();
        let response = guarded_call(Some(3), async move {
            let _sender = sender;
            std::future::pending().await
        })
        .await
        .unwrap();
        assert_eq!(response.id, Some(3));
        assert_eq!(response.error.unwrap().code, CALL_TIMEOUT_CODE);
        tokio::task::yield_now().await;
        assert!(receiver.await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_does_not_drop_an_admitted_write() {
        let (tx, rx) = oneshot::channel();
        let response = guarded_call(Some(5), async move {
            COMMIT_STARTED.with(|started| started.set(true));
            tokio::time::sleep(TOOL_TIMEOUT + Duration::from_secs(1)).await;
            tx.send(()).unwrap();
            initialize_response(Some(5))
        })
        .await
        .unwrap();
        assert_eq!(response.error.unwrap().code, CALL_TIMEOUT_CODE);
        rx.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn incomplete_http_body_has_an_absolute_deadline() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(128);
        writer
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n{")
            .await
            .unwrap();
        assert_eq!(read_http_with_timeout(reader).await.unwrap_err(), "408 Request Timeout");
    }

    #[tokio::test]
    async fn http_reads_fragmented_body_beyond_64k() {
        use tokio::io::AsyncWriteExt;
        let (mut writer, reader) = tokio::io::duplex(31);
        let expected = json!({"data": "例".repeat(25_000)});
        let body = expected.to_string();
        tokio::spawn(async move {
            let request = format!("POST / HTTP/1.1\r\ncontent-Length: {}\r\n\r\n{body}", body.len());
            writer.write_all(request.as_bytes()).await.unwrap();
        });
        assert_eq!(read_http(reader).await.unwrap().1, expected);
    }

    #[tokio::test]
    async fn http_rejects_incomplete_ambiguous_or_oversize_requests() {
        for headers in [
            "Content-Length: 3",
            "Content-Length: 2\r\nContent-Length: 2",
            "Transfer-Encoding: chunked\r\nContent-Length: 2",
            "Content-Length: 10485761",
            "Host: localhost",
        ] {
            let req = format!("POST / HTTP/1.1\r\n{headers}\r\n\r\n{{}}");
            assert!(read_http(req.as_bytes()).await.is_err(), "{headers}");
        }
    }

    fn inbox_message(index: usize, content: impl Into<String>) -> MailboxMessage {
        MailboxMessage {
            id: format!("message-{index:02}"),
            team_id: "team-1".into(),
            to_agent_id: "lead-1".into(),
            from_agent_id: format!("worker-{index:02}"),
            msg_type: MailboxMessageType::Message,
            content: content.into(),
            summary: None,
            files: Some(vec![format!("C:\\ExampleWorkspace\\file-{index:02}.txt")]),
            read: false,
            created_at: index as i64,
        }
    }

    fn task_owned_by(owner: Option<&str>, status: TaskStatus, blocked_by: Vec<String>) -> TeamTask {
        TeamTask {
            id: "tk1".into(),
            team_id: "t1".into(),
            subject: "Build".into(),
            description: Some("Do the thing".into()),
            status,
            owner: owner.map(str::to_owned),
            blocked_by,
            blocks: vec![],
            metadata: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn render(messages: Vec<MailboxMessage>, since_message_id: Option<&str>) -> RenderedInbox {
        render_inbox_page(inbox_page(messages, since_message_id).expect("page builds"))
    }

    #[test]
    fn read_messages_json_returns_fifo_messages_and_an_explicit_empty_list() {
        let rendered = render(vec![inbox_message(1, "first"), inbox_message(2, "second")], None);
        let value = &rendered.value;
        assert_eq!(value["returned_count"], 2);
        assert_eq!(value["total_unread_count"], 2);
        assert_eq!(value["has_more"], false);
        assert_eq!(value["next_since_message_id"], Value::Null);
        assert_eq!(value["messages"][0]["message_id"], "message-01");
        assert_eq!(value["messages"][0]["from_slot"], "worker-01");
        assert_eq!(value["messages"][0]["type"], "message");
        assert_eq!(value["messages"][0]["content"], "first");
        assert_eq!(value["messages"][0]["content_truncated"], false);
        assert_eq!(value["messages"][0]["files"][0], "C:\\ExampleWorkspace\\file-01.txt");
        assert_eq!(value["messages"][0]["created_at"], 1);
        assert_eq!(value["messages"][1]["content"], "second");
        assert_eq!(
            rendered.observable_message_ids,
            vec!["message-01".to_owned(), "message-02".to_owned()],
            "messages returned in full are acknowledged with the turn"
        );

        let empty = render(Vec::new(), None);
        assert_eq!(empty.value["messages"], json!([]));
        assert_eq!(empty.value["returned_count"], 0);
        assert_eq!(empty.value["total_unread_count"], 0);
        assert_eq!(empty.value["has_more"], false);
        assert!(empty.observable_message_ids.is_empty());
    }

    /// P1: the page must start at the *oldest* unread row, otherwise a backlog
    /// over the page size makes the agent process newer messages before older
    /// ones and inverts causal order.
    #[test]
    fn inbox_page_keeps_the_oldest_fifty_so_processing_order_matches_arrival() {
        let messages = (0..=MAX_INBOX_MESSAGES)
            .map(|index| inbox_message(index, format!("message {index}")))
            .collect::<Vec<_>>();

        let page = inbox_page(messages, None).expect("page builds");
        assert_eq!(page.messages.len(), MAX_INBOX_MESSAGES);
        assert_eq!(page.messages[0].id, "message-00", "oldest row leads the page");
        assert_eq!(page.messages[MAX_INBOX_MESSAGES - 1].id, "message-49");
        assert!(
            page.messages.iter().all(|message| message.id != "message-50"),
            "the newest row is deferred, not preferred"
        );

        let rendered = render_inbox_page(page);
        assert_eq!(rendered.value["returned_count"], MAX_INBOX_MESSAGES);
        assert_eq!(rendered.value["total_unread_count"], MAX_INBOX_MESSAGES + 1);
        assert_eq!(rendered.value["has_more"], true);
        assert_eq!(
            rendered.value["next_since_message_id"], "message-49",
            "has_more must come with a usable cursor"
        );
    }

    /// P2: `since_message_id` is the follow-up read for `has_more`.
    #[test]
    fn inbox_page_cursor_resumes_after_the_last_seen_message() {
        let messages = vec![
            inbox_message(1, "first"),
            inbox_message(2, "second"),
            inbox_message(3, "third"),
        ];

        let rendered = render(messages, Some("message-01"));
        assert_eq!(rendered.value["returned_count"], 2);
        assert_eq!(
            rendered.value["total_unread_count"], 3,
            "total_unread_count stays absolute so the agent keeps a global sense of backlog"
        );
        assert_eq!(rendered.value["has_more"], false);
        assert_eq!(rendered.value["messages"][0]["message_id"], "message-02");
        assert_eq!(rendered.value["messages"][1]["message_id"], "message-03");
        assert_eq!(
            rendered.observable_message_ids,
            vec!["message-02".to_owned(), "message-03".to_owned()]
        );
    }

    #[test]
    fn inbox_page_rejects_a_cursor_that_is_not_an_unread_message() {
        let error = inbox_page(vec![inbox_message(1, "first")], Some("message-99"))
            .expect_err("a stale cursor must not silently restart the page");
        assert!(
            error.message.starts_with("Invalid params:"),
            "must map to a schema error, got {}",
            error.message
        );
        assert!(
            error.message.contains("message-99"),
            "the rejected cursor should be echoed, got {}",
            error.message
        );
    }

    /// P2: a truncated row is a preview only. It must stay unread so the normal
    /// delivery path re-delivers the whole body, otherwise the tail of a long
    /// message is lost the moment the turn succeeds.
    #[test]
    fn truncated_messages_carry_a_note_and_are_never_acknowledged() {
        let long_content = "x".repeat(MAX_INBOX_CONTENT_CHARS + 1);
        let messages = vec![
            inbox_message(1, "short"),
            inbox_message(2, long_content),
            inbox_message(3, "also short"),
        ];

        let rendered = render(messages, None);
        assert_eq!(rendered.value["returned_count"], 3, "the preview is still returned");
        assert_eq!(
            rendered.observable_message_ids,
            vec!["message-01".to_owned(), "message-03".to_owned()],
            "only fully-returned rows may be acknowledged"
        );

        let truncated = &rendered.value["messages"][1];
        assert_eq!(truncated["message_id"], "message-02");
        assert_eq!(truncated["content_truncated"], true);
        assert!(
            truncated["content"]
                .as_str()
                .unwrap()
                .ends_with(INBOX_TRUNCATION_MARKER)
        );
        assert_eq!(truncated["note"], INBOX_TRUNCATION_NOTE);
        assert!(
            rendered.value["messages"][0].get("note").is_none(),
            "untruncated rows carry no note"
        );
    }

    #[test]
    fn wake_gate_notifies_live_teammate_owner() {
        let task = task_owned_by(Some("worker-1"), TaskStatus::Pending, vec![]);
        assert!(should_wake_task_owner(&task, "lead-1", Some(TeammateRole::Teammate)));
    }

    #[test]
    fn wake_gate_skips_unowned_self_user_and_broadcast() {
        // No owner.
        assert!(!should_wake_task_owner(
            &task_owned_by(None, TaskStatus::Pending, vec![]),
            "lead-1",
            Some(TeammateRole::Teammate)
        ));
        // Self-assignment.
        assert!(!should_wake_task_owner(
            &task_owned_by(Some("lead-1"), TaskStatus::Pending, vec![]),
            "lead-1",
            Some(TeammateRole::Teammate)
        ));
        // Fallback "user" lane and broadcast marker.
        for sentinel in ["user", "*"] {
            assert!(!should_wake_task_owner(
                &task_owned_by(Some(sentinel), TaskStatus::Pending, vec![]),
                "lead-1",
                Some(TeammateRole::Teammate)
            ));
        }
    }

    #[test]
    fn wake_gate_skips_lead_and_removed_owner() {
        let task = task_owned_by(Some("owner-1"), TaskStatus::Pending, vec![]);
        // Owner is the lead.
        assert!(!should_wake_task_owner(&task, "lead-1", Some(TeammateRole::Lead)));
        // Owner slot is unknown/removed (role could not be resolved).
        assert!(!should_wake_task_owner(&task, "lead-1", None));
    }

    #[test]
    fn wake_gate_skips_terminal_and_blocked_tasks() {
        // Terminal statuses are not actionable.
        for status in [TaskStatus::Completed, TaskStatus::Deleted] {
            assert!(!should_wake_task_owner(
                &task_owned_by(Some("worker-1"), status, vec![]),
                "lead-1",
                Some(TeammateRole::Teammate)
            ));
        }
        // Still gated by an outstanding dependency → wake later on unblock.
        assert!(!should_wake_task_owner(
            &task_owned_by(Some("worker-1"), TaskStatus::Pending, vec!["tk0".into()]),
            "lead-1",
            Some(TeammateRole::Teammate)
        ));
    }

    #[test]
    fn assignment_notice_includes_subject_and_description() {
        let task = task_owned_by(Some("worker-1"), TaskStatus::Pending, vec![]);
        let notice = format_task_assignment_notice(&task);
        assert!(notice.contains("#tk1"));
        assert!(notice.contains("Build"));
        assert!(notice.contains("Do the thing"));
    }

    #[test]
    fn assignment_notice_omits_empty_description() {
        let mut task = task_owned_by(Some("worker-1"), TaskStatus::Pending, vec![]);
        task.description = None;
        let notice = format_task_assignment_notice(&task);
        assert!(notice.contains("Build"));
        assert!(!notice.contains("\n\n"));
    }

    #[test]
    fn build_send_message_queued_response_serializes_json_contract() {
        let response = build_send_message_queued_response(vec![AgentMessageQueueResult {
            team_run_id: Some("run-1".into()),
            target: TeamSlotWorkPayload {
                active_turn_backlog: None,
                active_turn_activity: None,
                last_turn_end: None,
                slot_id: "worker-1".into(),
                role: TeamRunTargetRole::Teammate,
                state: TeamSlotWorkState::Queued,
                queued_foreground_count: 0,
                queued_background_count: 1,
                active_turn_id: None,
                active_turn_started_at_ms: None,
                active_turn_elapsed_ms: None,
                active_turn_slow: None,
                active_turn_slow_threshold_ms: None,
                blocked_reason: None,
                team_run_id: Some("run-1".into()),
            },
        }])
        .unwrap();

        let text = serde_json::to_string(&response).unwrap();
        let payload: serde_json::Value = serde_json::from_str(&text).expect("team_send_message result must be JSON");
        assert_eq!(payload["team_run_id"], "run-1");
        assert_eq!(payload["target"]["slot_id"], "worker-1");
        assert_eq!(payload["target"]["state"], "queued");
        assert_eq!(payload["target"]["queued_background_count"], 1);
    }

    /// Non-Lead callers are rejected at the dispatch layer with the
    /// "Only Lead ..." phrasing. Service weak is never upgraded because
    /// the early role gate short-circuits.
    #[tokio::test]
    async fn exec_spawn_agent_rejects_non_lead() {
        let service: Weak<TeamSessionService> = Weak::new();
        let args = json!({ "name": "Helper", "agent_type": "claude" });
        let result = exec_spawn_agent(&args, &service, TeammateRole::Teammate, None).await;
        let err = result.expect_err("non-Lead caller must be rejected");
        assert!(
            err.message.contains("Only Lead"),
            "error must keep legacy 'Only Lead' phrasing, got {err:?}"
        );
    }

    /// Malformed JSON body is rejected before the service is consulted.
    #[tokio::test]
    async fn exec_spawn_agent_rejects_malformed_args() {
        let service: Weak<TeamSessionService> = Weak::new();
        // Wrong `name` type so serde fails before any service lookup.
        let args = json!({ "assistant_id": "word-creator", "name": 42 });
        let result = exec_spawn_agent(&args, &service, TeammateRole::Lead, None).await;
        let err = result.expect_err("malformed args must be rejected");
        assert!(
            err.message.contains("Invalid params"),
            "must surface Invalid params for JSON deserialize failure, got {err:?}"
        );
    }

    /// Lead caller with a well-formed request but no live service (Weak
    /// cannot upgrade) surfaces the service-unavailable error rather than
    /// silently returning a fake success. This is the path exercised in
    /// tests where the MCP server is spun up without a real
    /// `TeamSessionService` — in production the Weak always upgrades.
    #[tokio::test]
    async fn exec_spawn_agent_reports_service_unavailable_when_weak_dead() {
        let service: Weak<TeamSessionService> = Weak::new();
        let args = json!({
            "name": "Helper",
            "assistant_id": "word-creator"
        });
        let result = exec_spawn_agent(&args, &service, TeammateRole::Lead, None).await;
        let err = result.expect_err("dead Weak<TeamSessionService> must not succeed");
        assert!(
            err.message.contains("Team service not available"),
            "dead service weak must surface the unavailable message, got {err:?}"
        );
    }

    #[tokio::test]
    async fn exec_spawn_agent_rejects_model_override() {
        let service: Weak<TeamSessionService> = Weak::new();
        let args = json!({
            "name": "Helper",
            "assistant_id": "word-creator",
            "model": "claude-sonnet-4"
        });
        let result = exec_spawn_agent(&args, &service, TeammateRole::Lead, None).await;
        let err = result.expect_err("model override must be rejected before service lookup");
        assert!(
            err.message.contains("model is no longer accepted"),
            "expected explicit model rejection, got {err:?}"
        );
    }

    #[tokio::test]
    async fn exec_spawn_agent_rejects_legacy_backend_alias() {
        let service: Weak<TeamSessionService> = Weak::new();
        let args = json!({ "name": "Helper", "backend": "claude" });
        let result = exec_spawn_agent(&args, &service, TeammateRole::Lead, None).await;
        let err = result.expect_err("legacy backend alias must be rejected");
        assert!(
            err.message.contains("backend is no longer accepted"),
            "expected explicit backend alias rejection, got {err:?}"
        );
        assert_eq!(err.domain_code, Some("TEAM_ASSISTANT_FIELD_UNSUPPORTED"));
    }

    #[tokio::test]
    async fn exec_spawn_agent_rejects_legacy_agent_type_alias() {
        let service: Weak<TeamSessionService> = Weak::new();
        let args = json!({ "name": "Helper", "agent_type": "claude" });
        let result = exec_spawn_agent(&args, &service, TeammateRole::Lead, None).await;
        let err = result.expect_err("legacy agent_type alias must be rejected");
        assert!(
            err.message.contains("agent_type is no longer accepted"),
            "expected explicit agent_type rejection, got {err:?}"
        );
        assert_eq!(err.domain_code, Some("TEAM_ASSISTANT_FIELD_UNSUPPORTED"));
    }

    #[tokio::test]
    async fn exec_spawn_agent_requires_assistant_identity() {
        let service: Weak<TeamSessionService> = Weak::new();
        let args = json!({ "name": "Helper" });
        let result = exec_spawn_agent(&args, &service, TeammateRole::Lead, None).await;
        let err = result.expect_err("assistant_id must now be required");
        assert!(
            err.message.contains("Missing required field: assistant_id"),
            "expected assistant_id requirement, got {err:?}"
        );
        assert_eq!(err.domain_code, Some("TEAM_ASSISTANT_ID_REQUIRED"));
    }

    #[tokio::test]
    async fn exec_list_assistants_reports_service_unavailable_when_weak_dead() {
        let service: Weak<TeamSessionService> = Weak::new();
        let result = exec_list_assistants(&json!({}), &service, "team-1").await;
        let err = result.expect_err("dead service should be surfaced");
        assert!(
            err.message.contains("Team service not available"),
            "expected service unavailable error, got {err:?}"
        );
        assert_eq!(err.domain_code, Some("TEAM_SERVICE_UNAVAILABLE"));
    }
}
