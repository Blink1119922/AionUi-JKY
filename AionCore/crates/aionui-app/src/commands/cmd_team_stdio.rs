//! `aioncore mcp-team-stdio` subcommand: MCP stdio server for team tools.
//!
//! Uses the `rmcp` crate (Rust MCP SDK) for protocol handling. Tool calls are
//! forwarded to the TeamMcpServer TCP listener via 4-byte big-endian
//! length-prefixed JSON frames. Tools are registered properly through rmcp
//! rather than proxied transparently, so the agent always sees a spec-shaped
//! `tools/list` regardless of the internal TCP representation.
//!
//! Each tool call opens a fresh TCP connection, sends an `initialize` frame
//! (injecting auth_token + slot_id), then sends the `tools/call` frame, reads
//! the response, and closes the connection (one-shot mode).

// ToolForwardError carries two Option<serde_json::Value> payloads; Value grew
// past clippy's Err-size threshold when the ACP SDK 2.0 upgrade unified the
// workspace onto serde_json's preserve_order feature. These are one-shot CLI
// error paths, so the size is accepted over restructuring the error type.
#![allow(clippy::result_large_err)]

use std::process::ExitCode;
use std::time::Duration;
use tokio::time::timeout;

use crate::commands::error::{CliBoundaryCode, CliBoundaryError, missing_env, parse_required_port};
use aionui_api_types::TeamMcpStdioConfig;
use aionui_team::mcp::protocol::{read_frame, write_frame};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ClientJsonRpcMessage, ClientRequest, Content, EmptyResult, ErrorCode, ErrorData, ListToolsResult,
    ServerJsonRpcMessage, ServerResult, Tool,
};
use rmcp::service::{ServerInitializeError, ServiceExt};
use rmcp::transport::{Transport, async_rw::AsyncRwTransport};
use rmcp::{RoleServer, schemars, tool, tool_router, transport};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;

const SUBCOMMAND: &str = "mcp-team-stdio";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const CALL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(65);
const CALL_TIMEOUT_MESSAGE: &str = "Team MCP call timed out; outcome unknown. Check state before retrying any write.";
const CONNECT_HOST: &str = "127.0.0.1";
const ERR_JSON_SERIALIZE: &str = "failed to serialize MCP JSON frame";
const ERR_TCP_CONNECT: &str = "failed to connect to local MCP TCP listener";
const ERR_TCP_WRITE: &str = "failed to write MCP frame to TCP listener";
const ERR_TCP_READ: &str = "failed to read MCP frame from TCP listener";
const ERR_TOOL_REMOTE: &str = "local team tool returned an error";
const ERR_TOOL_RESPONSE_UNEXPECTED: &str = "unexpected local team tool response";

/// # Safety
/// Must run on the CLI main thread before any other threads are started.
pub unsafe fn run_team_stdio() -> ExitCode {
    // SAFETY: this is the pre-runtime subcommand branch of run_main.
    let env = match unsafe { TeamStdioEnv::from_env() } {
        Ok(env) => env,
        Err(err) => {
            eprintln!("{}", err.stderr_line());
            return err.exit_code();
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(_) => {
            let err = CliBoundaryError::new(
                CliBoundaryCode::CliRuntimeInitFailed,
                SUBCOMMAND,
                "failed to initialize async runtime",
            );
            eprintln!("{}", err.stderr_line());
            return err.exit_code();
        }
    };
    runtime.block_on(serve(env))
}

async fn serve(env: TeamStdioEnv) -> ExitCode {
    let server = match env.claim().await {
        Ok(server) => server,
        Err(err) => {
            eprintln!("{}", err.stderr_line());
            return err.exit_code();
        }
    };

    let initialized = match TeamStdioTransport::prepare().await {
        Ok(transport) => server.serve(transport).await,
        Err(error) => Err(error),
    };
    match initialized {
        Ok(peer) => {
            if let Err(_e) = peer.waiting().await {
                let err = CliBoundaryError::new(
                    CliBoundaryCode::McpSessionEndedWithError,
                    SUBCOMMAND,
                    "MCP stdio session ended with an error",
                );
                eprintln!("{}", err.stderr_line());
                err.exit_code()
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(error) => {
            let err = CliBoundaryError::new(
                CliBoundaryCode::McpStdioServeFailed,
                SUBCOMMAND,
                "failed to start MCP stdio server",
            );
            // Match only variants because the error can contain the peer's request.
            let category = match error {
                ServerInitializeError::ExpectedInitializeRequest(_) => "expected_initialize_request",
                ServerInitializeError::ConnectionClosed(_) => "initialize_read_closed",
                ServerInitializeError::TransportError { .. } => "initialize_response_write_failed",
                _ => "initialize_other",
            };
            eprintln!("{}", err.stderr_line());
            eprintln!("MCP_STDIO_DIAGNOSTIC stage=initialize category={category}");
            err.exit_code()
        }
    }
}

// rmcp 1.7 cancels RequestContext.ct but still sends the handler result.
// This private error lets the transport discard exactly that completion.
const CANCELLED: ErrorCode = ErrorCode(-32800);

type StdioTransport = AsyncRwTransport<RoleServer, tokio::io::Stdin, tokio::io::Stdout>;

struct TeamStdioTransport {
    inner: StdioTransport,
    first_message: Option<ClientJsonRpcMessage>,
}

impl TeamStdioTransport {
    async fn prepare() -> Result<Self, ServerInitializeError> {
        let (input, output) = transport::io::stdio();
        let mut inner = AsyncRwTransport::new_server(input, output);
        loop {
            let message = inner
                .receive()
                .await
                .ok_or_else(|| ServerInitializeError::ConnectionClosed("initialize request".into()))?;
            let response = match &message {
                ClientJsonRpcMessage::Request(frame) if frame.request.method() == "server/discover" => {
                    ServerJsonRpcMessage::error(
                        ErrorData::new(ErrorCode::METHOD_NOT_FOUND, "Method not found", None),
                        Some(frame.id.clone()),
                    )
                }
                ClientJsonRpcMessage::Request(frame) if matches!(frame.request, ClientRequest::PingRequest(_)) => {
                    ServerJsonRpcMessage::response(ServerResult::EmptyResult(EmptyResult {}), frame.id.clone())
                }
                _ => {
                    // Hand off the same decoder and its unread bytes to rmcp.
                    return Ok(Self {
                        inner,
                        first_message: Some(message),
                    });
                }
            };
            inner.send(response).await.map_err(|error| {
                ServerInitializeError::transport::<StdioTransport>(error, "sending pre-init response")
            })?;
        }
    }
}

impl Transport<RoleServer> for TeamStdioTransport {
    type Error = std::io::Error;

    fn send(&mut self, item: ServerJsonRpcMessage) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let cancelled = matches!(&item, ServerJsonRpcMessage::Error(frame) if frame.error.code == CANCELLED);
        let send = (!cancelled).then(|| self.inner.send(item));
        async move {
            match send {
                Some(send) => send.await,
                None => Ok(()),
            }
        }
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        if let Some(message) = self.first_message.take() {
            return Some(message);
        }
        self.inner.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
    }
}

struct TeamStdioEnv {
    port: u16,
    credential: StartupCredential,
    slot_id: String,
}

enum StartupCredential {
    Bearer(String),
    Claim(String),
}

impl std::fmt::Debug for TeamStdioEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeamStdioEnv")
            .field("port", &self.port)
            .field("credential", &"<redacted>")
            .field("slot_id", &self.slot_id)
            .finish()
    }
}

