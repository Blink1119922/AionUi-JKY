use aionui_common::TimestampMs;
use serde::{Deserialize, Deserializer, Serialize};

use crate::TeamMcpStdioConfig;
use crate::chat_file::ChatFileRef;
use crate::context_reset::ContextResetReceipt;
use crate::{ConversationMcpStatus, SessionMcpServer};

// ---------------------------------------------------------------------------
// A. Team management — Request DTOs
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// B. Team MCP selection
// ---------------------------------------------------------------------------

/// One assistant's explicitly selected MCP servers, ready to freeze into a
/// team member conversation's final runtime snapshot fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TeamMcpSelection {
    /// Complete explicit selection, including builtin ids. This preserves the
    /// assistant binding fingerprint even when a selected row is malformed or
    /// currently unavailable.
    pub selected_ids: Vec<String>,
    /// Selected non-builtin MCP row ids.
    pub mcp_server_ids: Vec<String>,
    /// Selected builtin MCP servers in neutral form (stdio launch commands
    /// already resolved).
    pub session_mcp_servers: Vec<SessionMcpServer>,
    /// Preclassified failures for selected builtin rows that could not be
    /// converted into a runtime server. Valid rows are classified per agent
    /// when the full runtime snapshot is built.
    pub mcp_statuses: Vec<ConversationMcpStatus>,
}

/// Stable representation used to deduplicate assistant MCP binding refreshes.
pub fn assistant_mcp_binding_fingerprint(ids: &[String]) -> String {
    let mut ids = ids.to_vec();
    ids.sort();
    ids.dedup();
    serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_owned())
}

/// Input for a single agent when creating a team or adding an agent.
///
/// Each agent gets its own conversation. Create requests must include exactly
/// one agent with role `lead` or `leader`; that explicit role becomes the team
/// lead.
#[derive(Debug, Clone)]
pub struct TeamAgentInput {
    pub name: String,
    pub role: String,
    pub backend: Option<String>,
    pub model: String,
    pub assistant_id: Option<String>,
    /// Deprecated request-side field retained so old clients receive a clear
    /// validation error instead of silently reusing a solo conversation.
    ///
    /// New Team creation requests must omit this field or set it to null/empty.
    pub conversation_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamAgentInputCompat {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    pub assistant_id: Option<String>,
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub conversation_id: Option<String>,
}

fn selected_backend<E: serde::de::Error>(backend: Option<String>) -> Result<Option<String>, E> {
    match backend.as_deref() {
        None | Some("codex" | "claude" | "antigravity" | "aionrs") => Ok(backend),
        Some(_) => Err(E::custom("unsupported team driver")),
    }
}

fn normalize_assistant_id(assistant_id: Option<String>) -> Option<String> {
    assistant_id
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

impl<'de> Deserialize<'de> for TeamAgentInput {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = TeamAgentInputCompat::deserialize(deserializer)?;
        let assistant_id =
            normalize_assistant_id(raw.assistant_id).ok_or_else(|| serde::de::Error::missing_field("assistant_id"))?;

        Ok(Self {
            name: raw.name,
            role: raw.role,
            backend: selected_backend(raw.backend)?,
            model: raw.model,
            assistant_id: Some(assistant_id),
            conversation_id: raw.conversation_id,
        })
    }
}

/// Request body for `POST /api/teams`.
///
/// Creates a team with the given name and agent list.
/// Exactly one agent with role `lead` or `leader` is designated as the lead.
#[derive(Debug, Deserialize)]
pub struct CreateTeamRequest {
    pub name: String,
    #[serde(alias = "assistants")]
    pub agents: Vec<TeamAgentInput>,
    #[serde(default)]
    pub workspace: Option<String>,
}

/// Request body for `PATCH /api/teams/:id/name`.
#[derive(Debug, Deserialize)]
pub struct RenameTeamRequest {
    pub name: String,
}

// ---------------------------------------------------------------------------
// B. Agent management — Request DTOs
// ---------------------------------------------------------------------------

/// Request body for `POST /api/teams/:id/agents`.
///
/// Adds a new agent to an existing team. A conversation is
/// created automatically for the new agent.
#[derive(Debug)]
pub struct AddAgentRequest {
    pub name: String,
    pub role: String,
    pub backend: Option<String>,
    pub model: String,
    pub assistant_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddAgentRequestCompat {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    assistant: Option<TeamAgentInput>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    assistant_id: Option<String>,
}

impl<'de> Deserialize<'de> for AddAgentRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = AddAgentRequestCompat::deserialize(deserializer)?;
        if let Some(assistant) = raw.assistant {
            return Ok(Self {
                name: assistant.name,
                role: assistant.role,
                backend: selected_backend(assistant.backend.or(raw.backend))?,
                model: assistant.model,
                assistant_id: assistant.assistant_id,
            });
        }

        let name = raw.name.ok_or_else(|| serde::de::Error::missing_field("name"))?;
        let role = raw.role.ok_or_else(|| serde::de::Error::missing_field("role"))?;
        let model = raw.model.unwrap_or_default();
        let assistant_id =
            normalize_assistant_id(raw.assistant_id).ok_or_else(|| serde::de::Error::missing_field("assistant_id"))?;

