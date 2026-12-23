use std::fmt;

use aionui_api_types::{
    AutoResetBlockReason, TeamAgentResponse, TeamContextResetAvailability, TeamContextResetCapability,
    TeamContextWarningLevel, TeamResponse,
};
use aionui_common::TimestampMs;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// TeammateRole
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TeammateRole {
    #[serde(alias = "leader")]
    Lead,
    Teammate,
}

impl fmt::Display for TeammateRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lead => write!(f, "lead"),
            Self::Teammate => write!(f, "teammate"),
        }
    }
}

impl TeammateRole {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "lead" | "leader" => Some(Self::Lead),
            "teammate" => Some(Self::Teammate),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// TeammateStatus
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeammateStatus {
    #[serde(alias = "pending")]
    Idle,
    #[serde(alias = "active")]
    Working,
    Thinking,
    ToolUse,
    #[serde(alias = "completed")]
    Completed,
    #[serde(alias = "failed")]
    Error,
}

impl fmt::Display for TeammateStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => write!(f, "idle"),
            Self::Working => write!(f, "working"),
            Self::Thinking => write!(f, "thinking"),
            Self::ToolUse => write!(f, "tool_use"),
            Self::Completed => write!(f, "completed"),
            Self::Error => write!(f, "error"),
        }
    }
}

impl TeammateStatus {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "idle" | "pending" => Some(Self::Idle),
            "working" | "active" => Some(Self::Working),
            "thinking" => Some(Self::Thinking),
            "tool_use" => Some(Self::ToolUse),
            "completed" => Some(Self::Completed),
            "error" | "failed" => Some(Self::Error),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// ContextGovernanceState
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRulesDelivery {
    pub sha256: String,
    pub requested_at_ms: i64,
}

/// Persisted per-agent context governance state stored inside `teams.agents`
/// JSON (zero SQLx migrations; omitted when default for downgrade safety).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextGovernanceState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto_idle_reset: Option<aionui_api_types::LeaderAutoIdleResetReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_rules_delivery: Option<PendingRulesDelivery>,
    #[serde(default)]
    pub awaiting_context_reset: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_module_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_module_subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locked_at_ms: Option<i64>,
    #[serde(default)]
    pub context_reset_epoch: u64,
    #[serde(default)]
    pub compaction_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yellow_reminded_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deputy_yellow_reminded_level: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deputy_yellow_lead_notified_level: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deputy_yellow_handoff_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_wake_task_ids: Vec<String>,
    #[serde(default)]
    pub fix_pass_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_transcript_baseline_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_attempted_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_blocked_reason: Option<AutoResetBlockReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_reset_candidate_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_turn_started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_last_assistant_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reset_last_outbound_message_id: Option<String>,
}

impl ContextGovernanceState {
    pub(crate) fn clear_auto_reset_attempt(&mut self) {
        self.auto_reset_attempted_epoch = None;
        self.auto_reset_blocked_reason = None;
        self.auto_reset_candidate_paths.clear();
        self.auto_reset_turn_started_at_ms = None;
        self.auto_reset_last_assistant_text = None;
        self.auto_reset_last_outbound_message_id = None;
    }

    pub(crate) fn unlock_after_context_reset(&mut self, bump_epoch: bool) -> Vec<String> {
        self.awaiting_context_reset = false;
        self.completed_module_task_id = None;
        self.completed_module_subject = None;
        self.locked_at_ms = None;
        self.clear_auto_reset_attempt();
        if bump_epoch {
            self.last_auto_idle_reset = None;
            self.pending_rules_delivery = None;
            self.context_reset_epoch = self.context_reset_epoch.saturating_add(1);
            self.compaction_count = 0;
            self.yellow_reminded_epoch = None;
            self.deputy_yellow_reminded_level = None;
            self.deputy_yellow_lead_notified_level = None;
            self.deputy_yellow_handoff_path = None;
            self.agy_transcript_baseline_count = None;
        }
        self.deferred_wake_task_ids.clone()
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn warning_level(&self) -> TeamContextWarningLevel {
        if self.compaction_count >= 2 {
            TeamContextWarningLevel::Yellow
        } else {
            TeamContextWarningLevel::None
        }
    }
}

// ---------------------------------------------------------------------------
// TeamAgent
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamAgent {
    #[serde(default, alias = "slotId")]
    pub slot_id: String,
    #[serde(alias = "agentName")]
    pub name: String,
    pub role: TeammateRole,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deputy: bool,
    #[serde(alias = "conversationId")]
    pub conversation_id: String,
    #[serde(alias = "agentType")]
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_override: Option<String>,
    #[serde(default)]
    pub model: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "assistant_id",
        alias = "assistantId",
        alias = "custom_agent_id",
        alias = "customAgentId"
    )]
    pub assistant_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TeammateStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "conversationType")]
    pub conversation_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", alias = "cliPath")]
    pub cli_path: Option<String>,
    #[serde(default, skip_serializing_if = "ContextGovernanceState::is_default")]
    pub context_governance: ContextGovernanceState,
}