impl TeamStdioEnv {
    /// Only called at process startup, before the Tokio runtime or any other thread.
    unsafe fn from_env() -> Result<Self, CliBoundaryError> {
        let token = std::env::var(TeamMcpStdioConfig::ENV_TOKEN)
            .ok()
            .filter(|value| !value.is_empty());
        let ticket = std::env::var(TeamMcpStdioConfig::ENV_CLAIM_TICKET)
            .ok()
            .filter(|value| !value.is_empty());
        // SAFETY: the launcher calls this before constructing a runtime.
        unsafe {
            std::env::remove_var(TeamMcpStdioConfig::ENV_TOKEN);
            std::env::remove_var(TeamMcpStdioConfig::ENV_CLAIM_TICKET);
        }
        let credential = ticket
            .map(StartupCredential::Claim)
            .or_else(|| token.map(StartupCredential::Bearer))
            .ok_or_else(|| missing_env(SUBCOMMAND, TeamMcpStdioConfig::ENV_TOKEN))?;
        let port_raw = std::env::var(TeamMcpStdioConfig::ENV_PORT)
            .map_err(|_| missing_env(SUBCOMMAND, TeamMcpStdioConfig::ENV_PORT))?;
        let slot_id = std::env::var(TeamMcpStdioConfig::ENV_SLOT_ID)
            .map_err(|_| missing_env(SUBCOMMAND, TeamMcpStdioConfig::ENV_SLOT_ID))?;
        Ok(Self {
            port: parse_required_port(SUBCOMMAND, TeamMcpStdioConfig::ENV_PORT, &port_raw)?,
            credential,
            slot_id,
        })
    }

    #[cfg(test)]
    fn from_values(
        port_raw: &str,
        token: impl Into<String>,
        slot_id: impl Into<String>,
    ) -> Result<Self, CliBoundaryError> {
        Ok(Self {
            port: parse_required_port(SUBCOMMAND, TeamMcpStdioConfig::ENV_PORT, port_raw)?,
            credential: StartupCredential::Bearer(token.into()),
            slot_id: slot_id.into(),
        })
    }

    async fn claim(self) -> Result<TeamStdioServer, CliBoundaryError> {
        let token = match self.credential {
            StartupCredential::Bearer(token) => token,
            StartupCredential::Claim(ticket) => tokio::time::timeout(
                std::time::Duration::from_secs(5),
                claim_seat(self.port, &self.slot_id, &ticket),
            )
            .await
            .map_err(|_| {
                CliBoundaryError::new(
                    CliBoundaryCode::McpStdioServeFailed,
                    SUBCOMMAND,
                    "Team MCP credential claim timed out",
                )
            })?
            .ok_or_else(|| {
                CliBoundaryError::new(
                    CliBoundaryCode::McpStdioServeFailed,
                    SUBCOMMAND,
                    "Team MCP credential claim rejected",
                )
            })?,
        };
        Ok(TeamStdioServer {
            port: self.port,
            token,
            slot_id: self.slot_id,
        })
    }
}

async fn claim_seat(port: u16, slot_id: &str, ticket: &str) -> Option<String> {
    let mut stream = TcpStream::connect((CONNECT_HOST, port)).await.ok()?;
    let request = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "mcp/claim_stdio_credential",
        "params": { "slot_id": slot_id, "claim_ticket": ticket },
    }))
    .ok()?;
    write_frame(&mut stream, &request).await.ok()?;
    let frame = read_frame(&mut stream).await.ok()?;
    let response: serde_json::Value = serde_json::from_slice(&frame).ok()?;
    response["result"]["token"].as_str().map(ToOwned::to_owned)
}

// ---------------------------------------------------------------------------
// Server struct
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TeamStdioServer {
    port: u16,
    token: String,
    slot_id: String,
}