        Ok(Self {
            name,
            role,
            backend: selected_backend(raw.backend)?,
            model,
            assistant_id: Some(assistant_id),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamDriverOption {
    pub driver_id: String,
    pub backend: String,
    pub label: String,
    pub team_supported: bool,
    pub in_place_switch_supported: bool,
    pub is_assistant_default: bool,
    pub has_custom_rule: bool,
    pub default_model_mode: crate::DriverModelMode,
    pub default_model_value: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TeamDriverOptions {
    pub drivers: Vec<TeamDriverOption>,
}

#[derive(Debug, Clone)]
pub struct TeamRuleRead {
    pub outcome: RulesApplyOutcome,
    pub applied_sha256: Option<String>,
    pub live_sha256: Option<String>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulesApplyOutcome {
    Applied,
    Unchanged,
    SkippedNoAssistant,
    SkippedAssistantDeleted,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyRulesSlotResult {
    pub slot_id: String,
    pub outcome: RulesApplyOutcome,
    pub rules_sha256: Option<String>,
    pub previous_sha256: Option<String>,
    pub source: Option<String>,
    pub delivery: &'static str,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApplyTeamRulesRequest {
    pub slot_ids: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Default)]
pub struct ApplyRulesSummary {
    pub applied: usize,
    pub unchanged: usize,
    pub skipped: usize,
}

#[derive(Debug, Serialize)]
pub struct ApplyTeamRulesResult {
    pub results: Vec<ApplyRulesSlotResult>,
    pub summary: ApplyRulesSummary,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamSlotRulesStatus {
    pub slot_id: String,
    pub assistant_id: Option<String>,
    pub effective_driver: String,
    pub applied_sha256: Option<String>,
    pub live_sha256: Option<String>,
    pub stale: bool,
    pub pending_delivery: bool,
    pub source: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct TeamRulesStatus {
    pub slots: Vec<TeamSlotRulesStatus>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SwitchTeamDriverRequest {
    pub backend: String,
    pub model: Option<String>,
    pub handoff_path: Option<String>,
    #[serde(default)]
    pub interrupt_running: bool,
}

#[derive(Debug, Serialize)]
pub struct TeamDriverSelection {
    pub backend: String,
    pub model: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchTeamDriverResult {
    pub slot_id: String,
    pub outcome: &'static str,
    pub from: TeamDriverSelection,
    pub to: TeamDriverSelection,
    pub handoff_state: Option<String>,
    pub context_reset_epoch: u64,
    pub review_conflicts: Vec<String>,
}

/// Request body for `PATCH /api/teams/:id/agents/:slotId/name`.
#[derive(Debug, Deserialize)]
pub struct RenameAgentRequest {
    pub name: String,
}

// ---------------------------------------------------------------------------
// C. Team runtime context — persisted conversation.extra contract
// ---------------------------------------------------------------------------

/// Typed Team binding decoded from a team-owned conversation's `extra`.
///
/// This is the runtime-build contract consumed after `SessionContextBuilder`
/// has parsed persisted JSON. `team_id` is the ownership marker; `slot_id`
/// and `role` identify the agent slot when the conversation is attached to an
/// active Team session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamSessionBinding {
    pub team_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default)]
    pub runtime_seed: TeamRuntimeSeed,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<TeamMcpRuntimeConfig>,
}

impl TeamSessionBinding {
    pub fn from_extra_str(extra: &str) -> Result<Option<Self>, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(extra)?;
        Self::from_extra_value(&value)
    }

    pub fn from_extra_value(extra: &serde_json::Value) -> Result<Option<Self>, serde_json::Error> {
        let Some(team_id) = extra_string_field(extra, "teamId") else {
            return Ok(None);
        };

        let mcp = match extra.get("team_mcp_stdio_config").cloned() {
            Some(value) if !value.is_null() => Some(TeamMcpRuntimeConfig {
                stdio: serde_json::from_value(value)?,
            }),
            _ => None,
        };

        Ok(Some(Self {
            team_id,
            slot_id: extra_string_field(extra, "slot_id"),
            role: extra_string_field(extra, "role"),
            runtime_seed: TeamRuntimeSeed {
                backend: extra_string_field(extra, "backend"),
                session_mode: extra_string_field(extra, "session_mode"),
                current_model_id: extra_string_field(extra, "current_model_id"),
            },
            mcp,
        }))
    }

    pub fn team_id_marker_from_extra_str(extra: &str) -> Option<String> {
        let value: serde_json::Value = serde_json::from_str(extra).ok()?;
        extra_string_field(&value, "teamId")
    }
}

fn extra_string_field(extra: &serde_json::Value, key: &str) -> Option<String> {
    extra
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
}

/// Startup seed values Team provisioning persists for runtime build.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamRuntimeSeed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_model_id: Option<String>,
}

/// Typed Team MCP runtime configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamMcpRuntimeConfig {
    pub stdio: TeamMcpStdioConfig,
}

// ---------------------------------------------------------------------------
// D. Message & session — Request DTOs
// ---------------------------------------------------------------------------

/// Request body for `POST /api/teams/:id/messages`.
///
/// Sends a user message to the team lead's mailbox, triggering a
/// wake cycle. `files` is optional and — when present — forwarded
/// to the underlying agent together with the wake payload.
#[derive(Debug, Deserialize)]
pub struct SendTeamMessageRequest {
    pub content: String,
    #[serde(default)]
    pub files: Option<Vec<ChatFileRef>>,
}

/// Request body for `POST /api/teams/:id/agents/:slotId/messages`.
///
/// Sends a user message directly to a specific agent's mailbox.
/// `files` semantics match [`SendTeamMessageRequest`].
#[derive(Debug, Deserialize)]
pub struct SendAgentMessageRequest {
    pub content: String,
    #[serde(default)]
    pub files: Option<Vec<ChatFileRef>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamQueuedPolicy {
    #[default]
    Retain,
    Discard,
}

#[derive(Debug, Deserialize)]
pub struct InterruptTeamAgentRequest {
    pub message: String,
    #[serde(default)]
    pub files: Option<Vec<ChatFileRef>>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub queued_policy: TeamQueuedPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamInterruptOutcome {
    Interrupted,
    QueuedNoActiveTurn,
    CompletedRace,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamRunTargetRole {
    Lead,
    Teammate,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamRunStatus {
    Accepted,
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamRunSource {
    UserMessage,
    /// A team run opened by a system/lifecycle wake (member add/remove,
    /// recovery drain, idle settle, spawn welcome) rather than a user message,
    /// so every agent turn runs inside exactly one run and run-scoped tools are
    /// always permitted. Distinguished from `UserMessage` for observability.
    SystemLifecycle,
}

#[derive(Debug, Deserialize)]
pub struct CancelTeamRunRequest {
    #[serde(default)]
    pub target_slot_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CancelTeamChildTurnRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PauseTeamSlotRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamRunAckResponse {
    pub enqueue_status: TeamMessageEnqueueStatus,
    pub message_id: String,
    pub run: TeamRunPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamSlotWorkState {
    Idle,
    Queued,
    Starting,
    Running,
    Paused,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamSlotBlockedReason {
    RuntimeStarting,
    RuntimeFailed,
    Removing,
    SessionStopped,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamMessageEnqueueStatus {
    Accepted,
    Queued,
    BlockedRuntimeStarting,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamTurnPhase {
    ToolRunning,
    Quiet,
    WaitingUser,
    Stopping,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamTurnEndCause {
    Completed,
    UserCancelled,
    Interrupted,
    TurnStalled,
    Failed,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamResetDeferred {
    Unread,
    Queued,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamTurnActivity {
    pub phase: TeamTurnPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub tool_count: usize,
    pub since_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_stop_at_ms: Option<TimestampMs>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamTurnEnd {
    pub turn_id: String,
    pub cause: TeamTurnEndCause,
    pub at_ms: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_deferred: Option<TeamResetDeferred>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamTurnBacklog {
    pub oldest_queued_at_ms: TimestampMs,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamSlotWorkPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn_backlog: Option<TeamTurnBacklog>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn_activity: Option<TeamTurnActivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_end: Option<TeamTurnEnd>,
    pub slot_id: String,
    pub role: TeamRunTargetRole,
    pub state: TeamSlotWorkState,
    pub queued_foreground_count: usize,
    pub queued_background_count: usize,
    pub active_turn_id: Option<String>,
    pub active_turn_started_at_ms: Option<TimestampMs>,
    pub active_turn_elapsed_ms: Option<u64>,
    pub active_turn_slow: Option<bool>,
    pub active_turn_slow_threshold_ms: Option<u64>,
    pub blocked_reason: Option<TeamSlotBlockedReason>,
    pub team_run_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamRunPayload {
    pub team_id: String,
    pub team_run_id: String,
    pub source: TeamRunSource,
    pub has_user_intervention: bool,
    pub target_slot_id: String,
    pub target_role: TeamRunTargetRole,
    pub status: TeamRunStatus,
    pub queued_intent_count: usize,
    pub starting_batch_count: usize,
    pub running_batch_count: usize,
    pub active_enqueue_lease_count: usize,
    pub slot_work: Vec<TeamSlotWorkPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamRunStateResponse {
    pub session_generation: Option<String>,
    pub active_run: Option<TeamRunPayload>,
    pub slot_work: Vec<TeamSlotWorkPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamChildTurnPayload {
    pub team_id: String,
    pub team_run_id: String,
    pub slot_id: String,
    pub role: TeamRunTargetRole,
    pub conversation_id: String,
    pub turn_id: String,
    pub status: TeamRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replacement_message_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamInterruptAgentResponse {
    pub outcome: TeamInterruptOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted_turn_id: Option<String>,
    pub message_id: String,
    pub target: TeamSlotWorkPayload,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamSendMessageQueuedResponse {
    pub team_run_id: Option<String>,
    pub target: TeamSlotWorkPayload,
}

/// Per-slot work-state broadcast, emitted whenever a single slot's work state
/// transitions — independently of any team run.
///
/// `team.run*` events carry `slot_work` only for slots bound to the active
/// tracked run, so a slot that starts/finishes work outside a run (e.g. a
/// leader self-wake draining its mailbox for a membership-change notice) would
/// otherwise leave the frontend's per-slot view stale until a full reconcile.
/// This event closes that gap: the frontend updates the one slot verbatim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamSlotWorkChangedPayload {
    pub team_id: String,
    pub slot_work: TeamSlotWorkPayload,
}

// ---------------------------------------------------------------------------
// E. Team management — Response DTOs
// ---------------------------------------------------------------------------

/// Whether a team member can start a fresh backend context right now.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamContextResetAvailability {
    Ready,
    Initializing,
    Busy,
    Dormant,
    Failed,
    Removing,
    SessionStopped,
    Unsupported,
    LeaderNotTargetable,
}

/// Server-authoritative context-reset capability for one team member.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamContextResetCapability {
    pub supported: bool,
    pub availability: TeamContextResetAvailability,
}

impl Default for TeamContextResetCapability {
    fn default() -> Self {
        Self {
            supported: false,
            availability: TeamContextResetAvailability::Unsupported,
        }
    }
}

/// Whether clearing the persisted backend session anchor took effect.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamContextResetStatus {
    Completed,
    NotApplied,
}

/// Terminal replacement-runtime state after a context-reset attempt.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamContextResetRuntimeStatus {
    Ready,
    Dormant,
    Failed,
}

/// Snapshot of a team member's active context reset receipt returned by
/// `GET /api/teams/{id}`. Preserves `runtime_status` alongside the flattened
/// `ContextResetReceipt` so dormant silent-clear banners survive auto-refresh
/// and team re-entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamAgentContextResetState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_status: Option<TeamContextResetRuntimeStatus>,
    #[serde(flatten)]
    pub state: ContextResetReceipt,
}

/// Structured outcome returned by both the HTTP and Lead-only MCP reset paths.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamContextResetResponse {
    pub reset_status: TeamContextResetStatus,
    pub runtime_status: TeamContextResetRuntimeStatus,
    #[serde(flatten)]
    pub state: ContextResetReceipt,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LeaderIdleResetReason {
    IdleTimeout,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeaderAutoIdleResetReceipt {
    pub reset_at_ms: i64,
    pub idle_hours: u32,
    pub reason: LeaderIdleResetReason,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LeaderIdleResetGlobalPolicy {
    pub enabled: bool,
    pub idle_hours: u32,
    pub require_no_active_tasks: bool,
}

impl Default for LeaderIdleResetGlobalPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            idle_hours: 12,
            require_no_active_tasks: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TeamLeaderIdleResetPolicy {
    Inherit {},
    Disabled {},
    Custom {
        idle_hours: u32,
        require_no_active_tasks: bool,
    },
}

/// Semantic payload persisted for a localized team context-reset system notice.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamContextResetNotice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_idle_reset: Option<LeaderAutoIdleResetReceipt>,
    pub kind: String,
    pub member_name: String,
    pub runtime_status: TeamContextResetRuntimeStatus,
}

/// Context governance warning level for a team member.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamContextWarningLevel {
    #[default]
    None,
    Yellow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoResetBlockReason {
    MissingPath,
    AmbiguousPaths,
    UnreadableFile,
}

/// Single agent within a team response.
///
/// Corresponds to the `TeamAgent` shared type in the API Spec.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamAgentResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_idle_reset: Option<LeaderAutoIdleResetReceipt>,
    pub slot_id: String,
    #[serde(default)]
    pub assistant_name: String,
    pub name: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deputy: bool,
    pub conversation_id: String,
    #[serde(default)]
    pub assistant_backend: String,
    pub backend: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub model: String,
    #[serde(
        skip_serializing_if = "Option::is_none",
        alias = "custom_agent_id",
        alias = "customAgentId"
    )]
    pub assistant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default)]
    pub pending_confirmations: usize,
    pub context_reset: TeamContextResetCapability,
    #[serde(default)]
    pub leader_context_reset: TeamContextResetCapability,
    #[serde(default)]
    pub context_reset_state: Option<TeamAgentContextResetState>,
    #[serde(default)]
    pub awaiting_context_reset: bool,
    #[serde(default)]
    pub compaction_count: u64,
    #[serde(default)]
    pub context_warning: TeamContextWarningLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_module_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_module_subject: Option<String>,
    #[serde(default)]
    pub context_reset_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_attempted_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_blocked_reason: Option<AutoResetBlockReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_reset_candidate_paths: Vec<String>,
}

/// Assign the deputy seat, or clear the assignment with null.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SetTeamDeputyRequest {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub slot_id: Option<String>,
}

/// Full team response returned by create, get, and list endpoints.
///
/// Corresponds to the `TTeam` shared type in the API Spec.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamResponse {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(alias = "agents")]
    pub assistants: Vec<TeamAgentResponse>,
    #[serde(skip_serializing_if = "Option::is_none", alias = "lead_agent_id")]
    pub leader_assistant_id: Option<String>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

/// Type alias for team list responses.
pub type TeamListResponse = Vec<TeamResponse>;

// ---------------------------------------------------------------------------
// F. WebSocket event payloads
// ---------------------------------------------------------------------------

/// Payload for `team.agentStatusChanged` WebSocket event.
///
/// Pushed when an agent's runtime status changes (e.g., idle → working).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamAgentStatusPayload {
    pub team_id: String,
    pub slot_id: String,
    pub status: String,
}

/// Payload for `team.agentSpawned` WebSocket event.
///
/// Pushed when the lead dynamically creates a new agent via
/// `team_spawn_agent`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamAgentSpawnedPayload {
    pub team_id: String,
    #[serde(alias = "agent")]
    pub assistant: TeamAgentResponse,
}

/// Payload for `team.agentRemoved` WebSocket event.
///
/// Pushed when an agent is removed from the team.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamAgentRemovedPayload {
    pub team_id: String,
    pub slot_id: String,
}

/// Payload for `team.agentRenamed` WebSocket event.
///
/// Pushed when an agent's display name is changed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamAgentRenamedPayload {
    pub team_id: String,
    pub slot_id: String,
    pub name: String,
}

/// Payload for the team.deputyChanged WebSocket event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamDeputyChangedEvent {
    pub team_id: String,
    pub deputy_slot_id: Option<String>,
    pub previous_slot_id: Option<String>,
}

/// Payload for `team.agentGovernanceChanged` WebSocket event.
///
/// Pushed when a team member's context governance state changes (module
/// completion lock acquired/cleared, context reset committed, or compaction
/// warning updated).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TeamAgentGovernanceChangedEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_idle_reset: Option<LeaderAutoIdleResetReceipt>,
    pub team_id: String,
    pub slot_id: String,
    #[serde(default)]
    pub awaiting_context_reset: bool,
    #[serde(default)]
    pub completed_module_task_id: Option<String>,
    #[serde(default)]
    pub completed_module_subject: Option<String>,
    #[serde(default)]
    pub context_reset_epoch: u64,
    #[serde(default)]
    pub compaction_count: u64,
    #[serde(default)]
    pub context_warning: TeamContextWarningLevel,
    #[serde(default)]
    pub auto_reset_attempted_epoch: Option<u64>,
    #[serde(default)]
    pub auto_reset_blocked_reason: Option<AutoResetBlockReason>,
    #[serde(default)]
    pub auto_reset_candidate_paths: Vec<String>,
}

/// Runtime attach/warmup status for a team agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TeamAgentRuntimeStatus {
    /// Never triggered — the teammate has not yet been lazily woken and does
    /// not block team Ready.
    Dormant,
    Pending,
    Ready,
    Failed,
}

/// Payload for `team.agentRuntimeStatusChanged` WebSocket event.
///
/// Pushed when a team member's runtime attach/warmup lifecycle changes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamAgentRuntimeStatusPayload {
    pub team_id: String,
    pub slot_id: String,
    pub conversation_id: String,
    pub status: TeamAgentRuntimeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Team-level session availability status for `team.sessionStatusChanged`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TeamSessionStatus {
    Starting,
    Ready,
    Failed,
    Stopped,
}

/// Diagnostic phase for team session startup.
///
/// Frontend gating must use [`TeamSessionStatus`]. This phase identifies
/// which ensure-session step is currently running or failed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TeamSessionPhase {
    LoadingTeam,
    StartingBridge,
    AttachingAgents,
    Recovering,
}

/// Payload for `team.sessionStatusChanged` WebSocket event.
///
/// Pushed when the whole team session moves through startup, ready, or
/// failed states. Member runtime details are reported separately through
/// `team.agentRuntimeStatusChanged`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamSessionStatusPayload {
    pub team_id: String,
    pub status: TeamSessionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<TeamSessionPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Payload for `team.teammateMessage` WebSocket event.
///
/// Pushed when a teammate sends a message to another agent within the
/// team; identifies both the sender (`from_slot_id` / `from_name`) and
/// the conversation the message belongs to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeammateMessagePayload {
    pub conversation_id: String,
    pub content: String,
    pub from_slot_id: String,
    pub from_name: String,
}

// ---------------------------------------------------------------------------
// G. Team activity (mailbox & tasks) — read DTOs & event payloads
// ---------------------------------------------------------------------------

/// Read-only projection of a `mailbox` row for the team activity view.
///
/// Returned by `GET /api/teams/{id}/mailbox` and embedded in
/// [`TeamMailboxChangedPayload`]. `files` is normalized to a plain list
/// (empty when the row had none or the stored JSON was malformed).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamMailboxMessageResponse {
    pub id: String,
    pub team_id: String,
    pub from_agent_id: String,
    pub to_agent_id: String,
    pub msg_type: String,
    pub content: String,
    pub summary: Option<String>,
    pub files: Vec<String>,
    pub read: bool,
    pub created_at: TimestampMs,
}

/// Read-only projection of a `team_tasks` row for the team activity view.
///
/// Returned by `GET /api/teams/{id}/tasks` and embedded in
/// [`TeamTaskChangedPayload`]. `metadata` is intentionally omitted (not
/// needed by the v1 activity view).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamTaskResponse {
    pub id: String,
    pub team_id: String,
    pub subject: String,
    pub description: Option<String>,
    pub status: String,
    pub owner: Option<String>,
    pub blocked_by: Vec<String>,
    pub blocks: Vec<String>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

/// Discriminates a unified activity item.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamActivityKind {
    Message,
    Task,
}

/// One entry of the unified team activity feed. `created_at`/`id` are surfaced
/// at top level so the client can sort/cursor without unwrapping the payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamActivityItemResponse {
    pub kind: TeamActivityKind,
    pub created_at: TimestampMs,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<TeamMailboxMessageResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TeamTaskResponse>,
}

/// Keyset cursor echoed back for the next page.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamActivityCursor {
    pub ts: TimestampMs,
    pub id: String,
}