pub fn deputy_slot(agents: &[TeamAgent]) -> Option<&TeamAgent> {
    agents
        .iter()
        .find(|agent| agent.role == TeammateRole::Teammate && agent.deputy)
}

pub(crate) fn normalize_deputy_assignment(agents: &mut [TeamAgent]) {
    let deputy_id = deputy_slot(agents).map(|agent| agent.slot_id.clone());
    for agent in agents {
        agent.deputy = deputy_id.as_deref() == Some(agent.slot_id.as_str());
    }
}

pub fn report_target_slot_id<'a>(agents: &'a [TeamAgent], slot_id: &str) -> Option<&'a str> {
    let caller = agents.iter().find(|agent| agent.slot_id == slot_id)?;
    if caller.role == TeammateRole::Lead {
        return None;
    }
    deputy_slot(agents)
        .filter(|deputy| deputy.slot_id != slot_id)
        .or_else(|| agents.iter().find(|agent| agent.role == TeammateRole::Lead))
        .map(|agent| agent.slot_id.as_str())
}

impl TeamAgent {
    pub fn to_response(&self) -> TeamAgentResponse {
        self.to_response_with_icon(None)
    }

    pub fn to_response_with_icon(&self, icon: Option<String>) -> TeamAgentResponse {
        let governance = &self.context_governance;
        TeamAgentResponse {
            slot_id: self.slot_id.clone(),
            assistant_name: self.name.clone(),
            name: self.name.clone(),
            role: self.role.to_string(),
            deputy: self.deputy,
            conversation_id: self.conversation_id.clone(),
            assistant_backend: self.backend.clone(),
            backend: self.backend.clone(),
            icon,
            model: self.model.clone(),
            assistant_id: self.assistant_id.clone(),
            status: self.status.map(|s| s.to_string()),
            pending_confirmations: 0,
            leader_context_reset: TeamContextResetCapability::default(),
            context_reset_state: None,
            context_reset: if self.role == TeammateRole::Lead {
                TeamContextResetCapability {
                    supported: false,
                    availability: TeamContextResetAvailability::LeaderNotTargetable,
                }
            } else {
                TeamContextResetCapability {
                    supported: false,
                    availability: TeamContextResetAvailability::Unsupported,
                }
            },
            awaiting_context_reset: governance.awaiting_context_reset,
            compaction_count: governance.compaction_count,
            context_warning: governance.warning_level(),
            completed_module_task_id: governance.completed_module_task_id.clone(),
            completed_module_subject: governance.completed_module_subject.clone(),
            context_reset_epoch: governance.context_reset_epoch,
            auto_reset_attempted_epoch: governance.auto_reset_attempted_epoch,
            auto_reset_blocked_reason: governance.auto_reset_blocked_reason,
            last_auto_idle_reset: governance.last_auto_idle_reset,
            auto_reset_candidate_paths: governance.auto_reset_candidate_paths.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Team
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Team {
    pub id: String,
    pub name: String,
    pub workspace: String,
    pub agents: Vec<TeamAgent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead_agent_id: Option<String>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

// ---------------------------------------------------------------------------
// MailboxMessageType
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MailboxMessageType {
    Message,
    IdleNotification,
    ShutdownRequest,
}

impl fmt::Display for MailboxMessageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message => write!(f, "message"),
            Self::IdleNotification => write!(f, "idle_notification"),
            Self::ShutdownRequest => write!(f, "shutdown_request"),
        }
    }
}

impl MailboxMessageType {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "message" => Some(Self::Message),
            "idle_notification" => Some(Self::IdleNotification),
            "shutdown_request" => Some(Self::ShutdownRequest),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// MailboxMessage
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailboxMessage {
    pub id: String,
    pub team_id: String,
    pub to_agent_id: String,
    pub from_agent_id: String,
    #[serde(rename = "type")]
    pub msg_type: MailboxMessageType,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<String>>,
    pub read: bool,
    pub created_at: TimestampMs,
}

// ---------------------------------------------------------------------------
// TaskStatus
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    InProgress,
    Completed,
    Deleted,
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pending => write!(f, "pending"),
            Self::InProgress => write!(f, "in_progress"),
            Self::Completed => write!(f, "completed"),
            Self::Deleted => write!(f, "deleted"),
        }
    }
}

