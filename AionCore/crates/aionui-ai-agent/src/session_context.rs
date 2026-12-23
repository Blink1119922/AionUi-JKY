use aionui_api_types::{AcpBuildExtra, AionrsBuildExtra, TeamSessionBinding};
use aionui_common::{AgentType, ProviderWithModel};

use crate::shared_kernel::PersistedSessionState;

/// Typed runtime-build input for creating or resuming an agent task.
///
/// This is the boundary after `conversation.extra` has been decoded by the
/// conversation domain. Agent factories should consume this typed shape rather
/// than re-parsing raw JSON from the DB envelope.
#[derive(Clone)]
pub struct AgentSessionContext {
    pub conversation: ConversationContext,
    pub workspace: WorkspaceContext,
    pub model: ProviderWithModel,
    pub skills: Vec<String>,
    pub runtime_env: Vec<(String, String)>,
    pub team: Option<TeamSessionBinding>,
    pub kind: AgentSessionKind,
}

impl std::fmt::Debug for AgentSessionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentSessionContext")
            .field("conversation", &self.conversation)
            .field("runtime_env", &"<redacted>")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct ConversationContext {
    pub conversation_id: String,
    pub user_id: String,
    pub agent_type: AgentType,
    pub source: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WorkspaceContext {
    /// Workspace path used by the runtime.
    pub path: String,
    /// Workspace path already persisted in `conversation.extra.workspace`.
    /// Empty when this is a legacy row without a stored workspace.
    pub stored_path: String,
    /// Whether the user supplied this workspace explicitly.
    pub is_custom: bool,
}

#[derive(Debug, Clone)]
pub enum AgentSessionKind {
    Acp(Box<AcpSessionBuildContext>),
    Aionrs(Box<AionrsSessionBuildContext>),
    Antigravity(Box<AntigravitySessionBuildContext>),
}

#[derive(Debug, Clone)]
pub struct AcpSessionBuildContext {
    pub config: AcpBuildExtra,
    pub team: Option<TeamSessionBinding>,
    pub belongs_to_team: bool,
    pub session_id: Option<String>,
    pub session_snapshot: Option<PersistedSessionState>,
    pub anchor_ticket: Option<aionui_db::AcpAnchorTicket>,
}

/// Build inputs for an Antigravity (`agy` CLI) session.
///
/// Structurally the same as [`AcpSessionBuildContext`] — both describe a CLI
/// agent with a workspace, MCP servers, skills and a resume anchor — but kept
/// separate so transport selection stays in the Antigravity factory.
#[derive(Debug, Clone)]
pub struct AntigravitySessionBuildContext {
    pub config: AcpBuildExtra,
    pub team: Option<TeamSessionBinding>,
    pub belongs_to_team: bool,
    /// The agy conversation id to resume, when this session has run before.
    pub session_id: Option<String>,
    pub session_snapshot: Option<PersistedSessionState>,
    pub anchor_ticket: Option<aionui_db::AcpAnchorTicket>,
}

#[derive(Debug, Clone)]
pub struct AionrsSessionBuildContext {
    pub config: AionrsBuildExtra,
    pub team: Option<TeamSessionBinding>,
    pub belongs_to_team: bool,
    pub anchor_ticket: Option<aionui_db::AcpAnchorTicket>,
}

impl AgentSessionContext {
    pub fn anchor_ticket(&self) -> Option<&aionui_db::AcpAnchorTicket> {
        match &self.kind {
            AgentSessionKind::Acp(ctx) => ctx.anchor_ticket.as_ref(),
            AgentSessionKind::Antigravity(ctx) => ctx.anchor_ticket.as_ref(),
            AgentSessionKind::Aionrs(ctx) => ctx.anchor_ticket.as_ref(),
        }
    }

    pub fn conversation_id(&self) -> &str {
        &self.conversation.conversation_id
    }

    pub fn agent_type(&self) -> AgentType {
        self.conversation.agent_type
    }
}