// ---------------------------------------------------------------------------
// Parameter types
// ---------------------------------------------------------------------------

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadMessagesParams {
    /// Resume after this message_id; use the next_since_message_id from the previous page.
    #[serde(default)]
    since_message_id: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct SendMessageParams {
    /// Target agent slot_id or "*" for broadcast.
    to: String,
    /// Message content.
    message: String,
    /// Absolute attachment paths to forward to the target agent.
    #[serde(default)]
    files: Vec<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct InterruptAgentParams {
    /// Exact teammate slot_id; wildcard is not supported.
    slot_id: String,
    /// Replacement instruction delivered after interruption.
    message: String,
    /// Absolute attachment paths to forward to the target agent.
    #[serde(default)]
    files: Vec<String>,
    /// Optional interruption reason.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct SpawnAgentParams {
    /// Agent display name.
    name: String,
    /// Assistant identifier from the available assistants catalog.
    #[serde(default)]
    assistant_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaskReviewParams {
    #[serde(default, alias = "ofTasks")]
    of_tasks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "externalRunIds")]
    external_run_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaskCreateParams {
    /// Task subject.
    subject: String,
    /// Task description.
    #[serde(default)]
    description: Option<String>,
    /// Owning agent slot_id.
    #[serde(default)]
    owner: Option<String>,
    /// Task IDs this task depends on.
    #[serde(default)]
    blocked_by: Option<Vec<String>>,
    /// Implementation sources for an independent code review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review: Option<TaskReviewParams>,
}

impl TaskCreateParams {
    fn into_json(self) -> serde_json::Value {
        serde_json::json!(self)
    }
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaskUpdateParams {
    /// Task ID to update.
    task_id: String,
    /// New status: pending, in_progress, completed, deleted.
    #[serde(default)]
    status: Option<String>,
    /// New description.
    #[serde(default)]
    description: Option<String>,
    /// New owning agent slot_id.
    #[serde(default)]
    owner: Option<String>,
    /// New dependency list.
    #[serde(default)]
    blocked_by: Option<Vec<String>>,
    /// Implementation sources for an independent code review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review: Option<TaskReviewParams>,
}

impl TaskUpdateParams {
    fn into_json(self) -> serde_json::Value {
        serde_json::json!(self)
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
enum TaskListStatusParam {
    Single(String),
    Many(Vec<String>),
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaskListParams {
    /// Return only tasks owned by this exact agent slot_id.
    #[serde(default)]
    owner: Option<String>,
    /// Return only tasks with the requested status or statuses.
    #[serde(default)]
    status: Option<TaskListStatusParam>,
    /// Include deleted tasks when status is omitted. Defaults server-side to true.
    #[serde(default)]
    include_deleted: Option<bool>,
    /// Maximum number of returned tasks. The TCP server validates and clamps.
    #[serde(default)]
    limit: Option<i64>,
    /// When true, omit task description to keep output compact.
    #[serde(default)]
    brief: Option<bool>,
}

impl TaskListParams {
    fn into_json(self) -> serde_json::Value {
        let status = match self.status {
            Some(TaskListStatusParam::Single(value)) => serde_json::json!(value),
            Some(TaskListStatusParam::Many(values)) => serde_json::json!(values),
            None => serde_json::Value::Null,
        };
        let mut args = serde_json::json!({
            "owner": self.owner,
            "status": status,
            "include_deleted": self.include_deleted,
            "limit": self.limit,
            "brief": self.brief,
        });
        args.as_object_mut()
            .expect("task list params must serialize to object")
            .retain(|_, value| !value.is_null());
        args
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
struct RenameAgentParams {
    /// Agent slot_id to rename.
    slot_id: String,
    /// New display name.
    new_name: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClearAgentContextParams {
    /// Agent slot_id whose context should be cleared.
    slot_id: String,
    /// Optional handoff file within the team's authorized workspaces.
    handoff_path: Option<String>,
    /// Optional key to retry the same reset.
    idempotency_key: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ShutdownAgentParams {
    /// Agent slot_id to shut down.
    slot_id: String,
    /// Reason for shutdown.
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct DescribeAssistantParams {
    /// The assistant ID from the "Available Assistants" catalog.
    assistant_id: String,
    /// Locale for the description (e.g. "en", "zh"). Default when omitted.
    #[serde(default)]
    locale: Option<String>,
}

// ---------------------------------------------------------------------------
// Tool router
// ---------------------------------------------------------------------------

#[tool_router]
impl TeamStdioServer {
    #[tool(
        name = "team_read_messages",
        description = "Peek at your own unread team mailbox messages. Returns at most the oldest 50 unread messages in FIFO order, each with a message_id. When has_more is true, call again with since_message_id set to the returned next_since_message_id to read the following page. Messages returned in full are marked read only if the current turn completes successfully; failed or cancelled turns preserve them for retry. A message with content_truncated=true is a preview only: it stays unread and is redelivered in full on a later turn, so do not act on it yet."
    )]
    async fn read_messages(&self, Parameters(params): Parameters<ReadMessagesParams>) -> CallToolResult {
        let mut arguments = serde_json::Map::new();
        if let Some(since_message_id) = params.since_message_id {
            arguments.insert("since_message_id".into(), serde_json::Value::String(since_message_id));
        }
        self.forward_to_tcp("team_read_messages", &serde_json::Value::Object(arguments))
            .await
    }

    #[tool(
        name = "team_send_message",
        description = "Send a message to a teammate or broadcast to all (to=\"*\"). When delegating work that depends on user attachments, forward their absolute paths in files."
    )]
    async fn send_message(&self, Parameters(params): Parameters<SendMessageParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_send_message",
            &serde_json::json!({
                "to": params.to,
                "message": params.message,
                "files": params.files,
            }),
        )
        .await
    }

    #[tool(
        name = "team_interrupt_agent",
        description = "Immediately stop a teammate's active turn and durably deliver a replacement instruction as its next highest-priority message."
    )]
    async fn interrupt_agent(&self, Parameters(params): Parameters<InterruptAgentParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_interrupt_agent",
            &serde_json::json!({
                "slot_id": params.slot_id,
                "message": params.message,
                "files": params.files,
                "reason": params.reason,
            }),
        )
        .await
    }

    #[tool(
        name = "team_spawn_agent",
        description = "Create a new teammate agent to join the team.\n\nUse this only when one of the following is true:\n- The user explicitly approved the proposed teammate lineup in a previous message\n- The user explicitly instructed you to create a specific teammate immediately\n\nBefore calling this tool in the normal planning flow:\n- Start with one short sentence explaining why additional teammates would help\n- Tell the user which teammate(s) you recommend\n- Present the proposal as a table with: name, responsibility, and recommended assistant\n- Include each teammate's responsibility and recommended assistant\n- Ask whether to create them as proposed or change any names, responsibilities, or assistant choices\n- In that approval question, remind the user that they can later ask you to replace or adjust any teammate if the lineup is not working well\n- Do NOT call this tool in that same turn; wait for explicit approval in a later user message\n\nWhen calling this tool, always provide assistant_id from the available assistants catalog.\nDo not provide a model. The new teammate uses the selected assistant's configured/default model; users can adjust models from the UI model selector.\n\nThe new agent will be created and added to the team. You can then assign tasks and send messages to it."
    )]
    async fn spawn_agent(&self, Parameters(params): Parameters<SpawnAgentParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_spawn_agent",
            &serde_json::json!({
                "name": params.name,
                "assistant_id": params.assistant_id,
            }),
        )
        .await
    }

    #[tool(name = "team_task_create", description = "Create a new task on the team task board.")]
    async fn task_create(&self, Parameters(params): Parameters<TaskCreateParams>) -> CallToolResult {
        self.forward_to_tcp("team_task_create", &params.into_json()).await
    }

    #[tool(
        name = "team_task_update",
        description = "Update an existing task on the team task board."
    )]
    async fn task_update(&self, Parameters(params): Parameters<TaskUpdateParams>) -> CallToolResult {
        self.forward_to_tcp("team_task_update", &params.into_json()).await
    }

    #[tool(
        name = "team_task_list",
        description = "List tasks on the team task board with creation and update timestamps in Unix milliseconds. Pass {} for the full board, use owner/status/include_deleted/limit for filtered views, or set brief to true to omit descriptions."
    )]
    async fn task_list(&self, Parameters(params): Parameters<TaskListParams>) -> CallToolResult {
        self.forward_to_tcp("team_task_list", &params.into_json()).await
    }

    #[tool(
        name = "team_members",
        description = "List all team members with their roles and current status."
    )]
    async fn members(&self) -> CallToolResult {
        self.forward_to_tcp("team_members", &serde_json::json!({})).await
    }

    #[tool(name = "team_rename_agent", description = "Rename a team member. Lead or Deputy.")]
    async fn rename_agent(&self, Parameters(params): Parameters<RenameAgentParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_rename_agent",
            &serde_json::json!({ "slot_id": params.slot_id, "new_name": params.new_name }),
        )
        .await
    }

    #[tool(
        name = "team_clear_agent_context",
        description = "Start a fresh backend context for a teammate while preserving team membership, settings, visible chat history, tasks, files, and unread mailbox messages. Lead or Deputy."
    )]
    async fn clear_agent_context(&self, Parameters(params): Parameters<ClearAgentContextParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_clear_agent_context",
            &serde_json::json!({
                "slot_id": params.slot_id,
                "handoff_path": params.handoff_path,
                "idempotency_key": params.idempotency_key,
            }),
        )
        .await
    }

    #[tool(
        name = "team_retry_agent_handoff",
        description = "Retry a pending teammate handoff on the same new backend session. Lead or Deputy."
    )]
    async fn retry_agent_handoff(&self, Parameters(params): Parameters<ClearAgentContextParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_retry_agent_handoff",
            &serde_json::json!({
                "slot_id": params.slot_id,
                "handoff_path": params.handoff_path,
                "idempotency_key": params.idempotency_key,
            }),
        )
        .await
    }

    #[tool(
        name = "team_shutdown_agent",
        description = "Initiate shutdown of a teammate. Lead only. Sends a shutdown_request to the target agent."
    )]
    async fn shutdown_agent(&self, Parameters(params): Parameters<ShutdownAgentParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_shutdown_agent",
            &serde_json::json!({ "slot_id": params.slot_id, "reason": params.reason }),
        )
        .await
    }

    #[tool(
        name = "team_list_assistants",
        description = "List the assistants available for team spawning. Returns the real assistant catalog with real assistant_id values, names, backends, descriptions, and skills.\n\nUse this before team_spawn_agent when you need the exact assistant_id for a teammate. Do NOT guess from backend names like claude/codex/gemini — only use assistant_id values returned here."
    )]
    async fn list_assistants(&self) -> CallToolResult {
        self.forward_to_tcp("team_list_assistants", &serde_json::json!({}))
            .await
    }

    #[tool(
        name = "team_describe_assistant",
        description = "Get detailed information about an assistant before spawning it as a teammate.\n\nReturns the assistant's full description, enabled skills, and example tasks so you can\njudge whether it fits the user's request. Use this when two or more assistants look\nrelevant from the one-line catalog in your system prompt.\n\nUse team_list_assistants to find candidate assistant_id values.\nAfter confirming a match, call team_spawn_agent with the same assistant_id."
    )]
    async fn describe_assistant(&self, Parameters(params): Parameters<DescribeAssistantParams>) -> CallToolResult {
        self.forward_to_tcp(
            "team_describe_assistant",
            &serde_json::json!({ "assistant_id": params.assistant_id, "locale": params.locale }),
        )
        .await
    }
}