impl TaskStatus {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// TeamTask
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TeamTask {
    pub id: String,
    pub team_id: String,
    pub subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub status: TaskStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub blocked_by: Vec<String>,
    pub blocks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

// ---------------------------------------------------------------------------
// Conversion helpers: DB rows ↔ domain types
// ---------------------------------------------------------------------------

use aionui_db::models::{MailboxMessageRow, TeamRow, TeamTaskRow};

impl Team {
    pub fn from_row(row: &TeamRow) -> Result<Self, serde_json::Error> {
        let mut agents: Vec<TeamAgent> = serde_json::from_str(&row.agents)?;
        normalize_deputy_assignment(&mut agents);
        Ok(Self {
            id: row.id.clone(),
            name: row.name.clone(),
            workspace: row.workspace.clone(),
            agents,
            lead_agent_id: row.lead_agent_id.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }

    pub fn to_response(&self) -> TeamResponse {
        TeamResponse {
            id: self.id.clone(),
            name: self.name.clone(),
            workspace: self.workspace.clone(),
            assistants: self.agents.iter().map(|a| a.to_response()).collect(),
            leader_assistant_id: self.lead_agent_id.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

impl MailboxMessage {
    pub fn from_row(row: &MailboxMessageRow) -> Option<Self> {
        let msg_type = MailboxMessageType::parse(&row.msg_type)?;
        let files = row
            .files
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .filter(|v| !v.is_empty());
        Some(Self {
            id: row.id.clone(),
            team_id: row.team_id.clone(),
            to_agent_id: row.to_agent_id.clone(),
            from_agent_id: row.from_agent_id.clone(),
            msg_type,
            content: row.content.clone(),
            summary: row.summary.clone(),
            files,
            read: row.read,
            created_at: row.created_at,
        })
    }
}

impl TeamTask {
    pub fn from_row(row: &TeamTaskRow) -> Result<Self, serde_json::Error> {
        let status = TaskStatus::parse(&row.status).unwrap_or(TaskStatus::Pending);
        let blocked_by: Vec<String> = serde_json::from_str(&row.blocked_by)?;
        let blocks: Vec<String> = serde_json::from_str(&row.blocks)?;
        let metadata: Option<serde_json::Value> = row.metadata.as_deref().map(serde_json::from_str).transpose()?;
        Ok(Self {
            id: row.id.clone(),
            team_id: row.team_id.clone(),
            subject: row.subject.clone(),
            description: row.description.clone(),
            status,
            owner: row
                .owner
                .as_deref()
                .map(str::trim)
                .filter(|owner| !owner.is_empty())
                .map(str::to_owned),
            blocked_by,
            blocks,
            metadata,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- TeammateRole ---------------------------------------------------------

    #[test]
    fn teammate_role_display() {
        assert_eq!(TeammateRole::Lead.to_string(), "lead");
        assert_eq!(TeammateRole::Teammate.to_string(), "teammate");
    }

    #[test]
    fn teammate_role_parse() {
        assert_eq!(TeammateRole::parse("lead"), Some(TeammateRole::Lead));
        assert_eq!(TeammateRole::parse("teammate"), Some(TeammateRole::Teammate));
        assert_eq!(TeammateRole::parse("unknown"), None);
    }

    #[test]
    fn teammate_role_serde_roundtrip() {
        let role = TeammateRole::Lead;
        let json = serde_json::to_string(&role).unwrap();
        assert_eq!(json, r#""lead""#);
        let parsed: TeammateRole = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, role);
    }

    // -- TeammateStatus -------------------------------------------------------

    #[test]
    fn teammate_status_display() {
        assert_eq!(TeammateStatus::Idle.to_string(), "idle");
        assert_eq!(TeammateStatus::Working.to_string(), "working");
        assert_eq!(TeammateStatus::Thinking.to_string(), "thinking");
        assert_eq!(TeammateStatus::ToolUse.to_string(), "tool_use");
        assert_eq!(TeammateStatus::Completed.to_string(), "completed");
        assert_eq!(TeammateStatus::Error.to_string(), "error");
    }

    #[test]
    fn teammate_status_parse_all_variants() {
        assert_eq!(TeammateStatus::parse("idle"), Some(TeammateStatus::Idle));
        assert_eq!(TeammateStatus::parse("working"), Some(TeammateStatus::Working));
        assert_eq!(TeammateStatus::parse("thinking"), Some(TeammateStatus::Thinking));
        assert_eq!(TeammateStatus::parse("tool_use"), Some(TeammateStatus::ToolUse));
        assert_eq!(TeammateStatus::parse("completed"), Some(TeammateStatus::Completed));
        assert_eq!(TeammateStatus::parse("error"), Some(TeammateStatus::Error));
        assert_eq!(TeammateStatus::parse("bad"), None);
    }

    #[test]
    fn teammate_status_parse_aionui_aliases() {
        assert_eq!(TeammateStatus::parse("pending"), Some(TeammateStatus::Idle));
        assert_eq!(TeammateStatus::parse("active"), Some(TeammateStatus::Working));
        assert_eq!(TeammateStatus::parse("failed"), Some(TeammateStatus::Error));
    }

    #[test]
    fn teammate_status_serde_roundtrip() {
        for status in [
            TeammateStatus::Idle,
            TeammateStatus::Working,
            TeammateStatus::Thinking,
            TeammateStatus::ToolUse,
            TeammateStatus::Completed,
            TeammateStatus::Error,
        ] {
            let json = serde_json::to_string(&status).unwrap();
            let parsed: TeammateStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, status);
        }
    }

    #[test]
    fn teammate_status_serde_aionui_aliases() {
        let pending: TeammateStatus = serde_json::from_str(r#""pending""#).unwrap();
        assert_eq!(pending, TeammateStatus::Idle);
        let active: TeammateStatus = serde_json::from_str(r#""active""#).unwrap();
        assert_eq!(active, TeammateStatus::Working);
        let completed: TeammateStatus = serde_json::from_str(r#""completed""#).unwrap();
        assert_eq!(completed, TeammateStatus::Completed);
        let failed: TeammateStatus = serde_json::from_str(r#""failed""#).unwrap();
        assert_eq!(failed, TeammateStatus::Error);
    }

    #[test]
    fn teammate_role_serde_leader_alias() {
        let leader: TeammateRole = serde_json::from_str(r#""leader""#).unwrap();
        assert_eq!(leader, TeammateRole::Lead);
    }

    // -- MailboxMessageType ---------------------------------------------------

    #[test]
    fn mailbox_message_type_display() {
        assert_eq!(MailboxMessageType::Message.to_string(), "message");
        assert_eq!(MailboxMessageType::IdleNotification.to_string(), "idle_notification");
        assert_eq!(MailboxMessageType::ShutdownRequest.to_string(), "shutdown_request");
    }

    #[test]
    fn mailbox_message_type_parse() {
        assert_eq!(MailboxMessageType::parse("message"), Some(MailboxMessageType::Message));
        assert_eq!(
            MailboxMessageType::parse("idle_notification"),
            Some(MailboxMessageType::IdleNotification)
        );
        assert_eq!(
            MailboxMessageType::parse("shutdown_request"),
            Some(MailboxMessageType::ShutdownRequest)
        );
        assert_eq!(MailboxMessageType::parse("unknown"), None);
    }

    #[test]
    fn mailbox_message_type_serde_roundtrip() {
        for mt in [
            MailboxMessageType::Message,
            MailboxMessageType::IdleNotification,
            MailboxMessageType::ShutdownRequest,
        ] {
            let json = serde_json::to_string(&mt).unwrap();
            let parsed: MailboxMessageType = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, mt);
        }
    }

    // -- TaskStatus -----------------------------------------------------------

    #[test]
    fn task_status_display() {
        assert_eq!(TaskStatus::Pending.to_string(), "pending");
        assert_eq!(TaskStatus::InProgress.to_string(), "in_progress");
        assert_eq!(TaskStatus::Completed.to_string(), "completed");
        assert_eq!(TaskStatus::Deleted.to_string(), "deleted");
    }

    #[test]
    fn task_status_parse_all_variants() {
        assert_eq!(TaskStatus::parse("pending"), Some(TaskStatus::Pending));
        assert_eq!(TaskStatus::parse("in_progress"), Some(TaskStatus::InProgress));
        assert_eq!(TaskStatus::parse("completed"), Some(TaskStatus::Completed));
        assert_eq!(TaskStatus::parse("deleted"), Some(TaskStatus::Deleted));
        assert_eq!(TaskStatus::parse("bad"), None);
    }

    #[test]
    fn task_status_serde_roundtrip() {
        for status in [
            TaskStatus::Pending,
            TaskStatus::InProgress,
            TaskStatus::Completed,
            TaskStatus::Deleted,
        ] {
            let json = serde_json::to_string(&status).unwrap();
            let parsed: TaskStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, status);
        }
    }

    // -- TeamAgent conversion -------------------------------------------------

    #[test]
    fn team_agent_to_response() {
        let agent = TeamAgent {
            slot_id: "s1".into(),
            name: "Lead".into(),
            role: TeammateRole::Lead,
            deputy: false,
            conversation_id: "c1".into(),
            backend: "acp".into(),
            model: "claude".into(),
            assistant_id: Some("custom-1".into()),
            status: Some(TeammateStatus::Working),
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        };
        let resp = agent.to_response();
        assert_eq!(resp.slot_id, "s1");
        assert_eq!(resp.role, "lead");
        assert!(resp.icon.is_none());
        assert_eq!(resp.status.as_deref(), Some("working"));
        assert_eq!(resp.assistant_id.as_deref(), Some("custom-1"));
    }

    #[test]
    fn team_agent_to_response_with_icon() {
        let agent = TeamAgent {
            slot_id: "s1".into(),
            name: "Lead".into(),
            role: TeammateRole::Lead,
            deputy: false,
            conversation_id: "c1".into(),
            backend: "claude".into(),
            model: "opus".into(),
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        };

        let resp = agent.to_response_with_icon(Some("/api/assets/logos/ai-major/claude.svg".into()));
        assert_eq!(resp.icon.as_deref(), Some("/api/assets/logos/ai-major/claude.svg"));
        assert_eq!(resp.backend, "claude");
    }

    #[test]
    fn deputy_roster_round_trips_without_changing_the_v022_role_or_ordinary_member_bytes() {
        #[derive(Deserialize)]
        struct V022Agent {
            slot_id: String,
            name: String,
            role: TeammateRole,
            conversation_id: String,
            backend: String,
            model: String,
        }

        let ordinary = r#"{"slot_id":"worker","name":"Worker","role":"teammate","conversation_id":"c1","backend":"acp","model":"claude"}"#;
        let agent: TeamAgent = serde_json::from_str(ordinary).unwrap();
        assert_eq!(serde_json::to_string(&agent).unwrap(), ordinary);
        assert!(
            serde_json::to_value(agent.to_response())
                .unwrap()
                .get("deputy")
                .is_none()
        );

        let appointed = ordinary.replace(r#""role":"teammate""#, r#""role":"teammate","deputy":true"#);
        let agent: TeamAgent = serde_json::from_str(&appointed).unwrap();
        assert_eq!(serde_json::to_string(&agent).unwrap(), appointed);
        assert_eq!(serde_json::to_value(agent.to_response()).unwrap()["deputy"], true);

        let old: V022Agent = serde_json::from_str(&appointed).unwrap();
        assert_eq!(old.slot_id, agent.slot_id);
        assert_eq!(old.name, agent.name);
        assert_eq!(old.role, TeammateRole::Teammate);
        assert_eq!(old.conversation_id, agent.conversation_id);
        assert_eq!(old.backend, agent.backend);
        assert_eq!(old.model, agent.model);
    }

    #[test]
    fn team_agent_serde_roundtrip() {
        let agent = TeamAgent {
            slot_id: "s1".into(),
            name: "Worker".into(),
            role: TeammateRole::Teammate,
            deputy: false,
            conversation_id: "c1".into(),
            backend: "acp".into(),
            model: "claude".into(),
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        };
        let json = serde_json::to_string(&agent).unwrap();
        let parsed: TeamAgent = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, agent);
    }

    #[test]
    fn team_agent_snake_case_serialization() {
        let agent = TeamAgent {
            slot_id: "s1".into(),
            name: "A".into(),
            role: TeammateRole::Lead,
            deputy: false,
            conversation_id: "c1".into(),
            backend: "acp".into(),
            model: "claude".into(),
            assistant_id: Some("x".into()),
            status: Some(TeammateStatus::Idle),
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        };
        let val = serde_json::to_value(&agent).unwrap();
        assert!(val.get("slot_id").is_some());
        assert!(val.get("conversation_id").is_some());
        assert!(val.get("assistant_id").is_some());
        assert!(val.get("custom_agent_id").is_none());
    }

    #[test]
    fn team_agent_deserialize_aionui_format() {
        let raw = serde_json::json!({
            "slot_id": "slot-abc",
            "conversation_id": "conv-1",
            "role": "leader",
            "agentType": "claude",
            "agentName": "Leader",
            "conversation_type": "acp",
            "status": "active",
            "custom_agent_id": "custom-1"
        });
        let agent: TeamAgent = serde_json::from_value(raw).unwrap();
        assert_eq!(agent.name, "Leader");
        assert_eq!(agent.backend, "claude");
        assert_eq!(agent.role, TeammateRole::Lead);
        assert_eq!(agent.status, Some(TeammateStatus::Working));
        assert_eq!(agent.conversation_type.as_deref(), Some("acp"));
        assert_eq!(agent.assistant_id.as_deref(), Some("custom-1"));
    }

    // -- Team from_row --------------------------------------------------------

    #[test]
    fn team_from_row_success() {
        let agents_json = serde_json::to_string(&vec![TeamAgent {
            slot_id: "s1".into(),
            name: "Lead".into(),
            role: TeammateRole::Lead,
            deputy: false,
            conversation_id: "c1".into(),
            backend: "acp".into(),
            model: "claude".into(),
            assistant_id: None,
            status: None,
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: Default::default(),
        }])
        .unwrap();
        let row = TeamRow {
            id: "t1".into(),
            user_id: "system_default_user".into(),
            name: "Alpha".into(),
            workspace: String::new(),
            workspace_mode: "shared".into(),
            agents: agents_json,
            lead_agent_id: Some("s1".into()),
            session_mode: None,
            agents_version: "1.0.1".into(),
            created_at: 1000,
            updated_at: 2000,
            project_id: None,
            folder_id: None,
        };
        let team = Team::from_row(&row).unwrap();
        assert_eq!(team.id, "t1");
        assert_eq!(team.agents.len(), 1);
        assert_eq!(team.agents[0].slot_id, "s1");
        assert_eq!(team.lead_agent_id.as_deref(), Some("s1"));
    }

    #[test]
    fn team_to_response() {
        let team = Team {
            id: "t1".into(),
            name: "Alpha".into(),
            workspace: "/workspace/team".into(),
            agents: vec![TeamAgent {
                slot_id: "s1".into(),
                name: "Lead".into(),
                role: TeammateRole::Lead,
                deputy: false,
                conversation_id: "c1".into(),
                backend: "acp".into(),
                model: "claude".into(),
                assistant_id: None,
                status: Some(TeammateStatus::Idle),
                conversation_type: None,
                cli_path: None,
                driver_override: None,
                context_governance: Default::default(),
            }],
            lead_agent_id: Some("s1".into()),
            created_at: 1000,
            updated_at: 2000,
        };
        let resp = team.to_response();
        assert_eq!(resp.id, "t1");
        assert_eq!(resp.name, "Alpha");
        assert_eq!(resp.assistants.len(), 1);
        assert_eq!(resp.assistants[0].slot_id, "s1");
        assert_eq!(resp.leader_assistant_id.as_deref(), Some("s1"));
        assert_eq!(resp.created_at, 1000);
        assert_eq!(resp.updated_at, 2000);
    }

    #[test]
    fn team_from_row_invalid_json() {
        let row = TeamRow {
            id: "t1".into(),
            user_id: "system_default_user".into(),
            name: "Bad".into(),
            workspace: String::new(),
            workspace_mode: "shared".into(),
            agents: "not-json".into(),
            lead_agent_id: None,
            session_mode: None,
            agents_version: "1.0.1".into(),
            created_at: 0,
            updated_at: 0,
            project_id: None,
            folder_id: None,
        };
        assert!(Team::from_row(&row).is_err());
    }

    #[test]
    fn team_agent_deserialize_old_camelcase_format() {
        let raw = serde_json::json!({
            "slotId": "slot-abc",
            "conversationId": "conv-123",
            "role": "leader",
            "status": "pending",
            "agentType": "claude",
            "agentName": "Leader",
            "conversationType": "acp",
            "cliPath": "claude"
        });
        let agent: TeamAgent = serde_json::from_value(raw).unwrap();
        assert_eq!(agent.slot_id, "slot-abc");
        assert_eq!(agent.conversation_id, "conv-123");
        assert_eq!(agent.name, "Leader");
        assert_eq!(agent.backend, "claude");
        assert_eq!(agent.conversation_type.as_deref(), Some("acp"));
        assert_eq!(agent.cli_path.as_deref(), Some("claude"));
    }

    // -- MailboxMessage from_row ----------------------------------------------

    #[test]
    fn mailbox_message_from_row_success() {
        let row = MailboxMessageRow {
            id: "m1".into(),
            team_id: "t1".into(),
            to_agent_id: "a1".into(),
            from_agent_id: "a2".into(),
            msg_type: "message".into(),
            content: "hello".into(),
            summary: None,
            files: None,
            read: false,
            created_at: 1000,
        };
        let msg = MailboxMessage::from_row(&row).unwrap();
        assert_eq!(msg.msg_type, MailboxMessageType::Message);
        assert!(!msg.read);
    }

    #[test]
    fn mailbox_message_from_row_idle_notification() {
        let row = MailboxMessageRow {
            id: "m2".into(),
            team_id: "t1".into(),
            to_agent_id: "lead".into(),
            from_agent_id: "a1".into(),
            msg_type: "idle_notification".into(),
            content: "done".into(),
            summary: Some("Finished task".into()),
            files: None,
            read: false,
            created_at: 2000,
        };
        let msg = MailboxMessage::from_row(&row).unwrap();
        assert_eq!(msg.msg_type, MailboxMessageType::IdleNotification);
        assert_eq!(msg.summary.as_deref(), Some("Finished task"));
    }

    #[test]
    fn mailbox_message_from_row_unknown_type() {
        let row = MailboxMessageRow {
            id: "m3".into(),
            team_id: "t1".into(),
            to_agent_id: "a1".into(),
            from_agent_id: "a2".into(),
            msg_type: "unknown_type".into(),
            content: "x".into(),
            summary: None,
            files: None,
            read: false,
            created_at: 0,
        };
        assert!(MailboxMessage::from_row(&row).is_none());
    }

    #[test]
    fn mailbox_message_serializes_type_field() {
        let msg = MailboxMessage {
            id: "m1".into(),
            team_id: "t1".into(),
            to_agent_id: "a1".into(),
            from_agent_id: "a2".into(),
            msg_type: MailboxMessageType::Message,
            content: "hello".into(),
            summary: None,
            files: None,
            read: false,
            created_at: 1000,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert!(json.get("type").is_some(), "field must serialize as 'type'");
        assert!(json.get("msgType").is_none(), "must not serialize as 'msgType'");
        assert_eq!(json["type"], "message");
    }

    // -- TeamTask from_row ----------------------------------------------------

    #[test]
    fn team_task_from_row_success() {
        let row = TeamTaskRow {
            id: "tk1".into(),
            team_id: "t1".into(),
            subject: "Implement".into(),
            description: Some("Details".into()),
            status: "in_progress".into(),
            owner: Some("a1".into()),
            blocked_by: r#"["tk0"]"#.into(),
            blocks: r#"["tk2"]"#.into(),
            metadata: Some(r#"{"priority":"high"}"#.into()),
            created_at: 1000,
            updated_at: 2000,
        };
        let task = TeamTask::from_row(&row).unwrap();
        assert_eq!(task.status, TaskStatus::InProgress);
        assert_eq!(task.blocked_by, vec!["tk0"]);
        assert_eq!(task.blocks, vec!["tk2"]);
        assert!(task.metadata.is_some());
    }

    #[test]
    fn team_task_from_row_empty_deps() {
        let row = TeamTaskRow {
            id: "tk1".into(),
            team_id: "t1".into(),
            subject: "Simple".into(),
            description: None,
            status: "pending".into(),
            owner: None,
            blocked_by: "[]".into(),
            blocks: "[]".into(),
            metadata: None,
            created_at: 0,
            updated_at: 0,
        };
        let task = TeamTask::from_row(&row).unwrap();
        assert_eq!(task.status, TaskStatus::Pending);
        assert!(task.blocked_by.is_empty());
        assert!(task.blocks.is_empty());
        assert!(task.metadata.is_none());
    }

    #[test]
    fn team_task_from_row_unknown_status_defaults_to_pending() {
        let row = TeamTaskRow {
            id: "tk1".into(),
            team_id: "t1".into(),
            subject: "S".into(),
            description: None,
            status: "unknown".into(),
            owner: None,
            blocked_by: "[]".into(),
            blocks: "[]".into(),
            metadata: None,
            created_at: 0,
            updated_at: 0,
        };
        let task = TeamTask::from_row(&row).unwrap();
        assert_eq!(task.status, TaskStatus::Pending);
    }

    #[test]
    fn team_task_from_row_invalid_blocked_by_json() {
        let row = TeamTaskRow {
            id: "tk1".into(),
            team_id: "t1".into(),
            subject: "S".into(),
            description: None,
            status: "pending".into(),
            owner: None,
            blocked_by: "not-json".into(),
            blocks: "[]".into(),
            metadata: None,
            created_at: 0,
            updated_at: 0,
        };
        assert!(TeamTask::from_row(&row).is_err());
    }

    // -- ContextGovernanceState compatibility & mapping -----------------------

    #[test]
    fn team_agent_legacy_json_without_context_governance_deserializes_to_defaults() {
        let legacy = serde_json::json!({
            "slot_id": "worker-legacy",
            "name": "Legacy Worker",
            "role": "teammate",
            "conversation_id": "conv-legacy",
            "backend": "claude",
            "model": "sonnet"
        });
        let agent: TeamAgent = serde_json::from_value(legacy).unwrap();
        assert_eq!(agent.context_governance, ContextGovernanceState::default());
        assert!(!agent.context_governance.awaiting_context_reset);
        assert_eq!(agent.context_governance.context_reset_epoch, 0);
        assert_eq!(agent.context_governance.compaction_count, 0);
        assert_eq!(agent.context_governance.warning_level(), TeamContextWarningLevel::None);

        // Default context_governance must be omitted on serialize for v0.2.2 downgrade safety.
        let serialized = serde_json::to_value(&agent).unwrap();
        assert!(serialized.get("context_governance").is_none());
    }

    #[test]
    fn team_agent_context_governance_roundtrip_and_response_mapping() {
        let agent = TeamAgent {
            slot_id: "worker-1".into(),
            name: "Worker".into(),
            role: TeammateRole::Teammate,
            deputy: false,
            conversation_id: "conv-1".into(),
            backend: "claude".into(),
            model: "sonnet".into(),
            assistant_id: None,
            status: Some(TeammateStatus::Idle),
            conversation_type: None,
            cli_path: None,
            driver_override: None,
            context_governance: ContextGovernanceState {
                awaiting_context_reset: true,
                pending_rules_delivery: Some(PendingRulesDelivery {
                    sha256: "abc".into(),
                    requested_at_ms: 123,
                }),
                completed_module_task_id: Some("tk-42".into()),
                completed_module_subject: Some("Auth Module".into()),
                locked_at_ms: Some(1_700_000_000_000),
                context_reset_epoch: 3,
                compaction_count: 2,
                yellow_reminded_epoch: Some(3),
                deferred_wake_task_ids: vec!["tk-43".into()],
                fix_pass_count: 1,
                agy_transcript_baseline_count: Some(5),
                auto_reset_attempted_epoch: Some(3),
                auto_reset_blocked_reason: Some(AutoResetBlockReason::UnreadableFile),
                auto_reset_candidate_paths: vec!["handoff.md".into()],
                auto_reset_turn_started_at_ms: Some(1_699_999_999_000),
                auto_reset_last_assistant_text: Some("[handoff] handoff.md".into()),
                auto_reset_last_outbound_message_id: Some("mail-1".into()),
                ..Default::default()
            },
        };

        let encoded = serde_json::to_value(&agent).unwrap();
        assert!(encoded.get("context_governance").is_some());
        let decoded: TeamAgent = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, agent);

        let resp = agent.to_response();
        assert!(resp.awaiting_context_reset);
        assert_eq!(resp.compaction_count, 2);
        assert_eq!(resp.context_warning, TeamContextWarningLevel::Yellow);
        assert_eq!(resp.completed_module_task_id.as_deref(), Some("tk-42"));
        assert_eq!(resp.completed_module_subject.as_deref(), Some("Auth Module"));
        assert_eq!(resp.context_reset_epoch, 3);
        assert_eq!(resp.auto_reset_attempted_epoch, Some(3));
        assert_eq!(
            resp.auto_reset_blocked_reason,
            Some(AutoResetBlockReason::UnreadableFile)
        );
        assert_eq!(resp.auto_reset_candidate_paths, ["handoff.md"]);
        let response_json = serde_json::to_value(&resp).unwrap();
        assert!(response_json.get("auto_reset_turn_started_at_ms").is_none());
        assert!(response_json.get("auto_reset_last_assistant_text").is_none());
        assert!(response_json.get("auto_reset_last_outbound_message_id").is_none());
        assert!(
            serde_json::from_str::<ContextGovernanceState>("{}")
                .unwrap()
                .is_default()
        );
    }
}