/// Response of `GET /api/teams/{id}/activity`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamActivityPageResponse {
    pub items: Vec<TeamActivityItemResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<TeamActivityCursor>,
    pub has_more: bool,
}

/// Kind of mailbox change carried by `team.mailboxChanged`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamMailboxChange {
    /// A new message was written to the mailbox.
    Created,
    /// An existing message was marked as read.
    Read,
}

/// Kind of task change carried by `team.taskChanged`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamTaskChange {
    /// A new task was created.
    Created,
    /// An existing task was updated (deletion is an update to `status=deleted`).
    Updated,
}

/// Payload for the `team.taskChanged` WebSocket event.
///
/// Pushed after a task is created or updated so the activity view can
/// upsert it by id in real time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamTaskChangedPayload {
    pub team_id: String,
    pub task: TeamTaskResponse,
    pub change: TeamTaskChange,
}

/// Payload for the `team.mailboxChanged` WebSocket event.
///
/// Pushed after a message is written (`created`) or marked read (`read`) so
/// the activity view can upsert it by id and keep read badges accurate.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamMailboxChangedPayload {
    pub team_id: String,
    pub message: TeamMailboxMessageResponse,
    pub change: TeamMailboxChange,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // -- Unified team activity feed -------------------------------------------

    #[test]
    fn team_activity_item_serializes_with_kind_tag() {
        let item = TeamActivityItemResponse {
            kind: TeamActivityKind::Message,
            created_at: 1000,
            id: "m1".into(),
            message: Some(TeamMailboxMessageResponse {
                id: "m1".into(),
                team_id: "t1".into(),
                from_agent_id: "a".into(),
                to_agent_id: "b".into(),
                msg_type: "message".into(),
                content: "hi".into(),
                summary: None,
                files: vec![],
                read: false,
                created_at: 1000,
            }),
            task: None,
        };
        let v = serde_json::to_value(&item).unwrap();
        assert_eq!(v["kind"], "message");
        assert_eq!(v["id"], "m1");
        assert!(v.get("task").is_none() || v["task"].is_null());
    }

    #[test]
    fn team_activity_page_roundtrips() {
        let page = TeamActivityPageResponse {
            items: vec![],
            next_cursor: Some(TeamActivityCursor { ts: 42, id: "x".into() }),
            has_more: true,
        };
        let json = serde_json::to_string(&page).unwrap();
        let back: TeamActivityPageResponse = serde_json::from_str(&json).unwrap();
        assert!(back.has_more);
        assert_eq!(back.next_cursor.unwrap().ts, 42);
    }

    // -- A. Team management requests ------------------------------------------

    #[test]
    fn deserialize_create_team_request_full() {
        let raw = json!({
            "name": "Team Alpha",
            "agents": [
                {
                    "name": "Lead",
                    "role": "lead",
                    "model": "claude",
                    "assistant_id": "assistant-x"
                },
                {
                    "name": "Worker",
                    "role": "teammate",
                    "model": "claude",
                    "assistant_id": "assistant-y"
                }
            ]
        });
        let req: CreateTeamRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.name, "Team Alpha");
        assert_eq!(req.agents.len(), 2);
        assert_eq!(req.agents[0].name, "Lead");
        assert_eq!(req.agents[0].role, "lead");
        assert!(req.agents[0].backend.is_none());
        assert_eq!(req.agents[0].model, "claude");
        assert_eq!(req.agents[0].assistant_id.as_deref(), Some("assistant-x"));
        assert_eq!(req.agents[1].name, "Worker");
        assert_eq!(req.agents[1].assistant_id.as_deref(), Some("assistant-y"));
    }

    #[test]
    fn deserialize_create_team_request_from_assistants_field() {
        let raw = json!({
            "name": "Team Alpha",
            "assistants": [
                {
                    "name": "Lead",
                    "role": "lead",
                    "model": "claude",
                    "assistant_id": "assistant-x"
                }
            ]
        });
        let req: CreateTeamRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.name, "Team Alpha");
        assert_eq!(req.agents.len(), 1);
        assert_eq!(req.agents[0].name, "Lead");
        assert_eq!(req.agents[0].assistant_id.as_deref(), Some("assistant-x"));
        assert!(req.agents[0].backend.is_none());
    }

    #[test]
    fn deserialize_team_agent_input_with_conversation_id() {
        let raw = json!({
            "name": "Lead",
            "role": "lead",
            "model": "claude",
            "assistant_id": "assistant-x",
            "conversation_id": "existing-conv-123"
        });
        let input: TeamAgentInput = serde_json::from_value(raw).unwrap();
        assert_eq!(input.conversation_id.as_deref(), Some("existing-conv-123"));
    }

    #[test]
    fn deserialize_team_agent_input_rejects_legacy_custom_agent_id() {
        let raw = json!({
            "name": "Lead",
            "role": "lead",
            "backend": "acp",
            "model": "claude",
            "custom_agent_id": "assistant-legacy"
        });
        let result = serde_json::from_value::<TeamAgentInput>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_team_agent_input_conversation_id_defaults_to_none() {
        let raw = json!({
            "name": "Lead",
            "role": "lead",
            "model": "claude",
            "assistant_id": "assistant-x"
        });
        let input: TeamAgentInput = serde_json::from_value(raw).unwrap();
        assert!(input.conversation_id.is_none());
    }

    #[test]
    fn deserialize_team_agent_input_allows_missing_backend_when_assistant_id_present() {
        let raw = json!({
            "name": "Lead",
            "role": "lead",
            "model": "claude",
            "assistant_id": "assistant-x"
        });
        let input: TeamAgentInput = serde_json::from_value(raw).unwrap();
        assert!(input.backend.is_none());
        assert_eq!(input.assistant_id.as_deref(), Some("assistant-x"));
    }

    #[test]
    fn deserialize_team_agent_input_accepts_selected_backend() {
        let raw = json!({
            "name": "Lead",
            "role": "lead",
            "backend": "codex",
            "model": "claude",
            "assistant_id": "assistant-x"
        });
        let result = serde_json::from_value::<TeamAgentInput>(raw);
        assert_eq!(result.unwrap().backend.as_deref(), Some("codex"));
    }

    #[test]
    fn deserialize_team_agent_input_requires_assistant_id() {
        let raw = json!({
            "name": "Lead",
            "role": "lead",
            "backend": "acp",
            "model": "claude"
        });
        let result = serde_json::from_value::<TeamAgentInput>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_create_team_request_empty_agents() {
        let raw = json!({ "name": "Empty", "agents": [] });
        let req: CreateTeamRequest = serde_json::from_value(raw).unwrap();
        assert!(req.agents.is_empty());
    }

    #[test]
    fn deserialize_create_team_request_missing_name() {
        let raw = json!({ "agents": [] });
        let result = serde_json::from_value::<CreateTeamRequest>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_create_team_request_missing_agents() {
        let raw = json!({ "name": "Team" });
        let result = serde_json::from_value::<CreateTeamRequest>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_rename_team_request() {
        let raw = json!({ "name": "New Name" });
        let req: RenameTeamRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.name, "New Name");
    }

    #[test]
    fn deserialize_rename_team_request_missing_name() {
        let raw = json!({});
        let result = serde_json::from_value::<RenameTeamRequest>(raw);
        assert!(result.is_err());
    }

    // -- B. Agent management requests -----------------------------------------

    #[test]
    fn deserialize_add_agent_request() {
        let raw = json!({
            "name": "Helper",
            "role": "teammate",
            "model": "claude",
            "assistant_id": "assistant-1"
        });
        let req: AddAgentRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.name, "Helper");
        assert_eq!(req.role, "teammate");
        assert!(req.backend.is_none());
        assert_eq!(req.model, "claude");
        assert_eq!(req.assistant_id.as_deref(), Some("assistant-1"));
    }

    #[test]
    fn deserialize_add_agent_request_rejects_custom_agent_id() {
        let raw = json!({
            "name": "Custom",
            "role": "teammate",
            "model": "claude",
            "custom_agent_id": "custom-1"
        });
        let result = serde_json::from_value::<AddAgentRequest>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_add_agent_request_with_assistant_id() {
        let raw = json!({
            "name": "Custom",
            "role": "teammate",
            "model": "claude",
            "assistant_id": "assistant-1"
        });
        let req: AddAgentRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.assistant_id.as_deref(), Some("assistant-1"));
    }

    #[test]
    fn deserialize_add_agent_request_from_assistant_field() {
        let raw = json!({
            "assistant": {
                "name": "Helper",
                "role": "teammate",
                "model": "claude",
                "assistant_id": "assistant-1"
            }
        });
        let req: AddAgentRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.name, "Helper");
        assert_eq!(req.role, "teammate");
        assert_eq!(req.model, "claude");
        assert_eq!(req.assistant_id.as_deref(), Some("assistant-1"));
        assert!(req.backend.is_none());
    }

    #[test]
    fn deserialize_add_agent_request_missing_name() {
        let raw = json!({
            "role": "teammate",
            "model": "claude",
            "assistant_id": "assistant-1"
        });
        let result = serde_json::from_value::<AddAgentRequest>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_add_agent_request_requires_assistant_id() {
        let raw = json!({ "name": "X", "role": "teammate", "model": "claude" });
        let result = serde_json::from_value::<AddAgentRequest>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_add_agent_request_allows_missing_backend_when_assistant_id_present() {
        let raw = json!({
            "name": "X",
            "role": "teammate",
            "model": "claude",
            "assistant_id": "assistant-1"
        });
        let req = serde_json::from_value::<AddAgentRequest>(raw).unwrap();
        assert!(req.backend.is_none());
        assert_eq!(req.assistant_id.as_deref(), Some("assistant-1"));
    }

    #[test]
    fn deserialize_add_agent_request_accepts_selected_backend() {
        let raw = json!({
            "name": "X",
            "role": "teammate",
            "backend": "codex",
            "model": "claude",
            "assistant_id": "assistant-1"
        });
        let result = serde_json::from_value::<AddAgentRequest>(raw);
        assert_eq!(result.unwrap().backend.as_deref(), Some("codex"));
    }

    #[test]
    fn deserialize_rename_agent_request() {
        let raw = json!({ "name": "New Agent Name" });
        let req: RenameAgentRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.name, "New Agent Name");
    }

    #[test]
    fn deserialize_rename_agent_request_missing_name() {
        let raw = json!({});
        let result = serde_json::from_value::<RenameAgentRequest>(raw);
        assert!(result.is_err());
    }

    // -- C. Message & session requests ----------------------------------------

    #[test]
    fn deserialize_send_team_message_request() {
        let raw = json!({ "content": "Hello team!" });
        let req: SendTeamMessageRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.content, "Hello team!");
    }

    #[test]
    fn deserialize_send_team_message_request_missing_content() {
        let raw = json!({});
        let result = serde_json::from_value::<SendTeamMessageRequest>(raw);
        assert!(result.is_err());
    }

    #[test]
    fn deserialize_send_agent_message_request() {
        let raw = json!({ "content": "Do this task" });
        let req: SendAgentMessageRequest = serde_json::from_value(raw).unwrap();
        assert_eq!(req.content, "Do this task");
    }

    #[test]
    fn deserialize_send_agent_message_request_missing_content() {
        let raw = json!({});
        let result = serde_json::from_value::<SendAgentMessageRequest>(raw);
        assert!(result.is_err());
    }

    // -- D. Response DTOs -----------------------------------------------------

    #[test]
    fn serialize_team_agent_response_snake_case() {
        let agent = TeamAgentResponse {
            slot_id: "slot-1".into(),
            assistant_name: "Lead Agent".into(),
            name: "Lead Agent".into(),
            role: "lead".into(),
            deputy: false,
            conversation_id: "conv-1".into(),
            assistant_backend: "acp".into(),
            backend: "acp".into(),
            icon: Some("/api/assets/logos/ai-major/claude.svg".into()),
            model: "claude".into(),
            assistant_id: Some("assistant-x".into()),
            status: Some("idle".into()),
            pending_confirmations: 2,
            leader_context_reset: TeamContextResetCapability::default(),
            context_reset_state: None,
            context_reset: TeamContextResetCapability {
                supported: true,
                availability: TeamContextResetAvailability::Ready,
            },
            awaiting_context_reset: false,
            compaction_count: 0,
            context_warning: TeamContextWarningLevel::None,
            completed_module_task_id: None,
            completed_module_subject: None,
            context_reset_epoch: 0,
            auto_reset_attempted_epoch: None,
            auto_reset_blocked_reason: None,
            last_auto_idle_reset: None,
            auto_reset_candidate_paths: Vec::new(),
        };
        let json = serde_json::to_value(&agent).unwrap();
        assert_eq!(json["slot_id"], "slot-1");
        assert_eq!(json["assistant_name"], "Lead Agent");
        assert_eq!(json["name"], "Lead Agent");
        assert_eq!(json["role"], "lead");
        assert_eq!(json["conversation_id"], "conv-1");
        assert_eq!(json["assistant_backend"], "acp");
        assert_eq!(json["backend"], "acp");
        assert_eq!(json["icon"], "/api/assets/logos/ai-major/claude.svg");
        assert_eq!(json["model"], "claude");
        assert_eq!(json["assistant_id"], "assistant-x");
        assert!(json.get("custom_agent_id").is_none());
        assert_eq!(json["status"], "idle");
        assert_eq!(json["pending_confirmations"], 2);
    }

    #[test]
    fn serialize_team_agent_response_optional_fields_omitted() {
        let agent = TeamAgentResponse {
            slot_id: "slot-2".into(),
            assistant_name: "Worker".into(),
            name: "Worker".into(),
            role: "teammate".into(),
            deputy: false,
            conversation_id: "conv-2".into(),
            assistant_backend: "acp".into(),
            backend: "acp".into(),
            icon: None,
            model: "claude".into(),
            assistant_id: None,
            status: None,
            pending_confirmations: 0,
            leader_context_reset: TeamContextResetCapability::default(),
            context_reset_state: None,
            context_reset: TeamContextResetCapability {
                supported: true,
                availability: TeamContextResetAvailability::Dormant,
            },
            awaiting_context_reset: false,
            compaction_count: 0,
            context_warning: TeamContextWarningLevel::None,
            completed_module_task_id: None,
            completed_module_subject: None,
            context_reset_epoch: 0,
            auto_reset_attempted_epoch: None,
            auto_reset_blocked_reason: None,
            last_auto_idle_reset: None,
            auto_reset_candidate_paths: Vec::new(),
        };
        let json = serde_json::to_value(&agent).unwrap();
        assert!(json.get("icon").is_none());
        assert!(json.get("custom_agent_id").is_none());
        assert!(json.get("status").is_none());
    }

    #[test]
    fn serialize_team_response_snake_case() {
        let team = TeamResponse {
            id: "team-1".into(),
            name: "Alpha".into(),
            workspace: "/workspace/team-1".into(),
            assistants: vec![TeamAgentResponse {
                slot_id: "slot-1".into(),
                assistant_name: "Lead".into(),
                name: "Lead".into(),
                role: "lead".into(),
                deputy: false,
                conversation_id: "conv-1".into(),
                assistant_backend: "acp".into(),
                backend: "acp".into(),
                icon: Some("/api/assets/logos/ai-major/claude.svg".into()),
                model: "claude".into(),
                assistant_id: Some("assistant-x".into()),
                status: None,
                pending_confirmations: 0,
                leader_context_reset: TeamContextResetCapability::default(),
                context_reset_state: None,
                context_reset: TeamContextResetCapability {
                    supported: false,
                    availability: TeamContextResetAvailability::LeaderNotTargetable,
                },
                awaiting_context_reset: false,
                compaction_count: 0,
                context_warning: TeamContextWarningLevel::None,
                completed_module_task_id: None,
                completed_module_subject: None,
                context_reset_epoch: 0,
                auto_reset_attempted_epoch: None,
                auto_reset_blocked_reason: None,
                last_auto_idle_reset: None,
                auto_reset_candidate_paths: Vec::new(),
            }],
            leader_assistant_id: Some("slot-1".into()),
            created_at: 1700000000000,
            updated_at: 1700001000000,
        };
        let json = serde_json::to_value(&team).unwrap();
        assert_eq!(json["id"], "team-1");
        assert_eq!(json["name"], "Alpha");
        assert_eq!(json["workspace"], "/workspace/team-1");
        assert_eq!(json["leader_assistant_id"], "slot-1");
        assert_eq!(json["created_at"], 1700000000000_i64);
        assert_eq!(json["updated_at"], 1700001000000_i64);
        assert_eq!(json["assistants"].as_array().unwrap().len(), 1);
        assert_eq!(json["assistants"][0]["slot_id"], "slot-1");
    }

    #[test]
    fn serialize_team_response_no_lead() {
        let team = TeamResponse {
            id: "team-2".into(),
            name: "Beta".into(),
            workspace: String::new(),
            assistants: vec![],
            leader_assistant_id: None,
            created_at: 1700000000000,
            updated_at: 1700000000000,
        };
        let json = serde_json::to_value(&team).unwrap();
        assert!(json.get("leader_assistant_id").is_none());
        assert!(json["assistants"].as_array().unwrap().is_empty());
    }

    // -- E. WebSocket event payloads ------------------------------------------

    #[test]
    fn serialize_team_agent_status_payload() {
        let payload = TeamAgentStatusPayload {
            team_id: "team-1".into(),
            slot_id: "slot-1".into(),
            status: "working".into(),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["team_id"], "team-1");
        assert_eq!(json["slot_id"], "slot-1");
        assert_eq!(json["status"], "working");
    }

    #[test]
    fn serialize_team_agent_spawned_payload() {
        let payload = TeamAgentSpawnedPayload {
            team_id: "team-1".into(),
            assistant: TeamAgentResponse {
                slot_id: "slot-3".into(),
                assistant_name: "Dynamic Worker".into(),
                name: "Dynamic Worker".into(),
                role: "teammate".into(),
                deputy: false,
                conversation_id: "conv-3".into(),
                assistant_backend: "claude".into(),
                backend: "claude".into(),
                icon: Some("/api/assets/logos/ai-major/claude.svg".into()),
                model: "opus".into(),
                assistant_id: None,
                status: Some("idle".into()),
                pending_confirmations: 0,
                leader_context_reset: TeamContextResetCapability::default(),
                context_reset_state: None,
                context_reset: TeamContextResetCapability {
                    supported: true,
                    availability: TeamContextResetAvailability::Ready,
                },
                awaiting_context_reset: false,
                compaction_count: 0,
                context_warning: TeamContextWarningLevel::None,
                completed_module_task_id: None,
                completed_module_subject: None,
                context_reset_epoch: 0,
                auto_reset_attempted_epoch: None,
                auto_reset_blocked_reason: None,
                last_auto_idle_reset: None,
                auto_reset_candidate_paths: Vec::new(),
            },
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["team_id"], "team-1");
        assert_eq!(json["assistant"]["slot_id"], "slot-3");
        assert_eq!(json["assistant"]["name"], "Dynamic Worker");
        assert_eq!(json["assistant"]["role"], "teammate");
        assert_eq!(json["assistant"]["status"], "idle");
    }

    #[test]
    fn serialize_team_agent_removed_payload() {
        let payload = TeamAgentRemovedPayload {
            team_id: "team-1".into(),
            slot_id: "slot-2".into(),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["team_id"], "team-1");
        assert_eq!(json["slot_id"], "slot-2");
    }

    #[test]
    fn serialize_team_agent_renamed_payload() {
        let payload = TeamAgentRenamedPayload {
            team_id: "team-1".into(),
            slot_id: "slot-1".into(),
            name: "Renamed Agent".into(),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["team_id"], "team-1");
        assert_eq!(json["slot_id"], "slot-1");
        assert_eq!(json["name"], "Renamed Agent");
    }

    // -- Roundtrip tests ------------------------------------------------------

    #[test]
    fn team_agent_response_roundtrip() {
        let agent = TeamAgentResponse {
            slot_id: "slot-1".into(),
            assistant_name: "Agent".into(),
            name: "Agent".into(),
            role: "lead".into(),
            deputy: false,
            conversation_id: "conv-1".into(),
            assistant_backend: "acp".into(),
            backend: "acp".into(),
            icon: Some("/api/assets/logos/ai-major/claude.svg".into()),
            model: "claude".into(),
            assistant_id: Some("custom-1".into()),
            status: Some("working".into()),
            pending_confirmations: 1,
            leader_context_reset: TeamContextResetCapability::default(),
            context_reset_state: None,
            context_reset: TeamContextResetCapability {
                supported: false,
                availability: TeamContextResetAvailability::LeaderNotTargetable,
            },
            awaiting_context_reset: false,
            compaction_count: 0,
            context_warning: TeamContextWarningLevel::None,
            completed_module_task_id: None,
            completed_module_subject: None,
            context_reset_epoch: 0,
            auto_reset_attempted_epoch: None,
            auto_reset_blocked_reason: None,
            last_auto_idle_reset: None,
            auto_reset_candidate_paths: Vec::new(),
        };
        let json = serde_json::to_string(&agent).unwrap();
        let parsed: TeamAgentResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, agent);
    }

    #[test]
    fn team_response_roundtrip() {
        let team = TeamResponse {
            id: "team-1".into(),
            name: "Alpha".into(),
            workspace: "/workspace/team-1".into(),
            assistants: vec![
                TeamAgentResponse {
                    slot_id: "s1".into(),
                    assistant_name: "Lead".into(),
                    name: "Lead".into(),
                    role: "lead".into(),
                    deputy: false,
                    conversation_id: "c1".into(),
                    assistant_backend: "acp".into(),
                    backend: "acp".into(),
                    icon: None,
                    model: "claude".into(),
                    assistant_id: None,
                    status: None,
                    pending_confirmations: 0,
                    leader_context_reset: TeamContextResetCapability::default(),
                    context_reset_state: None,
                    context_reset: TeamContextResetCapability {
                        supported: false,
                        availability: TeamContextResetAvailability::LeaderNotTargetable,
                    },
                    awaiting_context_reset: false,
                    compaction_count: 0,
                    context_warning: TeamContextWarningLevel::None,
                    completed_module_task_id: None,
                    completed_module_subject: None,
                    context_reset_epoch: 0,
                    auto_reset_attempted_epoch: None,
                    auto_reset_blocked_reason: None,
                    last_auto_idle_reset: None,
                    auto_reset_candidate_paths: Vec::new(),
                },
                TeamAgentResponse {
                    slot_id: "s2".into(),
                    assistant_name: "Worker".into(),
                    name: "Worker".into(),
                    role: "teammate".into(),
                    deputy: false,
                    conversation_id: "c2".into(),
                    assistant_backend: "acp".into(),
                    backend: "acp".into(),
                    icon: Some("/api/assets/logos/tools/coding/codex.svg".into()),
                    model: "claude".into(),
                    assistant_id: Some("x".into()),
                    status: Some("idle".into()),
                    pending_confirmations: 3,
                    leader_context_reset: TeamContextResetCapability::default(),
                    context_reset_state: None,
                    context_reset: TeamContextResetCapability {
                        supported: true,
                        availability: TeamContextResetAvailability::Ready,
                    },
                    awaiting_context_reset: false,
                    compaction_count: 0,
                    context_warning: TeamContextWarningLevel::None,
                    completed_module_task_id: None,
                    completed_module_subject: None,
                    context_reset_epoch: 0,
                    auto_reset_attempted_epoch: None,
                    auto_reset_blocked_reason: None,
                    last_auto_idle_reset: None,
                    auto_reset_candidate_paths: Vec::new(),
                },
            ],
            leader_assistant_id: Some("s1".into()),
            created_at: 1000,
            updated_at: 2000,
        };
        let json = serde_json::to_string(&team).unwrap();
        let parsed: TeamResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, team);
    }

    #[test]
    fn team_agent_status_payload_roundtrip() {
        let payload = TeamAgentStatusPayload {
            team_id: "t1".into(),
            slot_id: "s1".into(),
            status: "thinking".into(),
        };
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: TeamAgentStatusPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, payload);
    }

    #[test]
    fn team_agent_spawned_payload_roundtrip() {
        let payload = TeamAgentSpawnedPayload {
            team_id: "t1".into(),
            assistant: TeamAgentResponse {
                slot_id: "s3".into(),
                assistant_name: "New".into(),
                name: "New".into(),
                role: "teammate".into(),
                deputy: false,
                conversation_id: "c3".into(),
                assistant_backend: "claude".into(),
                backend: "claude".into(),
                icon: None,
                model: "sonnet".into(),
                assistant_id: None,
                status: None,
                pending_confirmations: 0,
                leader_context_reset: TeamContextResetCapability::default(),
                context_reset_state: None,
                context_reset: TeamContextResetCapability {
                    supported: true,
                    availability: TeamContextResetAvailability::Dormant,
                },
                awaiting_context_reset: false,
                compaction_count: 0,
                context_warning: TeamContextWarningLevel::None,
                completed_module_task_id: None,
                completed_module_subject: None,
                context_reset_epoch: 0,
                auto_reset_attempted_epoch: None,
                auto_reset_blocked_reason: None,
                last_auto_idle_reset: None,
                auto_reset_candidate_paths: Vec::new(),
            },
        };
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: TeamAgentSpawnedPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, payload);
    }

    #[test]
    fn context_reset_outcome_and_notice_use_the_final_wire_contract() {
        let outcome = TeamContextResetResponse {
            reset_status: TeamContextResetStatus::Completed,
            runtime_status: TeamContextResetRuntimeStatus::Failed,
            state: ContextResetReceipt {
                request_id: "reset-1".into(),
                binding_state: crate::ContextBindingState::AnchorClearedAwaitingFirstTurn,
                new_backend_session_id: None,
                handoff_state: crate::ContextHandoffState::None,
                handoff_path: None,
                preserved_unread_count: 3,
                boot_generation: "42".into(),
                state_version: 1,
                failure_reason: None,
            },
        };
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            json!({
                "reset_status": "completed",
                "runtime_status": "failed",
                "preserved_unread_count": 3,
                "request_id": "reset-1",
                "binding_state": "anchor_cleared_awaiting_first_turn",
                "new_backend_session_id": null,
                "handoff_state": "none",
                "boot_generation": "42",
                "state_version": 1,
            })
        );

        let notice = TeamContextResetNotice {
            last_auto_idle_reset: None,
            kind: "context_reset".into(),
            member_name: "Writer".into(),
            runtime_status: TeamContextResetRuntimeStatus::Ready,
        };
        assert_eq!(
            serde_json::to_value(notice).unwrap(),
            json!({
                "kind": "context_reset",
                "member_name": "Writer",
                "runtime_status": "ready",
            })
        );

        let dormant_notice = TeamContextResetNotice {
            last_auto_idle_reset: None,
            kind: "context_reset".into(),
            member_name: "Sleeper".into(),
            runtime_status: TeamContextResetRuntimeStatus::Dormant,
        };
        assert_eq!(
            serde_json::to_value(&dormant_notice).unwrap(),
            json!({
                "kind": "context_reset",
                "member_name": "Sleeper",
                "runtime_status": "dormant",
            })
        );
        assert_eq!(
            serde_json::from_value::<TeamContextResetRuntimeStatus>(json!("dormant")).unwrap(),
            TeamContextResetRuntimeStatus::Dormant
        );
    }

    #[test]
    fn team_agent_removed_payload_roundtrip() {
        let payload = TeamAgentRemovedPayload {
            team_id: "t1".into(),
            slot_id: "s2".into(),
        };
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: TeamAgentRemovedPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, payload);
    }

    #[test]
    fn team_agent_renamed_payload_roundtrip() {
        let payload = TeamAgentRenamedPayload {
            team_id: "t1".into(),
            slot_id: "s1".into(),
            name: "Renamed".into(),
        };
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: TeamAgentRenamedPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, payload);
    }

    // -- Deserialize from snake_case JSON (matching Rust field names) -----------

    #[test]
    fn deserialize_team_agent_response_from_snake_case() {
        let raw = json!({
            "slot_id": "s1",
            "name": "Agent",
            "role": "lead",
            "conversation_id": "c1",
            "backend": "acp",
            "model": "claude",
            "custom_agent_id": "cust-1",
            "status": "idle",
            "context_reset": {
                "supported": false,
                "availability": "leader_not_targetable"
            }
        });
        let agent: TeamAgentResponse = serde_json::from_value(raw).unwrap();
        assert_eq!(agent.slot_id, "s1");
        assert_eq!(agent.conversation_id, "c1");
        assert_eq!(agent.assistant_id.as_deref(), Some("cust-1"));
        assert_eq!(agent.status.as_deref(), Some("idle"));
        assert_eq!(agent.pending_confirmations, 0);
        assert_eq!(
            agent.context_reset,
            TeamContextResetCapability {
                supported: false,
                availability: TeamContextResetAvailability::LeaderNotTargetable,
            }
        );
    }

    #[test]
    fn deserialize_team_response_from_snake_case() {
        let raw = json!({
            "id": "team-1",
            "name": "Alpha",
            "agents": [],
            "lead_agent_id": "s1",
            "created_at": 1000,
            "updated_at": 2000
        });
        let team: TeamResponse = serde_json::from_value(raw).unwrap();
        assert_eq!(team.id, "team-1");
        assert!(team.assistants.is_empty());
        assert_eq!(team.leader_assistant_id.as_deref(), Some("s1"));
        assert_eq!(team.created_at, 1000);
    }

    // -- F. TeamSessionStatus / TeamSessionPhase serde roundtrip -----------------

    fn assert_session_status_roundtrip(status: TeamSessionStatus, wire: &str) {
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json, serde_json::Value::String(wire.into()));
        let parsed: TeamSessionStatus = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, status);
    }

    fn assert_session_phase_roundtrip(phase: TeamSessionPhase, wire: &str) {
        let json = serde_json::to_value(&phase).unwrap();
        assert_eq!(json, serde_json::Value::String(wire.into()));
        let parsed: TeamSessionPhase = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, phase);
    }

    #[test]
    fn team_session_status_roundtrips() {
        assert_session_status_roundtrip(TeamSessionStatus::Starting, "starting");
        assert_session_status_roundtrip(TeamSessionStatus::Ready, "ready");
        assert_session_status_roundtrip(TeamSessionStatus::Failed, "failed");
        assert_session_status_roundtrip(TeamSessionStatus::Stopped, "stopped");
    }

    #[test]
    fn team_session_phase_roundtrips() {
        assert_session_phase_roundtrip(TeamSessionPhase::LoadingTeam, "loading_team");
        assert_session_phase_roundtrip(TeamSessionPhase::StartingBridge, "starting_bridge");
        assert_session_phase_roundtrip(TeamSessionPhase::AttachingAgents, "attaching_agents");
        assert_session_phase_roundtrip(TeamSessionPhase::Recovering, "recovering");
    }

    // -- G. TeamSessionStatusPayload & TeammateMessagePayload --------------------

    #[test]
    fn serialize_team_session_status_payload_all_fields_present() {
        let payload = TeamSessionStatusPayload {
            team_id: "team-1".into(),
            status: TeamSessionStatus::Ready,
            phase: Some(TeamSessionPhase::Recovering),
            server_count: Some(7),
            error: Some("boom".into()),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["team_id"], "team-1");
        assert_eq!(json["status"], "ready");
        assert_eq!(json["phase"], "recovering");
        assert_eq!(json["server_count"], 7);
        assert_eq!(json["error"], "boom");
    }

    #[test]
    fn serialize_team_session_status_payload_optional_fields_omitted() {
        let payload = TeamSessionStatusPayload {
            team_id: "team-1".into(),
            status: TeamSessionStatus::Starting,
            phase: None,
            server_count: None,
            error: None,
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["team_id"], "team-1");
        assert_eq!(json["status"], "starting");
        assert!(json.get("phase").is_none());
        assert!(json.get("server_count").is_none());
        assert!(json.get("error").is_none());
    }

    #[test]
    fn serialize_teammate_message_payload_all_fields_present() {
        let payload = TeammateMessagePayload {
            conversation_id: "conv-9".into(),
            content: "ping".into(),
            from_slot_id: "slot-1".into(),
            from_name: "Lead".into(),
        };
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["conversation_id"], "conv-9");
        assert_eq!(json["content"], "ping");
        assert_eq!(json["from_slot_id"], "slot-1");
        assert_eq!(json["from_name"], "Lead");
    }

    #[test]
    fn slot_work_activity_is_additive() {
        let mut old = serde_json::to_value(active_slot_work()).unwrap();
        assert!(old.get("active_turn_activity").is_none() && old.get("last_turn_end").is_none());
        assert_eq!(
            serde_json::from_value::<TeamSlotWorkPayload>(old.clone()).unwrap(),
            active_slot_work()
        );
        old["active_turn_activity"] =
            serde_json::json!({"phase":"tool_running","tool_count":1,"tool_name":"shell","since_ms":12});
        old["last_turn_end"] =
            serde_json::json!({"turn_id":"t","cause":"turn_stalled","at_ms":32,"reset_deferred":"unread"});
        let parsed: TeamSlotWorkPayload = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), old);
    }

    #[test]
    fn active_turn_backlog_round_trips_without_changing_legacy_slots() {
        let mut value = serde_json::to_value(active_slot_work()).unwrap();
        assert!(value.get("active_turn_backlog").is_none());
        value["active_turn_backlog"] = serde_json::json!({"oldest_queued_at_ms": 123, "count": 2});
        let parsed: TeamSlotWorkPayload = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), value);
    }

    fn active_slot_work() -> TeamSlotWorkPayload {
        TeamSlotWorkPayload {
            active_turn_backlog: None,
            active_turn_activity: None,
            last_turn_end: None,
            slot_id: "lead-1".into(),
            role: TeamRunTargetRole::Lead,
            state: TeamSlotWorkState::Running,
            queued_foreground_count: 2,
            queued_background_count: 1,
            active_turn_id: Some("turn-1".into()),
            active_turn_started_at_ms: Some(10),
            active_turn_elapsed_ms: Some(25),
            active_turn_slow: Some(false),
            active_turn_slow_threshold_ms: Some(600_000),
            blocked_reason: None,
            team_run_id: Some("run-1".into()),
        }
    }

    fn active_run_payload() -> TeamRunPayload {
        TeamRunPayload {
            team_id: "team-1".into(),
            team_run_id: "run-1".into(),
            source: TeamRunSource::UserMessage,
            has_user_intervention: true,
            target_slot_id: "lead-1".into(),
            target_role: TeamRunTargetRole::Lead,
            status: TeamRunStatus::Running,
            queued_intent_count: 2,
            starting_batch_count: 0,
            running_batch_count: 1,
            active_enqueue_lease_count: 0,
            slot_work: vec![active_slot_work()],
        }
    }

    #[test]
    fn team_run_source_serializes_snake_case() {
        assert_eq!(
            serde_json::to_value(TeamRunSource::UserMessage).unwrap(),
            serde_json::json!("user_message")
        );
    }

    #[test]
    fn team_slot_work_payload_serializes_authoritative_coordinator_state() {
        assert_eq!(
            serde_json::to_value(active_slot_work()).unwrap(),
            serde_json::json!({
                "slot_id": "lead-1",
                "role": "lead",
                "state": "running",
                "queued_foreground_count": 2,
                "queued_background_count": 1,
                "active_turn_id": "turn-1",
                "active_turn_started_at_ms": 10,
                "active_turn_elapsed_ms": 25,
                "active_turn_slow": false,
                "active_turn_slow_threshold_ms": 600000,
                "blocked_reason": null,
                "team_run_id": "run-1"
            })
        );
    }

    #[test]
    fn team_run_payload_serializes_authoritative_work_counts() {
        let value = serde_json::to_value(active_run_payload()).unwrap();
        assert_eq!(value["queued_intent_count"], 2);
        assert_eq!(value["running_batch_count"], 1);
        assert_eq!(value["slot_work"][0]["state"], "running");
        assert!(value.get("content").is_none());
    }

    #[test]
    fn team_run_ack_embeds_the_complete_run_snapshot() {
        let ack = TeamRunAckResponse {
            enqueue_status: TeamMessageEnqueueStatus::Queued,
            message_id: "message-1".into(),
            run: active_run_payload(),
        };

        let value = serde_json::to_value(ack).unwrap();
        assert_eq!(value["enqueue_status"], "queued");
        assert_eq!(value["message_id"], "message-1");
        assert_eq!(value["run"]["team_run_id"], "run-1");
        assert_eq!(value["run"]["slot_work"][0]["active_turn_id"], "turn-1");
    }

    #[test]
    fn team_run_state_response_keeps_global_slot_work_without_active_run() {
        let value = serde_json::to_value(TeamRunStateResponse {
            session_generation: Some("generation-1".into()),
            active_run: None,
            slot_work: vec![active_slot_work()],
        })
        .unwrap();

        assert_eq!(value["session_generation"], "generation-1");
        assert!(value["active_run"].is_null());
        assert_eq!(value["slot_work"][0]["slot_id"], "lead-1");
    }

    #[test]
    fn team_slot_work_block_reasons_serialize_snake_case() {
        assert_eq!(
            serde_json::to_value(TeamSlotBlockedReason::RuntimeStarting).unwrap(),
            serde_json::json!("runtime_starting")
        );
        assert_eq!(
            serde_json::to_value(TeamSlotBlockedReason::SessionStopped).unwrap(),
            serde_json::json!("session_stopped")
        );
    }

    #[test]
    fn team_send_message_queued_response_serializes_authoritative_target() {
        let response = TeamSendMessageQueuedResponse {
            team_run_id: Some("run-1".into()),
            target: active_slot_work(),
        };
        let value = serde_json::to_value(response).unwrap();

        assert_eq!(value["team_run_id"], "run-1");
        assert_eq!(value["target"]["state"], "running");
        assert_eq!(value["target"]["queued_foreground_count"], 2);
    }

    #[test]
    fn team_session_binding_decodes_persisted_extra_contract() {
        let extra = serde_json::json!({
            "teamId": "team-1",
            "slot_id": "lead-1",
            "role": "lead",
            "backend": "claude",
            "session_mode": "full_auto",
            "current_model_id": "opus",
            "team_mcp_stdio_config": {
                "team_id": "team-1",
                "port": 4242,
                "token": "token",
                "slot_id": "lead-1",
                "binary_path": "/tmp/aioncore"
            }
        });

        let binding = TeamSessionBinding::from_extra_value(&extra).unwrap().unwrap();

        assert_eq!(binding.team_id, "team-1");
        assert_eq!(binding.slot_id.as_deref(), Some("lead-1"));
        assert_eq!(binding.role.as_deref(), Some("lead"));
        assert_eq!(binding.runtime_seed.backend.as_deref(), Some("claude"));
        assert_eq!(binding.runtime_seed.session_mode.as_deref(), Some("full_auto"));
        assert_eq!(binding.runtime_seed.current_model_id.as_deref(), Some("opus"));
        let mcp = binding.mcp.unwrap();
        assert_eq!(mcp.stdio.team_id, "team-1");
        assert_eq!(mcp.stdio.slot_id, "lead-1");
    }

    #[test]
    fn team_session_binding_ignores_missing_or_blank_team_marker() {
        assert!(
            TeamSessionBinding::from_extra_value(&serde_json::json!({}))
                .unwrap()
                .is_none()
        );
        assert!(
            TeamSessionBinding::from_extra_value(&serde_json::json!({"teamId": "  "}))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn team_session_binding_marker_reader_extracts_team_id_only() {
        let extra = r#"{"teamId":"team-9","team_mcp_stdio_config":{"invalid":true}}"#;
        assert_eq!(
            TeamSessionBinding::team_id_marker_from_extra_str(extra).as_deref(),
            Some("team-9")
        );
    }

    #[test]
    fn team_agent_runtime_status_dormant_serializes_snake_case() {
        assert_eq!(
            serde_json::to_value(TeamAgentRuntimeStatus::Dormant).unwrap(),
            json!("dormant")
        );
        let parsed: TeamAgentRuntimeStatus = serde_json::from_value(json!("dormant")).unwrap();
        assert_eq!(parsed, TeamAgentRuntimeStatus::Dormant);
    }

    #[test]
    fn interrupt_request_defaults_to_retaining_the_existing_queue() {
        let request: InterruptTeamAgentRequest = serde_json::from_value(json!({
            "message": "corrected requirement"
        }))
        .unwrap();
        assert_eq!(request.queued_policy, TeamQueuedPolicy::Retain);
        assert!(request.files.is_none());
        assert!(request.reason.is_none());
    }

    // -- G. Team activity read DTOs & events ----------------------------------

    #[test]
    fn team_mailbox_message_response_field_names_and_roundtrip() {
        let resp = TeamMailboxMessageResponse {
            id: "m1".into(),
            team_id: "t1".into(),
            from_agent_id: "a2".into(),
            to_agent_id: "a1".into(),
            msg_type: "message".into(),
            content: "hello".into(),
            summary: Some("hi".into()),
            files: vec!["/tmp/a.txt".into()],
            read: false,
            created_at: 1000,
        };
        let value = serde_json::to_value(&resp).unwrap();
        assert_eq!(value["id"], json!("m1"));
        assert_eq!(value["team_id"], json!("t1"));
        assert_eq!(value["from_agent_id"], json!("a2"));
        assert_eq!(value["to_agent_id"], json!("a1"));
        assert_eq!(value["msg_type"], json!("message"));
        assert_eq!(value["summary"], json!("hi"));
        assert_eq!(value["files"], json!(["/tmp/a.txt"]));
        assert_eq!(value["read"], json!(false));
        assert_eq!(value["created_at"], json!(1000));
        let restored: TeamMailboxMessageResponse = serde_json::from_value(value).unwrap();
        assert_eq!(restored, resp);
    }

    #[test]
    fn team_task_response_field_names_and_roundtrip_no_metadata() {
        let resp = TeamTaskResponse {
            id: "tk1".into(),
            team_id: "t1".into(),
            subject: "Build".into(),
            description: None,
            status: "in_progress".into(),
            owner: Some("a1".into()),
            blocked_by: vec!["tk0".into()],
            blocks: vec!["tk2".into()],
            created_at: 1,
            updated_at: 2,
        };
        let value = serde_json::to_value(&resp).unwrap();
        assert_eq!(value["status"], json!("in_progress"));
        assert_eq!(value["blocked_by"], json!(["tk0"]));
        assert_eq!(value["blocks"], json!(["tk2"]));
        assert!(value.get("metadata").is_none(), "metadata must not be exposed");
        let restored: TeamTaskResponse = serde_json::from_value(value).unwrap();
        assert_eq!(restored, resp);
    }

    #[test]
    fn team_mailbox_change_serializes_snake_case() {
        assert_eq!(
            serde_json::to_value(TeamMailboxChange::Created).unwrap(),
            json!("created")
        );
        assert_eq!(serde_json::to_value(TeamMailboxChange::Read).unwrap(), json!("read"));
        let parsed: TeamMailboxChange = serde_json::from_value(json!("read")).unwrap();
        assert_eq!(parsed, TeamMailboxChange::Read);
    }

    #[test]
    fn team_task_change_serializes_snake_case() {
        assert_eq!(serde_json::to_value(TeamTaskChange::Created).unwrap(), json!("created"));
        assert_eq!(serde_json::to_value(TeamTaskChange::Updated).unwrap(), json!("updated"));
        let parsed: TeamTaskChange = serde_json::from_value(json!("updated")).unwrap();
        assert_eq!(parsed, TeamTaskChange::Updated);
    }

    #[test]
    fn team_task_changed_payload_shape() {
        let payload = TeamTaskChangedPayload {
            team_id: "t1".into(),
            task: TeamTaskResponse {
                id: "tk1".into(),
                team_id: "t1".into(),
                subject: "Build".into(),
                description: None,
                status: "pending".into(),
                owner: None,
                blocked_by: vec![],
                blocks: vec![],
                created_at: 1,
                updated_at: 1,
            },
            change: TeamTaskChange::Created,
        };
        let value = serde_json::to_value(&payload).unwrap();
        assert_eq!(value["team_id"], json!("t1"));
        assert_eq!(value["change"], json!("created"));
        assert_eq!(value["task"]["id"], json!("tk1"));
        let restored: TeamTaskChangedPayload = serde_json::from_value(value).unwrap();
        assert_eq!(restored, payload);
    }

    #[test]
    fn team_mailbox_changed_payload_shape() {
        let payload = TeamMailboxChangedPayload {
            team_id: "t1".into(),
            message: TeamMailboxMessageResponse {
                id: "m1".into(),
                team_id: "t1".into(),
                from_agent_id: "a2".into(),
                to_agent_id: "a1".into(),
                msg_type: "message".into(),
                content: "hi".into(),
                summary: None,
                files: vec![],
                read: true,
                created_at: 1,
            },
            change: TeamMailboxChange::Read,
        };
        let value = serde_json::to_value(&payload).unwrap();
        assert_eq!(value["team_id"], json!("t1"));
        assert_eq!(value["change"], json!("read"));
        assert_eq!(value["message"]["id"], json!("m1"));
        assert_eq!(value["message"]["read"], json!(true));
        let restored: TeamMailboxChangedPayload = serde_json::from_value(value).unwrap();
        assert_eq!(restored, payload);
    }

    #[test]
    fn team_context_governance_dtos_preserve_wire_contract_and_backwards_compatibility() {
        assert_eq!(
            serde_json::to_value(TeamContextWarningLevel::None).unwrap(),
            json!("none")
        );
        assert_eq!(
            serde_json::to_value(TeamContextWarningLevel::Yellow).unwrap(),
            json!("yellow")
        );

        // Old TeamAgentResponse JSON without governance fields deserializes with safe defaults.
        let legacy_agent = json!({
            "slot_id": "worker-1",
            "name": "Worker",
            "role": "teammate",
            "conversation_id": "conv-1",
            "backend": "claude",
            "model": "sonnet",
            "context_reset": { "supported": true, "availability": "ready" }
        });
        let parsed: TeamAgentResponse = serde_json::from_value(legacy_agent).unwrap();
        assert!(!parsed.awaiting_context_reset);
        assert_eq!(parsed.compaction_count, 0);
        assert_eq!(parsed.context_warning, TeamContextWarningLevel::None);
        assert!(parsed.completed_module_task_id.is_none());
        assert!(parsed.completed_module_subject.is_none());
        assert_eq!(parsed.context_reset_epoch, 0);

        let serialized = serde_json::to_value(&parsed).unwrap();
        assert!(serialized.get("completed_module_task_id").is_none());
        assert!(serialized.get("completed_module_subject").is_none());
        assert!(serialized.get("auto_reset_attempted_epoch").is_none());
        assert!(serialized.get("auto_reset_blocked_reason").is_none());
        assert!(serialized.get("auto_reset_candidate_paths").is_none());

        for (reason, wire) in [
            (AutoResetBlockReason::MissingPath, "missing_path"),
            (AutoResetBlockReason::AmbiguousPaths, "ambiguous_paths"),
            (AutoResetBlockReason::UnreadableFile, "unreadable_file"),
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), json!(wire));
            assert_eq!(
                serde_json::from_value::<AutoResetBlockReason>(json!(wire)).unwrap(),
                reason
            );
        }

        let blocked = TeamAgentResponse {
            auto_reset_attempted_epoch: Some(1),
            auto_reset_blocked_reason: Some(AutoResetBlockReason::AmbiguousPaths),
            last_auto_idle_reset: None,
            auto_reset_candidate_paths: vec!["a.md".into(), "b.md".into()],
            ..parsed
        };
        let blocked_json = serde_json::to_value(&blocked).unwrap();
        assert_eq!(blocked_json["auto_reset_attempted_epoch"], 1);
        assert_eq!(blocked_json["auto_reset_blocked_reason"], "ambiguous_paths");
        assert_eq!(blocked_json["auto_reset_candidate_paths"], json!(["a.md", "b.md"]));
        assert_eq!(
            serde_json::from_value::<TeamAgentResponse>(blocked_json).unwrap(),
            blocked
        );

        let legacy_event: TeamAgentGovernanceChangedEvent = serde_json::from_value(json!({
            "team_id": "team-1",
            "slot_id": "worker-1",
            "awaiting_context_reset": true,
            "context_reset_epoch": 1
        }))
        .unwrap();
        assert_eq!(legacy_event.auto_reset_attempted_epoch, None);
        assert_eq!(legacy_event.auto_reset_blocked_reason, None);
        assert!(legacy_event.auto_reset_candidate_paths.is_empty());

        // TeamAgentGovernanceChangedEvent serializes exact keys and preserves explicit null on unlock.
        let locked_evt = TeamAgentGovernanceChangedEvent {
            team_id: "team-1".into(),
            slot_id: "worker-1".into(),
            awaiting_context_reset: true,
            completed_module_task_id: Some("tk-1".into()),
            completed_module_subject: Some("Module A".into()),
            context_reset_epoch: 1,
            compaction_count: 0,
            context_warning: TeamContextWarningLevel::None,
            auto_reset_attempted_epoch: Some(1),
            auto_reset_blocked_reason: Some(AutoResetBlockReason::AmbiguousPaths),
            last_auto_idle_reset: None,
            auto_reset_candidate_paths: vec!["a.md".into(), "b.md".into()],
        };
        assert_eq!(
            serde_json::to_value(&locked_evt).unwrap(),
            json!({
                "team_id": "team-1",
                "slot_id": "worker-1",
                "awaiting_context_reset": true,
                "completed_module_task_id": "tk-1",
                "completed_module_subject": "Module A",
                "context_reset_epoch": 1,
                "compaction_count": 0,
                "context_warning": "none",
                "auto_reset_attempted_epoch": 1,
                "auto_reset_blocked_reason": "ambiguous_paths",
                "auto_reset_candidate_paths": ["a.md", "b.md"]
            })
        );

        let unlocked_evt = TeamAgentGovernanceChangedEvent {
            team_id: "team-1".into(),
            slot_id: "worker-1".into(),
            awaiting_context_reset: false,
            completed_module_task_id: None,
            completed_module_subject: None,
            context_reset_epoch: 2,
            compaction_count: 0,
            context_warning: TeamContextWarningLevel::None,
            auto_reset_attempted_epoch: None,
            auto_reset_blocked_reason: None,
            last_auto_idle_reset: None,
            auto_reset_candidate_paths: Vec::new(),
        };
        let unlocked_json = serde_json::to_value(&unlocked_evt).unwrap();
        assert!(unlocked_json["completed_module_task_id"].is_null());
        assert!(unlocked_json["completed_module_subject"].is_null());
        assert_eq!(
            unlocked_json.get("auto_reset_attempted_epoch"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(
            unlocked_json.get("auto_reset_blocked_reason"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(unlocked_json["auto_reset_candidate_paths"], json!([]));
        let roundtrip: TeamAgentGovernanceChangedEvent = serde_json::from_value(unlocked_json).unwrap();
        assert_eq!(roundtrip, unlocked_evt);

        // TeamAgentContextResetState preserves runtime_status alongside flattened ContextResetReceipt.
        let dormant_state = TeamAgentContextResetState {
            runtime_status: Some(TeamContextResetRuntimeStatus::Dormant),
            state: ContextResetReceipt {
                request_id: "req-dormant".into(),
                binding_state: crate::ContextBindingState::AnchorClearedAwaitingFirstTurn,
                new_backend_session_id: None,
                handoff_state: crate::ContextHandoffState::None,
                handoff_path: None,
                preserved_unread_count: 0,
                boot_generation: "boot-1".into(),
                state_version: 1,
                failure_reason: None,
            },
        };
        let dormant_json = serde_json::to_value(&dormant_state).unwrap();
        assert_eq!(dormant_json["runtime_status"], "dormant");
        assert_eq!(dormant_json["request_id"], "req-dormant");
        let dormant_rt: TeamAgentContextResetState = serde_json::from_value(dormant_json).unwrap();
        assert_eq!(dormant_rt, dormant_state);
    }
}