#[rmcp::tool_handler(router = Self::tool_router())]
impl rmcp::ServerHandler for TeamStdioServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let cancelled = context.ct.clone();
        let call = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let router = Self::tool_router();
        tokio::select! {
            biased;
            _ = cancelled.cancelled() => Err(ErrorData::new(CANCELLED, "Cancelled", None)),
            result = router.call(call) => result,
        }
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let tools = tokio::select! {
            biased;
            _ = context.ct.cancelled() => return Err(ErrorData::new(CANCELLED, "Cancelled", None)),
            result = self.list_tools_from_tcp() => result,
        }
        .map_err(|err| {
            let message = match err {
                ToolForwardError::Tool { message, .. } => message,
                _ => "failed to list local team tools",
            };
            rmcp::ErrorData::internal_error(message, None)
        })?;
        Ok(ListToolsResult::with_all_items(tools))
    }
}

// ---------------------------------------------------------------------------
// TCP forwarding
// ---------------------------------------------------------------------------

impl TeamStdioServer {
    /// One-shot TCP forward: connect → initialize (with auth) → tools/call → read response → close.
    async fn forward_to_tcp(&self, tool_name: &str, args: &serde_json::Value) -> CallToolResult {
        match self.do_forward(tool_name, args).await {
            Ok(result) => tool_success(result),
            Err(ToolForwardError::Boundary(err)) => {
                eprintln!("{}", err.stderr_line());
                tool_error(err.code(), tool_error_message(err.code()), None, None)
            }
            Err(ToolForwardError::Tool {
                code,
                message,
                upstream_code,
                domain_code,
            }) => tool_error(code, message, upstream_code, domain_code),
        }
    }

    async fn do_forward(&self, tool_name: &str, args: &serde_json::Value) -> Result<String, ToolForwardError> {
        let mut stream = self.connect_initialized().await?;
        let response = exchange(
            &mut stream,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": tool_name, "arguments": args }
            }),
            CALL_RESPONSE_TIMEOUT,
        )
        .await?;
        parse_tool_response(&String::from_utf8_lossy(&response))
    }

    async fn list_tools_from_tcp(&self) -> Result<Vec<Tool>, ToolForwardError> {
        let mut stream = self.connect_initialized().await?;
        let response = exchange(
            &mut stream,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/list",
            }),
            IO_TIMEOUT,
        )
        .await?;
        parse_tools_list_response(&String::from_utf8_lossy(&response))
    }

    // A one-shot connection scopes request IDs and disconnect cancellation to this
    // call and forces a fresh seat check after credential rotation.
    async fn connect_initialized(&self) -> Result<TcpStream, ToolForwardError> {
        let mut stream = timeout(IO_TIMEOUT, TcpStream::connect((CONNECT_HOST, self.port)))
            .await
            .map_err(|_| timed_out(CliBoundaryCode::McpTcpConnectFailed, "Team MCP TCP connect timed out"))?
            .map_err(|_| tcp_connect_error(self.port))?;
        stream.set_nodelay(true).ok();
        let init = exchange(
            &mut stream,
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "auth_token": self.token, "slot_id": self.slot_id }
            }),
            IO_TIMEOUT,
        )
        .await?;
        parse_json_rpc_success(&String::from_utf8_lossy(&init))?;
        Ok(stream)
    }
}

fn timed_out(code: CliBoundaryCode, message: &'static str) -> ToolForwardError {
    ToolForwardError::Tool {
        code,
        message,
        upstream_code: None,
        domain_code: Some("MCP_TIMEOUT".into()),
    }
}

async fn exchange(
    stream: &mut TcpStream,
    frame: serde_json::Value,
    response_timeout: Duration,
) -> Result<Vec<u8>, ToolForwardError> {
    let bytes = serde_json::to_vec(&frame).map_err(|_| json_serialize_error())?;
    timeout(IO_TIMEOUT, write_frame(stream, &bytes))
        .await
        .map_err(|_| {
            timed_out(
                CliBoundaryCode::McpTcpWriteFailed,
                "Team MCP TCP write timed out. Check state before retrying any write.",
            )
        })?
        .map_err(|_| tcp_write_error())?;
    Ok(timeout(response_timeout, read_frame(stream))
        .await
        .map_err(|_| {
            timed_out(
                CliBoundaryCode::McpTcpReadFailed,
                "Team MCP TCP read timed out. Check state before retrying any write.",
            )
        })?
        .map_err(|_| tcp_read_error())?)
}

#[derive(Debug)]
enum ToolForwardError {
    Boundary(CliBoundaryError),
    Tool {
        code: CliBoundaryCode,
        message: &'static str,
        upstream_code: Option<serde_json::Value>,
        domain_code: Option<serde_json::Value>,
    },
}

impl From<CliBoundaryError> for ToolForwardError {
    fn from(error: CliBoundaryError) -> Self {
        Self::Boundary(error)
    }
}

fn parse_tool_response(text: &str) -> Result<String, ToolForwardError> {
    let value = serde_json::from_str::<serde_json::Value>(text).map_err(|_| tool_response_unexpected())?;
    if value.pointer("/error/code").and_then(serde_json::Value::as_i64)
        == Some(aionui_team::mcp::server::CALL_TIMEOUT_CODE)
    {
        return Err(timed_out(CliBoundaryCode::McpToolRemoteError, CALL_TIMEOUT_MESSAGE));
    }
    if value.get("error").is_some() {
        return Err(remote_tool_error(
            extract_nested_code(&value, &["error", "code"]),
            extract_nested_code(&value, &["error", "data", "domainCode"])
                .or_else(|| extract_nested_code(&value, &["error", "data", "code"]))
                .or_else(|| extract_nested_code(&value, &["error", "data", "errorCode"])),
        ));
    }
    let result = value.get("result").ok_or_else(tool_response_unexpected)?;
    if let Some(result) = result.as_str() {
        return Ok(result.to_owned());
    }
    if result
        .get("isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return Err(remote_tool_error(
            extract_nested_code(result, &["structuredContent", "upstreamCode"])
                .or_else(|| extract_nested_code(result, &["upstreamCode"])),
            extract_nested_code(result, &["structuredContent", "domainCode"])
                .or_else(|| extract_nested_code(result, &["structuredContent", "details", "code"]))
                .or_else(|| extract_nested_code(result, &["structuredContent", "code"]))
                .or_else(|| extract_nested_code(result, &["structuredContent", "errorCode"]))
                .or_else(|| extract_nested_code(result, &["domainCode"]))
                .or_else(|| extract_nested_code(result, &["code"]))
                .or_else(|| extract_nested_code(result, &["errorCode"])),
        ));
    }
    if let Some(content) = result.get("content").and_then(serde_json::Value::as_array) {
        let text_parts: Vec<&str> = content
            .iter()
            .filter_map(|item| item.get("text").and_then(serde_json::Value::as_str))
            .collect();
        if !text_parts.is_empty() {
            return Ok(text_parts.join("\n"));
        }
    }
    Err(tool_response_unexpected().into())
}

fn parse_json_rpc_success(text: &str) -> Result<serde_json::Value, ToolForwardError> {
    let value = serde_json::from_str::<serde_json::Value>(text).map_err(|_| tool_response_unexpected())?;
    if value.get("error").is_some() {
        return Err(remote_tool_error(
            extract_nested_code(&value, &["error", "code"]),
            extract_nested_code(&value, &["error", "data", "domainCode"])
                .or_else(|| extract_nested_code(&value, &["error", "data", "code"]))
                .or_else(|| extract_nested_code(&value, &["error", "data", "errorCode"])),
        ));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(tool_response_unexpected)
        .map_err(Into::into)
}

#[derive(Deserialize)]
struct RemoteToolDescriptor {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default, alias = "inputSchema")]
    input_schema: serde_json::Value,
}

fn parse_tools_list_response(text: &str) -> Result<Vec<Tool>, ToolForwardError> {
    let result = parse_json_rpc_success(text)?;
    let descriptors = serde_json::from_value::<Vec<RemoteToolDescriptor>>(
        result.get("tools").cloned().ok_or_else(tool_response_unexpected)?,
    )
    .map_err(|_| tool_response_unexpected())?;

    descriptors
        .into_iter()
        .map(|descriptor| {
            let schema = descriptor
                .input_schema
                .as_object()
                .cloned()
                .ok_or_else(tool_response_unexpected)?;
            Ok(Tool::new(descriptor.name, descriptor.description, schema))
        })
        .collect()
}

fn json_serialize_error() -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpJsonSerializeFailed, SUBCOMMAND, ERR_JSON_SERIALIZE)
}

fn tcp_connect_error(port: u16) -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpTcpConnectFailed, SUBCOMMAND, ERR_TCP_CONNECT)
        .with_field("host", CONNECT_HOST)
        .with_field("port", port.to_string())
}

fn tcp_write_error() -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpTcpWriteFailed, SUBCOMMAND, ERR_TCP_WRITE)
}

fn tcp_read_error() -> CliBoundaryError {
    CliBoundaryError::new(CliBoundaryCode::McpTcpReadFailed, SUBCOMMAND, ERR_TCP_READ)
}

fn remote_tool_error(
    upstream_code: Option<serde_json::Value>,
    domain_code: Option<serde_json::Value>,
) -> ToolForwardError {
    ToolForwardError::Tool {
        code: CliBoundaryCode::McpToolRemoteError,
        message: ERR_TOOL_REMOTE,
        upstream_code,
        domain_code,
    }
}

fn tool_response_unexpected() -> CliBoundaryError {
    CliBoundaryError::new(
        CliBoundaryCode::McpToolResponseUnexpected,
        SUBCOMMAND,
        ERR_TOOL_RESPONSE_UNEXPECTED,
    )
}

fn tool_success(text: String) -> CallToolResult {
    CallToolResult::success(vec![Content::text(text)])
}

fn tool_error(
    code: CliBoundaryCode,
    message: &'static str,
    upstream_code: Option<serde_json::Value>,
    domain_code: Option<serde_json::Value>,
) -> CallToolResult {
    let mut structured = serde_json::json!({
        "code": code.as_str(),
        "message": message,
    });
    if let Some(upstream_code) = upstream_code {
        structured["upstreamCode"] = upstream_code;
    }
    if let Some(domain_code) = domain_code {
        structured["domainCode"] = domain_code;
    }

    let mut result = CallToolResult::error(vec![Content::text(message)]);
    result.structured_content = Some(structured);
    result
}

fn extract_nested_code(value: &serde_json::Value, path: &[&str]) -> Option<serde_json::Value> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    match current {
        serde_json::Value::String(_) | serde_json::Value::Number(_) => Some(current.clone()),
        _ => None,
    }
}

fn tool_error_message(code: CliBoundaryCode) -> &'static str {
    match code {
        CliBoundaryCode::McpJsonSerializeFailed => ERR_JSON_SERIALIZE,
        CliBoundaryCode::McpTcpConnectFailed => ERR_TCP_CONNECT,
        CliBoundaryCode::McpTcpWriteFailed => ERR_TCP_WRITE,
        CliBoundaryCode::McpTcpReadFailed => ERR_TCP_READ,
        CliBoundaryCode::McpToolRemoteError => ERR_TOOL_REMOTE,
        CliBoundaryCode::McpToolResponseUnexpected => ERR_TOOL_RESPONSE_UNEXPECTED,
        _ => "team stdio tool forwarding failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::error::CliBoundaryCode;
    use serde_json::json;
    use tokio::net::TcpListener;

    fn first_text(result: &CallToolResult) -> &str {
        result.content[0].as_text().expect("text content").text.as_str()
    }

    #[test]
    fn team_stdio_env_rejects_invalid_port_with_stable_code() {
        let err = TeamStdioEnv::from_values("bad", "tok", "slot-a").unwrap_err();
        assert_eq!(err.code(), CliBoundaryCode::McpEnvInvalidPort);
        assert_eq!(err.exit_code(), std::process::ExitCode::from(2));
    }

    #[test]
    fn team_stdio_env_accepts_valid_values() {
        let env = TeamStdioEnv::from_values("12345", "tok", "slot-a").unwrap();
        assert_eq!(env.port, 12345);
        assert!(matches!(env.credential, StartupCredential::Bearer(ref value) if value == "tok"));
        assert_eq!(env.slot_id, "slot-a");
    }

    #[test]
    fn spawn_agent_params_reject_legacy_custom_agent_id_alias() {
        let parsed = serde_json::from_value::<SpawnAgentParams>(json!({
            "name": "helper",
            "custom_agent_id": "assistant-123",
        }));
        assert!(parsed.is_err(), "legacy custom_agent_id alias should be rejected");
        let err = parsed.err().unwrap();

        assert!(err.to_string().contains("unknown field"));
        assert!(err.to_string().contains("custom_agent_id"));
    }

    #[test]
    fn describe_assistant_params_reject_legacy_custom_agent_id_alias() {
        let parsed = serde_json::from_value::<DescribeAssistantParams>(json!({
            "custom_agent_id": "assistant-123",
        }));
        assert!(parsed.is_err(), "legacy custom_agent_id alias should be rejected");
        let err = parsed.err().unwrap();

        assert!(err.to_string().contains("unknown field"));
        assert!(err.to_string().contains("custom_agent_id"));
    }

    #[test]
    fn task_list_params_accept_filter_arguments() {
        let parsed = serde_json::from_value::<TaskListParams>(json!({
            "owner": "worker-1",
            "status": ["pending", "in_progress"],
            "include_deleted": false,
            "limit": 50,
            "brief": true
        }))
        .expect("task_list filters should parse");

        let forwarded = parsed.into_json();
        assert_eq!(forwarded["owner"], "worker-1");
        assert_eq!(forwarded["status"], json!(["pending", "in_progress"]));
        assert_eq!(forwarded["include_deleted"], false);
        assert_eq!(forwarded["limit"], 50);
        assert_eq!(forwarded["brief"], true);
    }

    #[test]
    fn task_list_params_reject_unknown_fields() {
        let parsed = serde_json::from_value::<TaskListParams>(json!({
            "slot_id": "worker-1"
        }));
        assert!(parsed.is_err());
        assert!(parsed.unwrap_err().to_string().contains("unknown field"));
    }

    #[test]
    fn team_stdio_task_list_schema_exposes_filters() {
        let router = TeamStdioServer::tool_router();
        let tools = router.list_all();
        let task_list = tools
            .iter()
            .find(|tool| tool.name == "team_task_list")
            .expect("team_task_list tool missing");
        let properties = task_list.input_schema["properties"].as_object().unwrap();
        assert!(properties.contains_key("owner"));
        assert!(properties.contains_key("status"));
        assert!(properties.contains_key("include_deleted"));
        assert!(properties.contains_key("limit"));
        assert!(properties.contains_key("brief"));
    }

    #[test]
    fn team_stdio_router_exposes_team_list_assistants() {
        let router = TeamStdioServer::tool_router();
        let tools = router.list_all();
        let team_list_assistants = tools
            .iter()
            .find(|tool| tool.name == "team_list_assistants")
            .expect("team_list_assistants tool missing");
        let properties = team_list_assistants.input_schema["properties"].as_object().unwrap();
        assert!(
            properties.is_empty(),
            "team_list_assistants should not accept arguments"
        );
    }

    #[test]
    fn team_stdio_descriptions_match_prompt_registry() {
        let router = TeamStdioServer::tool_router();
        let tools = router.list_all();
        assert_eq!(tools.len(), 14, "stdio must expose the complete shared registry");
        let mut actual_names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        actual_names.sort_unstable();
        let mut expected_names: Vec<_> = aionui_team_prompts::tools::team_tool_specs()
            .iter()
            .map(|spec| spec.name)
            .collect();
        expected_names.sort_unstable();
        assert_eq!(actual_names, expected_names, "stdio tool registry drift");

        for spec in aionui_team_prompts::tools::team_tool_specs() {
            let tool = tools
                .iter()
                .find(|tool| tool.name == spec.name)
                .unwrap_or_else(|| panic!("missing tool {}", spec.name));
            let description = tool
                .description
                .as_ref()
                .unwrap_or_else(|| panic!("missing description for {}", spec.name));
            assert_eq!(
                description.as_ref(),
                spec.description,
                "description drift for {}",
                spec.name
            );
        }
    }

    #[test]
    fn team_stdio_input_properties_match_shared_registry() {
        use std::collections::BTreeSet;

        let tools = TeamStdioServer::tool_router().list_all();
        let specs = aionui_api_types::team_tool_descriptors();
        assert_eq!(specs.len(), 14);
        assert_eq!(tools.len(), specs.len());
        for spec in specs {
            let tool = tools.iter().find(|t| t.name == spec.name).unwrap();
            let schema = json!(tool.input_schema);
            let properties = schema["properties"].as_object().unwrap();
            let expected = spec.input_schema["properties"].as_object().unwrap();
            assert_eq!(
                properties.keys().collect::<BTreeSet<_>>(),
                expected.keys().collect::<BTreeSet<_>>(),
                "input property drift for {}",
                spec.name
            );
            if matches!(spec.name.as_str(), "team_task_create" | "team_task_update") {
                let review = &properties["review"];
                let review = review.pointer("/anyOf/0").unwrap_or(review);
                let review = match review["$ref"].as_str() {
                    Some(path) => schema.pointer(path.strip_prefix('#').unwrap()).unwrap(),
                    None => review,
                };
                for key in ["of_tasks", "external_run_ids"] {
                    assert!(review["properties"].get(key).is_some(), "{}: {schema}", spec.name);
                }
            }
        }
    }

    #[test]
    fn task_writes_forward_canonical_review_only_when_supplied() {
        let canonical = json!({"of_tasks":["t1"], "external_run_ids":["run-1"]});
        for (review, expected) in [
            (canonical.clone(), canonical.clone()),
            (json!({"ofTasks":["t1"], "externalRunIds":["run-1"]}), canonical),
            (
                json!({"ofTasks":["t1"], "external_run_ids":[]}),
                json!({"of_tasks":["t1"]}),
            ),
            (
                json!({"externalRunIds":["run-1"]}),
                json!({"of_tasks":[], "external_run_ids":["run-1"]}),
            ),
        ] {
            let create: TaskCreateParams = serde_json::from_value(json!({"subject":"check","review":review})).unwrap();
            let update: TaskUpdateParams = serde_json::from_value(json!({"task_id":"r1","review":review})).unwrap();
            assert_eq!(create.into_json()["review"], expected);
            assert_eq!(update.into_json()["review"], expected);
        }

        let create: TaskCreateParams = serde_json::from_value(json!({"subject":"ordinary"})).unwrap();
        let update: TaskUpdateParams = serde_json::from_value(json!({"task_id":"t1"})).unwrap();
        assert!(create.into_json().get("review").is_none());
        assert!(update.into_json().get("review").is_none());
    }

    #[test]
    fn task_writes_reject_unknown_fields_including_review_typos() {
        for extra in [json!({"reveiw": {}}), json!({"review":{"of_task": ["task"]}})] {
            let mut create = extra.clone();
            create["subject"] = json!("Check implementation");
            let mut update = extra;
            update["task_id"] = json!("review");
            for result in [
                serde_json::from_value::<TaskCreateParams>(create).map(|_| ()),
                serde_json::from_value::<TaskUpdateParams>(update).map(|_| ()),
            ] {
                assert!(result.unwrap_err().to_string().contains("unknown field"));
            }
        }
    }

    #[test]
    fn team_stdio_interrupt_and_clear_context_schemas_match_registry_shape() {
        let router = TeamStdioServer::tool_router();
        let tools = router.list_all();
        let interrupt = tools
            .iter()
            .find(|tool| tool.name == "team_interrupt_agent")
            .expect("team_interrupt_agent tool missing");
        let interrupt_properties = interrupt.input_schema["properties"].as_object().unwrap();
        assert_eq!(interrupt_properties.len(), 4);
        assert!(interrupt_properties.contains_key("slot_id"));
        assert!(interrupt_properties.contains_key("message"));
        assert!(interrupt_properties.contains_key("files"));
        assert!(interrupt_properties.contains_key("reason"));

        let clear = tools
            .iter()
            .find(|tool| tool.name == "team_clear_agent_context")
            .expect("team_clear_agent_context tool missing");
        let clear_properties = clear.input_schema["properties"].as_object().unwrap();
        assert_eq!(clear_properties.len(), 3);
        assert!(clear_properties.contains_key("handoff_path"));
        assert!(clear_properties.contains_key("idempotency_key"));
        assert!(clear_properties.contains_key("slot_id"));
    }

    #[tokio::test]
    async fn list_tools_uses_team_server_filtered_descriptors() {
        let listener = TcpListener::bind((CONNECT_HOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let init = read_frame(&mut socket).await.unwrap();
            let init_value: serde_json::Value = serde_json::from_slice(&init).unwrap();
            assert_eq!(init_value["method"], "initialize");
            assert_eq!(init_value["params"]["slot_id"], "worker-1");

            let init_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {}
            }))
            .unwrap();
            write_frame(&mut socket, &init_response).await.unwrap();

            let list = read_frame(&mut socket).await.unwrap();
            let list_value: serde_json::Value = serde_json::from_slice(&list).unwrap();
            assert_eq!(list_value["method"], "tools/list");

            let list_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "tools": [
                        {
                            "name": "team_send_message",
                            "description": "Send a message",
                            "input_schema": {
                                "type": "object",
                                "properties": {
                                    "to": { "type": "string" },
                                    "message": { "type": "string" }
                                },
                                "required": ["to", "message"]
                            }
                        }
                    ]
                }
            }))
            .unwrap();
            write_frame(&mut socket, &list_response).await.unwrap();
        });
        let server = TeamStdioServer {
            port,
            token: "dummy-token".into(),
            slot_id: "worker-1".into(),
        };

        let tools = server.list_tools_from_tcp().await.expect("tools/list");

        accept_task.await.unwrap();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        assert_eq!(names, vec!["team_send_message"]);
        assert!(!names.contains(&"team_spawn_agent"));
        assert!(!names.contains(&"team_rename_agent"));
        assert!(!names.contains(&"team_shutdown_agent"));
        assert_eq!(
            tools[0]
                .input_schema
                .get("properties")
                .and_then(|value| value.as_object())
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn stalled_response_times_out_without_replaying_write() {
        let listener = TcpListener::bind((CONNECT_HOST, 0)).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let frame = json!({"method":"tools/call","id":2});
        let err = exchange(&mut client, frame.clone(), Duration::from_millis(20))
            .await
            .unwrap_err();
        drop(client);
        assert!(matches!(err, ToolForwardError::Tool { message, .. } if message.contains("Check state")));
        assert_eq!(
            read_frame(&mut peer).await.unwrap(),
            serde_json::to_vec(&frame).unwrap()
        );
        assert!(read_frame(&mut peer).await.is_err());
    }

    #[tokio::test]
    async fn forward_to_tcp_reports_read_failure_after_accept_close() {
        let listener = TcpListener::bind((CONNECT_HOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let _ = listener.accept().await;
        });
        let server = TeamStdioServer {
            port,
            token: "dummy-token".into(),
            slot_id: "dummy-slot".into(),
        };

        let result = server.forward_to_tcp("team_task_list", &json!({})).await;

        accept_task.await.unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(first_text(&result), "failed to read MCP frame from TCP listener");
        assert_eq!(
            result.structured_content.as_ref().unwrap()["code"],
            "MCP_TCP_READ_FAILED"
        );
    }

    #[tokio::test]
    async fn forward_to_tcp_sanitizes_tool_level_error_result() {
        let listener = TcpListener::bind((CONNECT_HOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _init = read_frame(&mut socket).await.unwrap();
            let init_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {}
            }))
            .unwrap();
            write_frame(&mut socket, &init_response).await.unwrap();

            let _call = read_frame(&mut socket).await.unwrap();
            let tool_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "content": [
                        {
                            "type": "text",
                            "text": "upstream failure for conv-secret-123"
                        }
                    ],
                    "isError": true
                }
            }))
            .unwrap();
            write_frame(&mut socket, &tool_response).await.unwrap();
        });
        let server = TeamStdioServer {
            port,
            token: "dummy-token".into(),
            slot_id: "dummy-slot".into(),
        };

        let result = server.forward_to_tcp("team_task_list", &json!({})).await;

        accept_task.await.unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(first_text(&result), "local team tool returned an error");
        assert_eq!(
            result.structured_content.as_ref().unwrap()["code"],
            "MCP_TOOL_REMOTE_ERROR"
        );
        let serialized = serde_json::to_string(&result).unwrap();
        assert!(!serialized.contains("conv-secret-123"));
    }

    #[tokio::test]
    async fn spawn_agent_forwards_only_assistant_first_arguments() {
        let listener = TcpListener::bind((CONNECT_HOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _init = read_frame(&mut socket).await.unwrap();
            let init_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {}
            }))
            .unwrap();
            write_frame(&mut socket, &init_response).await.unwrap();

            let call = read_frame(&mut socket).await.unwrap();
            let call_value: serde_json::Value = serde_json::from_slice(&call).unwrap();
            assert_eq!(call_value["params"]["name"], json!("team_spawn_agent"));
            let arguments = &call_value["params"]["arguments"];
            assert_eq!(arguments["name"], json!("CodexCLI"));
            assert_eq!(arguments["assistant_id"], json!("bare:8e1acf31"));
            assert!(arguments.get("model").is_none());
            assert!(arguments.get("role").is_none());
            assert!(arguments.get("agent_type").is_none());
            assert!(arguments.get("backend").is_none());

            let tool_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "content": [{ "type": "text", "text": "ok" }],
                    "isError": false
                }
            }))
            .unwrap();
            write_frame(&mut socket, &tool_response).await.unwrap();
        });
        let server = TeamStdioServer {
            port,
            token: "dummy-token".into(),
            slot_id: "dummy-slot".into(),
        };

        let result = server
            .spawn_agent(Parameters(SpawnAgentParams {
                name: "CodexCLI".into(),
                assistant_id: Some("bare:8e1acf31".into()),
            }))
            .await;

        accept_task.await.unwrap();
        assert_eq!(result.is_error, Some(false));
        assert_eq!(first_text(&result), "ok");
    }

    #[tokio::test]
    async fn task_list_forwards_filter_arguments() {
        let listener = TcpListener::bind((CONNECT_HOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _init = read_frame(&mut socket).await.unwrap();
            let init_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {}
            }))
            .unwrap();
            write_frame(&mut socket, &init_response).await.unwrap();

            let call = read_frame(&mut socket).await.unwrap();
            let call_value: serde_json::Value = serde_json::from_slice(&call).unwrap();
            assert_eq!(call_value["params"]["name"], json!("team_task_list"));
            assert_eq!(call_value["params"]["arguments"]["owner"], json!("worker-1"));
            assert_eq!(
                call_value["params"]["arguments"]["status"],
                json!(["pending", "in_progress"])
            );
            assert_eq!(call_value["params"]["arguments"]["include_deleted"], json!(false));
            assert_eq!(call_value["params"]["arguments"]["limit"], json!(50));
            assert_eq!(call_value["params"]["arguments"]["brief"], json!(true));

            let tool_response = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "content": [
                        {
                            "type": "text",
                            "text": "[]"
                        }
                    ]
                }
            }))
            .unwrap();
            write_frame(&mut socket, &tool_response).await.unwrap();
        });
        let server = TeamStdioServer {
            port,
            token: "dummy-token".into(),
            slot_id: "dummy-slot".into(),
        };
        let args = TaskListParams {
            owner: Some("worker-1".into()),
            status: Some(TaskListStatusParam::Many(vec!["pending".into(), "in_progress".into()])),
            include_deleted: Some(false),
            limit: Some(50),
            brief: Some(true),
        };

        let result = server.task_list(Parameters(args)).await;

        accept_task.await.unwrap();
        assert_ne!(result.is_error, Some(true));
        assert_eq!(first_text(&result), "[]");
    }

    #[test]
    fn parse_tool_response_extracts_content_text() {
        let result = parse_tool_response(
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {
                    "content": [
                        { "type": "text", "text": "first line" },
                        { "type": "text", "text": "second line" }
                    ],
                    "isError": false
                }
            })
            .to_string(),
        )
        .unwrap();

        assert_eq!(result, "first line\nsecond line");
    }

    #[test]
    fn parse_tool_response_sanitizes_top_level_error() {
        let err = parse_tool_response(
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "error": {
                    "code": -32000,
                    "message": "remote failure for conv-secret-123"
                }
            })
            .to_string(),
        )
        .unwrap_err();

        let ToolForwardError::Tool {
            code, upstream_code, ..
        } = err
        else {
            panic!("expected tool error");
        };
        assert_eq!(code, CliBoundaryCode::McpToolRemoteError);
        assert_eq!(upstream_code, Some(json!(-32000)));
    }
}
