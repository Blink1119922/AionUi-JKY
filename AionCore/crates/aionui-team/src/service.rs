mod assistant_rules;
mod auto_context_reset;
mod context_governance;
mod context_reset;
pub mod cross_team;
mod deputy;
mod describe_support;
mod driver_switch;
mod handoff_directive;
mod leader_idle;
pub use leader_idle::LeaderCronTurn;
mod response_builder;
pub(crate) mod spawn_support;
mod team_drivers;
pub(crate) use team_drivers::SlotModel;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};

use aionui_ai_agent::{ActiveLeaseRegistry, AgentError, AgentInstance, IWorkerTaskManager, IdleCleanupCoordinator};
use aionui_api_types::ChatFileRef;
use aionui_api_types::{
    AddAgentRequest, AssistantMcpBindingChanged, ConfigOptionConfirmation, ContextResetDiagnostic, CreateTeamRequest,
    GetConfigOptionsResponse, InterruptTeamAgentRequest, SetConfigOptionRequest, SetConfigOptionResponse,
    TeamActivityCursor, TeamActivityPageResponse, TeamAgentResponse, TeamAgentRuntimeStatus,
    TeamContextResetAvailability, TeamInterruptAgentResponse, TeamMailboxMessageResponse, TeamResponse,
    TeamRunAckResponse, TeamRunStateResponse, TeamSessionBinding, TeamSessionPhase, TeamSessionStatus,
    TeamSessionStatusPayload, TeamTaskResponse, TeamToolCall, TeamToolContextResponse, TeamToolErrorCode,
    TeamToolErrorPayload, TeamToolTransport, WebSocketMessage,
};
use aionui_common::{AgentKillReason, ConversationStatus, TimestampMs, generate_id, now_ms};
use aionui_db::models::TeamRow;
use aionui_db::{
    AcpAnchorTicket, ActivityCursor, IAgentMetadataRepository, IAssistantDefinitionRepository,
    IAssistantOverlayRepository, IProviderRepository, ITeamRepository, IUserOrderStore, OrderItemRef, OrderItemType,
    PageDirection, UpdateTeamParams,
};
use aionui_project::{ProjectService, canonical};
use aionui_realtime::EventBroadcaster;
use dashmap::DashMap;
use tracing::{debug, info, warn};

use crate::activity_mapping::{
    mailbox_row_to_response, message_row_to_activity_item, sort_activity_items, task_row_to_activity_item,
    task_to_response,
};
use crate::error::TeamError;
use crate::event_loop::{AgentLoopContext, EventLoopRegistrationError};
use crate::events::{
    TEAM_CREATED_EVENT, TEAM_REMOVED_EVENT, TEAM_RENAMED_EVENT, TEAM_SESSION_STATUS_CHANGED_EVENT, TeamEventEmitter,
};
use crate::member_runtime::{
    AttachLease, AttachOutcome, AttachWaiter, BeginRemove, MemberRuntimeFailure, MemberRuntimeSnapshot, ReserveAttach,
};
use crate::message_projection::TeamProjectionMessageStore;
use crate::ports::{
    AgentTurnCancellationPort, AgentTurnExecutionPort, NativeSlashCommandPort, NoopNativeSlashCommandPort,
    TeamAssistantCatalogPort, TeamToolCapabilityPort, UnknownTeamToolCapabilityPort,
};
use crate::prompt_dump::TeamPromptDumpConfig;
use crate::provisioning::{TeamAgentProvisioner, TeamConversationProvisioningPort};
use crate::runtime_tools::{ResolvedTeamToolContext, agent_for_conversation, error_payload, execute_with_scheduler};
use crate::session::{AgentMessageQueueResult, TeamSession, attach_member_runtime, spawn_attach_agent_process_bg};
use crate::team_run::TeamRunManager;
use crate::types::{Team, TeamAgent, TeamTask, TeammateRole};
use crate::work_coordinator::{
    ContextResetGate, McpRefreshDisposition, ObserveMessagesResult, RuntimeConstraint, RuntimeRestartRejection,
};
use crate::work_source::WorkSource;
use crate::workspace::validate_create_workspace_path;

/// Default number of activity items returned when the client omits `limit`.
pub const DEFAULT_ACTIVITY_LIMIT: i64 = 500;
/// Hard upper bound for the activity `limit` query parameter.
pub const MAX_ACTIVITY_LIMIT: i64 = 1000;
/// Upper bound on how many task ids one dependency-resolution request may
/// look up, to bound query size regardless of client input.
pub const MAX_TASK_ID_LOOKUP: usize = 200;

/// Which item kinds the unified activity feed returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityKind {
    /// Merged messages and tasks.
    All,
    /// Messages only.
    Message,
    /// Tasks only.
    Task,
}

pub(crate) fn inherit_team_workspace(extra: &mut serde_json::Value, workspace: &str) {
    if !workspace.trim().is_empty() {
        extra["workspace"] = serde_json::Value::String(workspace.to_owned());
    }
}

/// Why a member's model selection is being persisted. Decides whether a runtime
/// that is mid-start may block the write.
#[derive(Debug)]
enum ModelPersistTrigger {
    /// A direct preference update from the model endpoint. Nothing has been
    /// applied yet, so a runtime that is mid-start is a legitimate reason to
    /// refuse — the caller can retry once it settles.
    ExplicitRequest,
    /// The member's runtime has already accepted the switch through the generic
    /// config-option path. Persistence must go through regardless of runtime
    /// state: refusing would leave the roster disagreeing with a live runtime.
    RuntimeConfirmed {
        conversation_id: String,
        ticket: Option<AcpAnchorTicket>,
    },
}

impl ModelPersistTrigger {
    fn as_str(&self) -> &'static str {
        match self {
            Self::ExplicitRequest => "explicit_request",
            Self::RuntimeConfirmed { .. } => "runtime_confirmed",
        }
    }
}

#[derive(Clone, Copy)]
enum RuntimeRestart {
    UserRequest,
    ImmediateMcpRefresh,
    DeferredMcpRefresh,
}

struct SessionEntry {
    session: Arc<TeamSession>,
    slow_monitor_handle: tokio::task::JoinHandle<()>,
}

pub struct TeamIdleCleanupCoordinator {
    service: Arc<TeamSessionService>,
    active_leases: Arc<ActiveLeaseRegistry>,
}

impl TeamIdleCleanupCoordinator {
    pub fn new(service: Arc<TeamSessionService>, active_leases: Arc<ActiveLeaseRegistry>) -> Self {
        Self { service, active_leases }
    }
}

#[async_trait::async_trait]
impl IdleCleanupCoordinator for TeamIdleCleanupCoordinator {
    async fn cleanup_idle_conversations(
        &self,
        idle_conversation_ids: Vec<String>,
        idle_threshold_ms: TimestampMs,
    ) -> Vec<String> {
        self.service
            .cleanup_idle_team_runtime_tasks(idle_conversation_ids, &self.active_leases, idle_threshold_ms)
            .await
    }
}

struct MemberRuntimeReconcileWork {
    agent: TeamAgent,
    waiter: AttachWaiter,
    owner: Option<AttachLease>,
}

struct PendingMemberRemoval<'a> {
    removals: &'a DashMap<(String, String), usize>,
    key: (String, String),
}

impl Drop for PendingMemberRemoval<'_> {
    fn drop(&mut self) {
        if let dashmap::mapref::entry::Entry::Occupied(mut entry) = self.removals.entry(self.key.clone()) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
    }
}

pub struct TeamSessionService {
    inbox: std::sync::OnceLock<cross_team::Store>,
    pub(crate) team_seats: Arc<aionui_ai_agent::team_seat::TeamSeatRegistry>,
    repo: Arc<dyn ITeamRepository>,
    agent_metadata_repo: Arc<dyn IAgentMetadataRepository>,
    assistant_catalog: Arc<dyn TeamAssistantCatalogPort>,
    assistant_definition_repo: Arc<dyn IAssistantDefinitionRepository>,
    assistant_overlay_repo: Arc<dyn IAssistantOverlayRepository>,
    provider_repo: Arc<dyn IProviderRepository>,
    conversation_port: Arc<dyn TeamConversationProvisioningPort>,
    projection_store: Arc<dyn TeamProjectionMessageStore>,
    broadcaster: Arc<dyn EventBroadcaster>,
    task_manager: Arc<dyn IWorkerTaskManager>,
    turn_port: Arc<dyn AgentTurnExecutionPort>,
    cancellation_port: Arc<dyn AgentTurnCancellationPort>,
    capability_port: Arc<dyn TeamToolCapabilityPort>,
    /// Native slash-command recognizer injected into each `TeamSession`
    /// (ELECTRON-3RN). No-op by default (see `NoopNativeSlashCommandPort`).
    slash_command_port: Arc<dyn NativeSlashCommandPort>,
    backend_binary_path: Arc<PathBuf>,
    prompt_dump: TeamPromptDumpConfig,
    sessions: Arc<DashMap<String, SessionEntry>>,
    /// Per-team mutex serializing membership mutations with session startup so
    /// callers cannot read-modify-write the `agents` JSON or rebuild a runtime
    /// session from a stale roster snapshot.
    add_agent_locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pending_member_removals: DashMap<(String, String), usize>,
    /// Per-team mutex serializing `ensure_session` so concurrent callers cannot
    /// race and start two sessions for the same team.
    ensure_session_locks: Arc<DashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    leader_idle: std::sync::OnceLock<aionui_db::SqliteLeaderIdleStore>,
    context_resets: context_reset::TeamContextResets,
    agy_compaction_scanner: Arc<crate::agy_compaction::AgyCompactionScanner>,
    /// Project-bind side branch (optional). `None` → team binding is a no-op,
    /// so team create/read behaves exactly as before.
    project_service: Arc<RwLock<Option<Arc<ProjectService>>>>,
    /// Sidebar ordering store (optional). Set → `remove_team` cascade-deletes the
    /// team's `user_order` rows (design §4.3, path 2). `None` → no-op, so team
    /// deletion behaves exactly as before.
    user_order: Arc<RwLock<Option<Arc<dyn IUserOrderStore>>>>,
    /// Back-pointer used by [`TeamSession::spawn_agent`] to reach DB-facing
    /// orchestration without threading the service through every session method.
    /// Stored as `Weak` so the session map does not create a strong cycle with
    /// the service that owns it. Set once during [`TeamSessionService::new`]
    /// via [`Arc::new_cyclic`].
    self_ref: Weak<TeamSessionService>,
}

impl TeamSessionService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: Arc<dyn ITeamRepository>,
        agent_metadata_repo: Arc<dyn IAgentMetadataRepository>,
        assistant_catalog: Arc<dyn TeamAssistantCatalogPort>,
        assistant_definition_repo: Arc<dyn IAssistantDefinitionRepository>,
        assistant_overlay_repo: Arc<dyn IAssistantOverlayRepository>,
        provider_repo: Arc<dyn IProviderRepository>,
        conversation_port: Arc<dyn TeamConversationProvisioningPort>,
        projection_store: Arc<dyn TeamProjectionMessageStore>,
        broadcaster: Arc<dyn EventBroadcaster>,
        task_manager: Arc<dyn IWorkerTaskManager>,
        turn_port: Arc<dyn AgentTurnExecutionPort>,
        cancellation_port: Arc<dyn AgentTurnCancellationPort>,
        backend_binary_path: Arc<PathBuf>,
    ) -> Arc<Self> {
        Self::new_with_prompt_dump(
            repo,
            agent_metadata_repo,
            assistant_catalog,
            assistant_definition_repo,
            assistant_overlay_repo,
            provider_repo,
            conversation_port,
            projection_store,
            broadcaster,
            task_manager,
            turn_port,
            cancellation_port,
            Arc::new(NoopNativeSlashCommandPort),
            Arc::new(UnknownTeamToolCapabilityPort),
            backend_binary_path,
            TeamPromptDumpConfig::disabled(),
            Arc::default(),
        )
    }

    /// Construct with an explicit backend-capability resolver while keeping
    /// the default no-op slash catalog and disabled prompt dump.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_capability_port(
        repo: Arc<dyn ITeamRepository>,
        agent_metadata_repo: Arc<dyn IAgentMetadataRepository>,
        assistant_catalog: Arc<dyn TeamAssistantCatalogPort>,
        assistant_definition_repo: Arc<dyn IAssistantDefinitionRepository>,
        assistant_overlay_repo: Arc<dyn IAssistantOverlayRepository>,
        provider_repo: Arc<dyn IProviderRepository>,
        conversation_port: Arc<dyn TeamConversationProvisioningPort>,
        projection_store: Arc<dyn TeamProjectionMessageStore>,
        broadcaster: Arc<dyn EventBroadcaster>,
        task_manager: Arc<dyn IWorkerTaskManager>,
        turn_port: Arc<dyn AgentTurnExecutionPort>,
        cancellation_port: Arc<dyn AgentTurnCancellationPort>,
        capability_port: Arc<dyn TeamToolCapabilityPort>,
        backend_binary_path: Arc<PathBuf>,
    ) -> Arc<Self> {
        Self::new_with_prompt_dump(
            repo,
            agent_metadata_repo,
            assistant_catalog,
            assistant_definition_repo,
            assistant_overlay_repo,
            provider_repo,
            conversation_port,
            projection_store,
            broadcaster,
            task_manager,
            turn_port,
            cancellation_port,
            Arc::new(NoopNativeSlashCommandPort),
            capability_port,
            backend_binary_path,
            TeamPromptDumpConfig::disabled(),
            Arc::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_prompt_dump(
        repo: Arc<dyn ITeamRepository>,
        agent_metadata_repo: Arc<dyn IAgentMetadataRepository>,
        assistant_catalog: Arc<dyn TeamAssistantCatalogPort>,
        assistant_definition_repo: Arc<dyn IAssistantDefinitionRepository>,
        assistant_overlay_repo: Arc<dyn IAssistantOverlayRepository>,
        provider_repo: Arc<dyn IProviderRepository>,
        conversation_port: Arc<dyn TeamConversationProvisioningPort>,
        projection_store: Arc<dyn TeamProjectionMessageStore>,
        broadcaster: Arc<dyn EventBroadcaster>,
        task_manager: Arc<dyn IWorkerTaskManager>,
        turn_port: Arc<dyn AgentTurnExecutionPort>,
        cancellation_port: Arc<dyn AgentTurnCancellationPort>,
        slash_command_port: Arc<dyn NativeSlashCommandPort>,
        capability_port: Arc<dyn TeamToolCapabilityPort>,
        backend_binary_path: Arc<PathBuf>,
        prompt_dump: TeamPromptDumpConfig,
        team_seats: Arc<aionui_ai_agent::team_seat::TeamSeatRegistry>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|weak| Self {
            inbox: Default::default(),
            team_seats,
            repo,
            agent_metadata_repo,
            assistant_catalog,
            assistant_definition_repo,
            assistant_overlay_repo,
            provider_repo,
            conversation_port,
            projection_store,
            broadcaster,
            task_manager,
            turn_port,
            cancellation_port,
            slash_command_port,
            capability_port,
            backend_binary_path,
            prompt_dump,
            sessions: Arc::new(DashMap::new()),
            add_agent_locks: Arc::new(DashMap::new()),
            pending_member_removals: DashMap::new(),
            ensure_session_locks: Arc::new(DashMap::new()),
            leader_idle: Default::default(),
            context_resets: context_reset::TeamContextResets::default(),
            agy_compaction_scanner: Arc::new(crate::agy_compaction::AgyCompactionScanner::new()),
            project_service: Arc::new(RwLock::new(None)),
            user_order: Arc::new(RwLock::new(None)),
            self_ref: weak.clone(),
        })
    }

    pub(crate) fn provisioner(&self) -> TeamAgentProvisioner {
        TeamAgentProvisioner::new(
            self.repo.clone(),
            self.agent_metadata_repo.clone(),
            self.assistant_catalog.clone(),
            self.provider_repo.clone(),
            self.conversation_port.clone(),
            self.capability_port.clone(),
        )
    }

    /// Apply an assistant MCP binding event to matching members in active team
    /// sessions. Persisted snapshots update immediately; ready idle runtimes are
    /// rebuilt now, while active work records a deferred refresh.
    pub async fn handle_assistant_mcp_binding_changed(&self, event: AssistantMcpBindingChanged) {
        let sessions = self
            .sessions
            .iter()
            .filter(|entry| entry.session.user_id() == event.user_id)
            .map(|entry| Arc::clone(&entry.session))
            .collect::<Vec<_>>();
        for session in sessions {
            let agents = session.scheduler().list_agents().await;
            for agent in agents
                .into_iter()
                .filter(|agent| agent.assistant_id.as_deref() == Some(event.assistant_id.as_str()))
            {
                self.refresh_member_mcp_binding(&session, &event.user_id, &agent).await;
            }
        }
    }

    /// Re-resolve the MCP binding of EVERY member in EVERY active session.
    ///
    /// Recovery path for when binding-change events were missed rather than
    /// observed — the shared event bus can drop events under load, and a dropped
    /// event would otherwise leave a member running a stale MCP set until its
    /// next attach. Idempotent: members whose fingerprint already matches take
    /// the `Unchanged` branch and are left alone.
    pub async fn reconcile_all_assistant_mcp_bindings(&self) {
        let sessions = self
            .sessions
            .iter()
            .map(|entry| Arc::clone(&entry.session))
            .collect::<Vec<_>>();
        let session_count = sessions.len();
        let mut member_count = 0usize;
        for session in sessions {
            let user_id = session.user_id().to_owned();
            for agent in session.scheduler().list_agents().await {
                member_count += 1;
                self.refresh_member_mcp_binding(&session, &user_id, &agent).await;
            }
        }
        info!(
            session_count,
            member_count, "reconciled assistant MCP bindings across active team sessions"
        );
    }

    /// Refresh one member's persisted MCP snapshot and decide what to do with its
    /// runtime: leave dormant/failed slots alone, defer while attaching or
    /// removing, and restart a ready idle runtime so it picks the new set up.
    async fn refresh_member_mcp_binding(&self, session: &Arc<TeamSession>, user_id: &str, agent: &TeamAgent) {
        let fingerprint = match self.provisioner().refresh_agent_mcp_snapshot(user_id, agent).await {
            Ok(Some(fingerprint)) => fingerprint,
            Ok(None) => return,
            Err(error) => {
                warn!(
                    team_id = session.team_id(),
                    slot_id = agent.slot_id,
                    assistant_id = agent.assistant_id.as_deref().unwrap_or_default(),
                    error = %error,
                    "assistant MCP snapshot refresh failed"
                );
                return;
            }
        };
        match session.member_runtimes().snapshot(&agent.slot_id) {
            MemberRuntimeSnapshot::Absent
            | MemberRuntimeSnapshot::Failed { .. }
            | MemberRuntimeSnapshot::SessionStopped => {}
            MemberRuntimeSnapshot::Attaching { .. } | MemberRuntimeSnapshot::Removing { .. } => {
                session
                    .work_coordinator()
                    .defer_mcp_refresh(&agent.slot_id, &fingerprint);
            }
            MemberRuntimeSnapshot::Ready => {
                match session
                    .work_coordinator()
                    .request_mcp_refresh(&agent.slot_id, &fingerprint)
                {
                    McpRefreshDisposition::Unchanged | McpRefreshDisposition::Deferred => {}
                    McpRefreshDisposition::RestartNow => {
                        if let Err(error) = self
                            .restart_agent_runtime_inner(
                                user_id,
                                session.team_id(),
                                &agent.slot_id,
                                RuntimeRestart::ImmediateMcpRefresh,
                            )
                            .await
                        {
                            session
                                .work_coordinator()
                                .defer_mcp_refresh(&agent.slot_id, &fingerprint);
                            warn!(
                                team_id = session.team_id(),
                                slot_id = agent.slot_id,
                                error = %error,
                                "assistant MCP runtime refresh deferred after restart race"
                            );
                        }
                    }
                }
            }
        }
    }

    /// Inject the project-bind service (project-bind side branch). When unset,
    /// binding/backfill are no-ops.
    pub fn with_project_service(&self, project_service: Arc<ProjectService>) {
        if let Ok(mut guard) = self.project_service.write() {
            *guard = Some(project_service);
        }
    }

    /// Inject the sidebar ordering store so `remove_team` cascade-deletes the
    /// team's `user_order` rows (design §4.3, path 2). When unset, the cascade is
    /// a no-op. Member conversations are handled separately by the conversation
    /// delete hook (they route through `ConversationService::delete`).
    pub fn with_user_order_store(&self, user_order: Arc<dyn IUserOrderStore>) {
        if let Ok(mut guard) = self.user_order.write() {
            *guard = Some(user_order);
        }
    }

    /// Best-effort cascade of a removed team's `user_order` row (design §4.3,
    /// path 2). Store unset → no-op. An error is logged, not propagated: an
    /// orphan `team` row self-heals on read (the pinned group only emits teams
    /// present in the live aggregate), so it must never block team deletion.
    async fn remove_team_order_row(&self, user_id: &str, team_id: &str) {
        let store = self.user_order.read().ok().and_then(|guard| guard.clone());
        let Some(store) = store else { return };
        let item = OrderItemRef::new(OrderItemType::Team, team_id);
        if let Err(err) = store.remove_item(user_id, &item).await {
            warn!(
                user_id = %user_id,
                team_id = %team_id,
                error = %err,
                "sidebar: failed to cascade-delete user_order row for removed team"
            );
        }
    }

    /// Resolve a team workspace into `(project_id, folder_id)`. Best-effort:
    /// missing service / empty workspace / bad URI / resolve error → `(None, None)`,
    /// logged at `warn`. Never affects team create/read.
    async fn resolve_binding_best_effort(&self, user_id: &str, workspace: &str) -> (Option<String>, Option<String>) {
        let project_service = self.project_service.read().ok().and_then(|guard| guard.clone());
        let Some(project_service) = project_service else {
            return (None, None);
        };
        if workspace.trim().is_empty() {
            return (None, None);
        }
        let uri = match canonical::to_file_uri(Path::new(workspace)) {
            Ok(uri) => uri,
            Err(err) => {
                warn!(error = err.code(), "team project bind skipped: bad workspace uri");
                return (None, None);
            }
        };
        match project_service.resolve_existing(user_id, uri).await {
            Ok(out) => (Some(out.project.project_id), Some(out.folder.folder_id)),
            Err(err) => {
                warn!(error = err.code(), "team project bind skipped");
                (None, None)
            }
        }
    }

    /// Lazily backfill `teams.project_id`/`folder_id` on read. Best-effort;
    /// no-op when already bound, workspace empty, or service unset.
    async fn backfill_team_binding_best_effort(&self, row: &TeamRow) {
        if row.project_id.is_some() || row.workspace.trim().is_empty() {
            return;
        }
        let (Some(project_id), Some(folder_id)) = self.resolve_binding_best_effort(&row.user_id, &row.workspace).await
        else {
            return;
        };
        let params = UpdateTeamParams {
            project_id: Some(project_id),
            folder_id: Some(folder_id),
            ..Default::default()
        };
        if let Err(err) = self.repo.update_team(&row.user_id, &row.id, &params).await {
            warn!(team_id = %row.id, error = %err, "team project bind: backfill update failed");
        }
    }

    async fn load_owned_team(&self, user_id: &str, team_id: &str) -> Result<Team, TeamError> {
        let row = self.load_owned_team_row(user_id, team_id).await?;
        Ok(Team::from_row(&row)?)
    }

    #[cfg(test)]
    pub(crate) async fn load_owned_team_for_review_test(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Team, TeamError> {
        self.load_owned_team(user_id, team_id).await
    }

    async fn load_owned_team_row(&self, user_id: &str, team_id: &str) -> Result<TeamRow, TeamError> {
        self.repo
            .get_team(user_id, team_id)
            .await?
            .ok_or_else(|| TeamError::TeamNotFound(team_id.into()))
    }

    pub(crate) async fn team_owner_user_id(&self, team_id: &str) -> Result<String, TeamError> {
        let row = self
            .repo
            .get_team_for_restore(team_id)
            .await?
            .ok_or_else(|| TeamError::TeamNotFound(team_id.into()))?;
        Ok(row.user_id)
    }

    /// Returns the most recent team-wide mailbox messages (all recipients),
    /// newest first, for the read-only activity view. `limit` is clamped to
    /// `[1, MAX_ACTIVITY_LIMIT]`. Ownership is enforced first via a scoped
    /// lookup: a missing team and another user's team both surface as
    /// `TeamNotFound`, so team existence is never leaked across users.
    pub async fn list_team_mailbox(
        &self,
        user_id: &str,
        team_id: &str,
        limit: i64,
    ) -> Result<Vec<TeamMailboxMessageResponse>, TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        let clamped = limit.clamp(1, MAX_ACTIVITY_LIMIT);
        let rows = self.repo.list_messages_by_team(team_id, clamped).await?;
        let responses: Vec<TeamMailboxMessageResponse> = rows.iter().map(mailbox_row_to_response).collect();
        info!(kind = "team", team_id, count = responses.len(), "team mailbox listed");
        Ok(responses)
    }

    /// Returns the team's tasks, newest first (`created_at` DESC, `id` as a
    /// stable secondary key), truncated to a clamped `limit`, for the
    /// read-only activity view. Reuses the existing ASC `list_tasks` and sorts
    /// in the service. Ownership is enforced first.
    pub async fn list_team_tasks(
        &self,
        user_id: &str,
        team_id: &str,
        limit: i64,
    ) -> Result<Vec<TeamTaskResponse>, TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        let clamped = limit.clamp(1, MAX_ACTIVITY_LIMIT);
        let rows = self.repo.list_tasks(user_id, team_id).await?;
        let mut tasks: Vec<TeamTask> = rows.iter().filter_map(|r| TeamTask::from_row(r).ok()).collect();
        tasks.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
        tasks.truncate(clamped as usize);
        let responses: Vec<TeamTaskResponse> = tasks.iter().map(task_to_response).collect();
        info!(kind = "team", team_id, count = responses.len(), "team tasks listed");
        Ok(responses)
    }

    /// Returns the team's tasks matching `ids` (newest first), for resolving
    /// dependency (`blocked_by`) subjects that may lie outside the loaded
    /// activity page. Ownership is enforced first; `ids` is clamped to
    /// `MAX_TASK_ID_LOOKUP`. An empty `ids` yields an empty result.
    pub async fn list_team_tasks_by_ids(
        &self,
        user_id: &str,
        team_id: &str,
        ids: &[String],
    ) -> Result<Vec<TeamTaskResponse>, TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let capped = &ids[..ids.len().min(MAX_TASK_ID_LOOKUP)];
        let rows = self.repo.list_tasks_by_ids(user_id, team_id, capped).await?;
        let tasks: Vec<TeamTask> = rows.iter().filter_map(|r| TeamTask::from_row(r).ok()).collect();
        let responses: Vec<TeamTaskResponse> = tasks.iter().map(task_to_response).collect();
        info!(
            kind = "team",
            team_id,
            count = responses.len(),
            "team tasks resolved by ids"
        );
        Ok(responses)
    }

    /// Returns one keyset-paginated page of the unified activity feed (messages
    /// and/or tasks per `kind`), ordered by `(created_at, id)` in `direction`.
    /// Ownership is enforced first, so another user's team is indistinguishable
    /// from a missing one (`TeamNotFound`). For `kind = All`, each stream is
    /// fetched up to `limit` rows and merged; the global top-`limit` is
    /// mathematically complete (any item newer/older than the cursor is within
    /// its own stream's top-`limit`). `has_more` is conservative: a full sub-
    /// query or a post-merge truncation both flag "possibly more".
    pub async fn list_team_activity(
        &self,
        user_id: &str,
        team_id: &str,
        cursor: Option<ActivityCursor>,
        direction: PageDirection,
        kind: ActivityKind,
        limit: i64,
    ) -> Result<TeamActivityPageResponse, TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        let limit = limit.clamp(1, MAX_ACTIVITY_LIMIT);

        let (mut items, mailbox_full, tasks_full) = match kind {
            ActivityKind::Message => {
                let rows = self
                    .repo
                    .list_messages_by_team_paged(team_id, cursor.clone(), direction, limit)
                    .await?;
                let full = rows.len() as i64 == limit;
                (
                    rows.iter().map(message_row_to_activity_item).collect::<Vec<_>>(),
                    full,
                    false,
                )
            }
            ActivityKind::Task => {
                let rows = self
                    .repo
                    .list_tasks_paged(user_id, team_id, cursor.clone(), direction, limit)
                    .await?;
                let full = rows.len() as i64 == limit;
                (
                    rows.iter().filter_map(task_row_to_activity_item).collect::<Vec<_>>(),
                    false,
                    full,
                )
            }
            ActivityKind::All => {
                let msgs = self
                    .repo
                    .list_messages_by_team_paged(team_id, cursor.clone(), direction, limit)
                    .await?;
                let tasks = self
                    .repo
                    .list_tasks_paged(user_id, team_id, cursor.clone(), direction, limit)
                    .await?;
                let mailbox_full = msgs.len() as i64 == limit;
                let tasks_full = tasks.len() as i64 == limit;
                let mut merged: Vec<_> = msgs
                    .iter()
                    .map(message_row_to_activity_item)
                    .chain(tasks.iter().filter_map(task_row_to_activity_item))
                    .collect();
                sort_activity_items(&mut merged, direction);
                (merged, mailbox_full, tasks_full)
            }
        };

        // Truncate to the top `limit`; whether we cut anything feeds `has_more`.
        let truncated = items.len() as i64 > limit;
        items.truncate(limit as usize);

        let has_more = mailbox_full || tasks_full || truncated;
        let next_cursor = if has_more {
            items.last().map(|i| TeamActivityCursor {
                ts: i.created_at,
                id: i.id.clone(),
            })
        } else {
            None
        };

        info!(
            kind = "team",
            team_id,
            count = items.len(),
            first_page = cursor.is_none(),
            "team activity listed"
        );

        Ok(TeamActivityPageResponse {
            items,
            next_cursor,
            has_more,
        })
    }

    pub async fn renew_active_lease(
        &self,
        user_id: &str,
        team_id: &str,
        active_leases: &ActiveLeaseRegistry,
    ) -> Result<(), TeamError> {
        // `B11`: serialize against `add_agent`/`remove_agent`/`cleanup_idle_team_runtime_tasks`
        // via the per-team membership lock so a newly added member cannot be missed or
        // interleaved between roster load and `active_leases.renew_many`.
        let membership_lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _membership_guard = membership_lock.lock().await;

        let team = match self.repo.get_team(user_id, team_id).await {
            Ok(Some(row)) => Team::from_row(&row).map_err(TeamError::from),
            Ok(None) => Err(TeamError::TeamNotFound(team_id.to_owned())),
            Err(error) => Err(TeamError::Database(error)),
        };
        let team = match team {
            Ok(team) => team,
            Err(error @ TeamError::TeamNotFound(_)) => {
                debug!(
                    kind = "team",
                    team_id,
                    user_id,
                    error = %error,
                    "Team active lease renew rejected"
                );
                return Err(error);
            }
            Err(error) => {
                warn!(
                    kind = "team",
                    team_id,
                    user_id,
                    error = %error,
                    "Team active lease renew failed"
                );
                return Err(error);
            }
        };

        let mut conversation_ids: Vec<String> = team
            .agents
            .iter()
            .map(|agent| agent.conversation_id.clone())
            .filter(|conversation_id| !conversation_id.trim().is_empty())
            .collect();
        if let Some(live_session) = self.sessions.get(team_id).map(|e| Arc::clone(&e.session)) {
            for agent in live_session.scheduler().list_agents().await {
                if !agent.conversation_id.trim().is_empty() && !conversation_ids.contains(&agent.conversation_id) {
                    conversation_ids.push(agent.conversation_id);
                }
            }
        }
        let (covered_count, expires_at) = active_leases.renew_many(conversation_ids.iter().map(String::as_str));

        debug!(
            kind = "team",
            team_id, covered_count, expires_at, "Team active lease renewed"
        );
        Ok(())
    }

    /// Restore sessions for all existing teams. Called once at app startup
    /// so that MCP servers are available before any user sends a message.
    pub async fn restore_all_sessions(&self) {
        let teams = match self.repo.list_teams_for_restore().await {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "failed to list teams for session restore");
                return;
            }
        };
        for team in &teams {
            if let Err(e) = self.ensure_session_inner(&team.id, None).await {
                tracing::warn!(team_id = %team.id, error = %e, "failed to restore session on startup");
                continue;
            }
        }
        if !teams.is_empty() {
            tracing::info!(count = teams.len(), "team sessions restored on startup");
        }
    }

    pub async fn create_team(&self, user_id: &str, req: CreateTeamRequest) -> Result<TeamResponse, TeamError> {
        if req.agents.is_empty() {
            return Err(TeamError::InvalidRequest("at least one agent is required".into()));
        }
        if req
            .agents
            .iter()
            .any(|agent| agent.conversation_id.as_deref().is_some_and(|id| !id.trim().is_empty()))
        {
            return Err(TeamError::InvalidRequest(
                "creating Team agents from existing conversations are no longer supported; omit agents[].conversation_id"
                    .into(),
            ));
        }

        let shared_workspace = match req.workspace.as_deref() {
            Some(workspace) if !workspace.is_empty() => Some(validate_create_workspace_path(workspace)?),
            _ => None,
        };

        let mut inputs = Vec::with_capacity(req.agents.len());
        for input in req.agents {
            let model = self
                .resolve_slot_model(
                    user_id,
                    input.assistant_id.as_deref(),
                    input.backend.as_deref(),
                    &input.model,
                )
                .await?;
            inputs.push((input, model));
        }
        let team_id = generate_id();
        let now = now_ms();

        let provisioned = self
            .provisioner()
            .provision_initial_agents(user_id, &team_id, &inputs, shared_workspace.as_deref())
            .await?;
        let agents = provisioned.agents;
        let lead_agent_id = provisioned.lead_agent_id;
        let team_workspace = provisioned.team_workspace;
        let agents_json = serde_json::to_string(&agents)?;

        // Project-bind side branch (best-effort; never affects team creation).
        let (project_id, folder_id) = self.resolve_binding_best_effort(user_id, &team_workspace).await;

        let row = TeamRow {
            id: team_id.clone(),
            user_id: user_id.to_owned(),
            name: req.name.clone(),
            workspace: team_workspace.clone(),
            workspace_mode: "shared".into(),
            agents: agents_json,
            lead_agent_id: lead_agent_id.clone(),
            session_mode: None,
            agents_version: "1.0.1".into(),
            created_at: now,
            updated_at: now,
            project_id,
            folder_id,
        };
        self.repo.create_team(&row).await?;

        let team = Team {
            id: team_id,
            name: req.name,
            workspace: team_workspace,
            agents,
            lead_agent_id,
            created_at: now,
            updated_at: now,
        };

        info!(
            team_id = %team.id,
            workspace_source = if shared_workspace.is_some() {
                "user_supplied"
            } else {
                "auto_from_leader"
            },
            agent_count = team.agents.len(),
            "Team created"
        );

        self.broadcast_team_created(user_id, &team.id, &team.name);

        self.build_team_response(user_id, &team).await
    }

    pub async fn list_teams(&self, user_id: &str) -> Result<Vec<TeamResponse>, TeamError> {
        let rows = self.repo.list_teams_by_user(user_id).await?;
        let mut teams = Vec::with_capacity(rows.len());
        for row in &rows {
            match Team::from_row(row) {
                Ok(team) => match self.build_team_response(user_id, &team).await {
                    Ok(resp) => teams.push(resp),
                    Err(e) => {
                        tracing::warn!(team_id = %row.id, error = %e, "skipping team with build error");
                    }
                },
                Err(e) => {
                    tracing::warn!(team_id = %row.id, error = %e, "skipping team with invalid agents JSON");
                }
            }
        }
        Ok(teams)
    }

    pub async fn get_team(&self, user_id: &str, team_id: &str) -> Result<TeamResponse, TeamError> {
        let lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;
        let row = self.load_owned_team_row(user_id, team_id).await?;
        // Project-bind side branch: lazily backfill binding only when a single
        // team is opened (never during list_teams / lease renew).
        self.backfill_team_binding_best_effort(&row).await;
        let team = Team::from_row(&row)?;
        // Deliberately does NOT reconcile legacy model facts. That repair reads
        // three extra tables PER MEMBER, and this is a plain read endpoint the
        // frontend hits whenever a team is opened. Session start owns the repair
        // (`ensure_session`), which is the point where a stale roster would
        // actually feed a rebuilt runtime.
        self.build_team_response(user_id, &team).await
    }

    pub async fn remove_team(&self, user_id: &str, team_id: &str) -> Result<(), TeamError> {
        let team = self.load_owned_team(user_id, team_id).await?;

        self.stop_team_runtime_and_agents(team_id, &team, AgentKillReason::TeamDeleted)
            .await?;

        for agent in &team.agents {
            let _ = self
                .conversation_port
                .delete_team_conversation(user_id, &agent.conversation_id)
                .await;
        }

        self.repo.delete_mailbox_by_team(user_id, team_id).await?;
        self.repo.delete_tasks_by_team(user_id, team_id).await?;
        self.repo.delete_team(user_id, team_id).await?;
        self.remove_idle_policy(user_id, team_id).await;

        // Cascade the team's sidebar ordering row (design §4.3, path 2). Members'
        // conversation rows are dropped by the conversation delete hook via the
        // `delete_team_conversation` calls above. Best-effort: an orphan `team`
        // row self-heals on read (the pinned group only emits teams present in
        // the live aggregate), so it never blocks deletion.
        self.remove_team_order_row(user_id, team_id).await;

        self.add_agent_locks.remove(team_id);

        info!(team_id = %team_id, "Team removed");
        self.broadcast_team_removed(user_id, team_id);
        Ok(())
    }

    /// Tear down a team's live runtime and every member agent process WITHOUT
    /// deleting any data. Shared by `remove_team` (which then drops the rows)
    /// and `stop_team_processes` (archive, which keeps them). Best-effort: a
    /// stuck kill is bounded by a 3s timeout, mirroring the delete path.
    async fn stop_team_runtime_and_agents(
        &self,
        team_id: &str,
        team: &Team,
        reason: AgentKillReason,
    ) -> Result<(), TeamError> {
        self.stop_session_unchecked(team_id).await?;

        let kill_futures: Vec<_> = team
            .agents
            .iter()
            .map(|agent| self.task_manager.kill_and_wait(&agent.conversation_id, Some(reason)))
            .collect();

        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            futures_util::future::join_all(kill_futures),
        )
        .await;
        Ok(())
    }

    /// Archive-time teardown: stop the team runtime and kill every member agent
    /// process, but keep all rows intact (the archive flip lives in the sidebar
    /// service). Mirrors the process-stopping half of `remove_team` so an
    /// archived team stops streaming just like a deleted one; unarchiving
    /// cold-starts a fresh runtime.
    pub async fn stop_team_processes(&self, user_id: &str, team_id: &str) -> Result<(), TeamError> {
        let team = self.load_owned_team(user_id, team_id).await?;
        self.stop_team_runtime_and_agents(team_id, &team, AgentKillReason::Archived)
            .await
    }

    pub async fn rename_team(&self, user_id: &str, team_id: &str, name: &str) -> Result<(), TeamError> {
        let membership = self.add_agent_locks.entry(team_id.to_owned()).or_default().clone();
        let _membership = membership.lock().await;
        self.load_owned_team(user_id, team_id).await?;

        self.repo
            .update_team(
                user_id,
                team_id,
                &UpdateTeamParams {
                    name: Some(name.to_owned()),
                    ..Default::default()
                },
            )
            .await?;
        self.broadcast_team_renamed(user_id, team_id, name);
        Ok(())
    }

    pub async fn add_agent(
        &self,
        user_id: &str,
        team_id: &str,
        req: AddAgentRequest,
    ) -> Result<TeamAgentResponse, TeamError> {
        let lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;

        let row = self.load_owned_team_row(user_id, team_id).await?;
        let mut team = Team::from_row(&row)?;
        let model = self
            .resolve_slot_model(user_id, req.assistant_id.as_deref(), req.backend.as_deref(), &req.model)
            .await?;
        let agent = self
            .provisioner()
            .add_agent(user_id, &row, &mut team, req, model)
            .await?;

        if let Some(session) = self.sessions.get(team_id).map(|e| Arc::clone(&e.session)) {
            let reservation = session.reserve_dynamic_member_attach(&agent);
            session.add_manual_agent(&agent).await?;
            let service = self
                .self_ref
                .upgrade()
                .ok_or_else(|| TeamError::InvalidRequest("add_agent requires a live TeamSessionService".into()))?;
            self.broadcast_agent_runtime_status(user_id, team_id, &agent, TeamAgentRuntimeStatus::Pending, None);
            spawn_attach_agent_process_bg(
                service,
                session,
                user_id.to_owned(),
                agent.clone(),
                self.task_manager.clone(),
                reservation,
                // User-initiated add: failures surface inline, do not wake leader.
                false,
            );
            info!(
                team_id = %team_id,
                slot_id = %agent.slot_id,
                assistant_id = %agent.assistant_id.as_deref().unwrap_or(""),
                role = %agent.role,
                notification_written = true,
                wake_requested = true,
                "manual teammate added"
            );
        } else {
            TeamEventEmitter::new(team_id.to_owned(), user_id.to_owned(), self.broadcaster.clone())
                .broadcast_agent_spawned(&agent);
            info!(
                team_id = %team_id,
                slot_id = %agent.slot_id,
                assistant_id = %agent.assistant_id.as_deref().unwrap_or(""),
                role = %agent.role,
                notification_written = false,
                wake_requested = false,
                "manual teammate added"
            );
        }

        self.build_agent_response(user_id, team_id, &agent).await
    }

    pub async fn remove_agent(&self, user_id: &str, team_id: &str, slot_id: &str) -> Result<(), TeamError> {
        self.remove_agent_with_caller(user_id, team_id, slot_id, None).await
    }

    pub(crate) async fn remove_agent_with_caller(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        caller: Option<&crate::tool_executor::TeamToolContext>,
    ) -> Result<(), TeamError> {
        let lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let (removed, session, removal_lease, _removing) = {
            let _guard = lock.lock().await;
            let team = self.load_owned_team(user_id, team_id).await?;
            let removed = team
                .agents
                .iter()
                .find(|agent| agent.slot_id == slot_id)
                .cloned()
                .ok_or_else(|| TeamError::AgentNotFound(slot_id.into()))?;
            if removed.role == crate::types::TeammateRole::Lead {
                return Err(TeamError::InvalidRequest("cannot remove the team lead".into()));
            }
            let session = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session));
            self.verify_tool_caller(caller, "team_send_message").await?;
            let removal = session.as_ref().map(|session| {
                let removal = session.member_runtimes().begin_remove(slot_id);
                session.seats().revoke(slot_id);
                removal
            });
            let removal_lease = match removal {
                Some(BeginRemove::Start(lease)) => Some(lease),
                Some(BeginRemove::Join(waiter)) => {
                    drop(_guard);
                    return match waiter.wait().await {
                        AttachOutcome::Removed => Ok(()),
                        AttachOutcome::Failed(failure) => Err(TeamError::MemberRuntimeFailed {
                            team_id: team_id.to_owned(),
                            slot_id: removed.slot_id,
                            conversation_id: removed.conversation_id,
                            public_reason: failure.public_reason,
                        }),
                        AttachOutcome::Ready | AttachOutcome::SessionStopped => {
                            Err(TeamError::SessionNotFound(team_id.to_owned()))
                        }
                    };
                }
                Some(BeginRemove::Absent | BeginRemove::SessionStopped) | None => None,
            };
            // Unattached or offline members have no runtime removal lease.
            // Keep the roster reservation while teardown runs outside this lock.
            let key = (team_id.to_owned(), slot_id.to_owned());
            self.pending_member_removals
                .entry(key.clone())
                .and_modify(|count| *count += 1)
                .or_insert(1);
            let removing = PendingMemberRemoval {
                removals: &self.pending_member_removals,
                key,
            };
            (removed, session, removal_lease, removing)
        };

        // Cancellation and process cleanup intentionally happen without the
        // membership lock. Concurrent ensure calls observe Removing and join
        // the same registry operation instead of starting a replacement.
        if let Some(session) = &session {
            // A revoked caller can still be releasing a commit that needs the
            // membership lock. Fence it after publishing the removal reservation.
            session.seats().fence_slot(slot_id).await;
            session.event_loops().remove(slot_id);
        }
        if let Err(kill_err) = self
            .task_manager
            .kill_and_wait_checked(&removed.conversation_id, Some(AgentKillReason::TeamDeleted))
            .await
        {
            if let (Some(session), Some(lease)) = (&session, removal_lease.as_ref()) {
                session
                    .member_runtimes()
                    .restore_attach_required_after_remove_persist_error(
                        lease,
                        MemberRuntimeFailure {
                            classification: "member_teardown_unconfirmed",
                            public_reason: format!(
                                "Agent process exit could not be confirmed before member removal: {kill_err}"
                            ),
                        },
                    );
                self.refresh_member_runtime_status(session).await;
            }
            return Err(TeamError::InvalidRequest(format!(
                "Cannot remove team member while process teardown is unconfirmed: {kill_err}"
            )));
        }

        let persist_result = {
            let _guard = lock.lock().await;
            let mut current = self.load_owned_team(user_id, team_id).await?;
            current.agents.retain(|agent| agent.slot_id != slot_id);
            let agents_json = serde_json::to_string(&current.agents)?;
            let result = self
                .repo
                .update_team(
                    user_id,
                    team_id,
                    &UpdateTeamParams {
                        agents: Some(agents_json),
                        ..Default::default()
                    },
                )
                .await;
            if result.is_ok()
                && removed.deputy
                && let Some(session) = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session))
            {
                let deputy_id = crate::types::deputy_slot(&current.agents).map(|agent| agent.slot_id.as_str());
                session.scheduler().apply_deputy_assignment(deputy_id, |_| {}).await;
            }
            result
        };

        if let Err(error) = persist_result {
            if let (Some(session), Some(lease)) = (&session, removal_lease.as_ref()) {
                session
                    .member_runtimes()
                    .restore_attach_required_after_remove_persist_error(
                        lease,
                        MemberRuntimeFailure {
                            classification: "membership_persist_failed",
                            public_reason: "Agent runtime needs to restart after membership update failed".to_owned(),
                        },
                    );
                self.refresh_member_runtime_status(session).await;
            }
            return Err(error.into());
        }

        let published_session = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session));
        let active_session = if let Some(current) = published_session {
            let current_removal_lease = if session.as_ref().is_some_and(|captured| Arc::ptr_eq(captured, &current)) {
                removal_lease
            } else {
                match current.member_runtimes().begin_remove(slot_id) {
                    BeginRemove::Start(lease) => Some(lease),
                    BeginRemove::Join(waiter) => {
                        let _ = waiter.wait().await;
                        None
                    }
                    BeginRemove::Absent | BeginRemove::SessionStopped => None,
                }
            };
            current.event_loops().remove(slot_id);
            let (removed_work, _remove_settle_guard) = current.work_coordinator().remove_slot_for_settlement(slot_id);
            if !removed_work.terminal_message_ids.is_empty()
                && let Err(mark_err) = current
                    .mailbox()
                    .mark_read_batch(team_id, &removed_work.terminal_message_ids)
                    .await
            {
                warn!(
                    team_id,
                    slot_id,
                    error = %mark_err,
                    "removed team member terminal mailbox mark-read failed"
                );
            }
            if let Err(kill_err) = self
                .task_manager
                .kill_and_wait_checked(&removed.conversation_id, Some(AgentKillReason::TeamDeleted))
                .await
            {
                warn!(
                    team_id,
                    slot_id,
                    conversation_id = %removed.conversation_id,
                    error = %kill_err,
                    "post-persist member teardown could not confirm process exit; slot retained in TeardownUnconfirmed"
                );
            }
            match current.scheduler().remove_agent(slot_id).await {
                Ok(_) | Err(TeamError::AgentNotFound(_)) => {}
                Err(error) => return Err(error),
            }
            if let Some(lease) = current_removal_lease.as_ref() {
                current.member_runtimes().finish_remove(lease);
            }
            Some((current, _remove_settle_guard))
        } else {
            None
        };

        if let Err(error) = self
            .conversation_port
            .delete_team_conversation(user_id, &removed.conversation_id)
            .await
        {
            warn!(
                team_id,
                slot_id,
                conversation_id = %removed.conversation_id,
                error = %error,
                "removed team member conversation cleanup failed"
            );
        }

        if let Some((session, remove_settle_guard)) = active_session {
            if self.capture_published_session(&session).is_some() {
                let notify_res = session.notify_leader_membership_removed(&removed).await;
                self.refresh_member_runtime_status(&session).await;
                drop(remove_settle_guard);
                notify_res?;
                info!(
                    team_id = %team_id,
                    slot_id = %removed.slot_id,
                    assistant_id = %removed.assistant_id.as_deref().unwrap_or(""),
                    role = %removed.role,
                    notification_written = true,
                    wake_requested = true,
                    "manual teammate removed"
                );
            } else {
                drop(remove_settle_guard);
                TeamEventEmitter::new(team_id.to_owned(), user_id.to_owned(), self.broadcaster.clone())
                    .broadcast_agent_removed(slot_id);
                info!(
                    team_id = %team_id,
                    slot_id = %removed.slot_id,
                    assistant_id = %removed.assistant_id.as_deref().unwrap_or(""),
                    role = %removed.role,
                    notification_written = false,
                    wake_requested = false,
                    "manual teammate removed while session inactive"
                );
            }
        } else {
            TeamEventEmitter::new(team_id.to_owned(), user_id.to_owned(), self.broadcaster.clone())
                .broadcast_agent_removed(slot_id);
            info!(
                team_id = %team_id,
                slot_id = %removed.slot_id,
                assistant_id = %removed.assistant_id.as_deref().unwrap_or(""),
                role = %removed.role,
                notification_written = false,
                wake_requested = false,
                "manual teammate removed"
            );
        }

        Ok(())
    }

    pub async fn rename_agent(&self, user_id: &str, team_id: &str, slot_id: &str, name: &str) -> Result<(), TeamError> {
        self.rename_agent_with_caller(user_id, team_id, slot_id, name, None)
            .await
    }

    pub(crate) async fn rename_agent_with_caller(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        name: &str,
        caller: Option<&crate::tool_executor::TeamToolContext>,
    ) -> Result<(), TeamError> {
        let lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;

        let mut team = self.load_owned_team(user_id, team_id).await?;

        if caller.is_some() {
            let target = team
                .agents
                .iter()
                .find(|agent| agent.slot_id == slot_id)
                .ok_or_else(|| TeamError::AgentNotFound(slot_id.into()))?;
            crate::mcp::tools::authorize_tool_target(caller, aionui_api_types::TeamToolName::TeamRenameAgent, target)?;
        }

        let normalized = crate::scheduler::normalize_name(name);
        if normalized.is_empty() {
            return Err(TeamError::InvalidRequest(
                "rename_agent.name is empty after normalization".into(),
            ));
        }

        // Uniqueness check against all other agents in the team.
        let has_conflict = team
            .agents
            .iter()
            .any(|a| a.slot_id != slot_id && crate::scheduler::normalize_name(&a.name) == normalized);
        if has_conflict {
            return Err(TeamError::DuplicateAgentName(name.to_owned()));
        }

        let agent = team
            .agents
            .iter_mut()
            .find(|a| a.slot_id == slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.into()))?;
        agent.name = name.to_owned();

        self.verify_tool_caller(caller, "team_rename_agent").await?;
        let agents_json = serde_json::to_string(&team.agents)?;
        self.repo
            .update_team(
                user_id,
                team_id,
                &UpdateTeamParams {
                    agents: Some(agents_json),
                    ..Default::default()
                },
            )
            .await?;

        if let Some(session) = self.sessions.get(team_id).map(|e| Arc::clone(&e.session)) {
            let _ = session.rename_agent(slot_id, name).await;
        }

        Ok(())
    }

    pub async fn update_agent_model(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        model: &str,
    ) -> Result<(), TeamError> {
        let model = model.trim();
        if model.is_empty() {
            return Err(TeamError::InvalidRequest("model must not be empty".into()));
        }
        self.persist_member_model_selection(user_id, team_id, slot_id, model, ModelPersistTrigger::ExplicitRequest)
            .await
    }

    /// Record that a team member's model is now `model`, in every place a rebuilt
    /// member runtime reads it from.
    ///
    /// Sole implementation on purpose. A model switch has to land in three places
    /// — the conversation's persisted runtime state, the team roster, and the live
    /// session's in-memory agent — and both entry points (the explicit model
    /// endpoint and the generic config-option path) must update all three.
    /// Previously each did half and the frontend chained them, so a failure
    /// between the two calls left the runtime switched and the roster stale.
    async fn persist_member_model_selection(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        model: &str,
        trigger: ModelPersistTrigger,
    ) -> Result<(), TeamError> {
        let model = aionui_common::ModelSelectionKind::explicit(Some(model)).unwrap_or_else(|| model.trim());
        let lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;
        let mut team = self.load_owned_team(user_id, team_id).await?;
        let target = team
            .agents
            .iter()
            .find(|agent| agent.slot_id == slot_id)
            .cloned()
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        // Only an explicit preference update is refused mid-start. When the
        // runtime has ALREADY accepted the switch, refusing here would drop the
        // persistence and silently revert the member on its next rebuild.
        if matches!(trigger, ModelPersistTrigger::ExplicitRequest)
            && self.member_runtime_is_starting(team_id, &target.slot_id)
        {
            return Err(Self::member_runtime_starting_error(team_id, &target));
        }
        let agent = team
            .agents
            .iter_mut()
            .find(|agent| agent.slot_id == slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        let conversation_id = agent.conversation_id.clone();

        let expected_ticket = match &trigger {
            ModelPersistTrigger::ExplicitRequest => None,
            ModelPersistTrigger::RuntimeConfirmed {
                conversation_id: source,
                ticket,
            } => {
                if source != &conversation_id {
                    return Err(TeamError::ContextResetRejected(
                        ContextResetDiagnostic::AnchorCasConflict,
                    ));
                }
                ticket.as_ref()
            }
        };
        let already_persisted = matches!(trigger, ModelPersistTrigger::ExplicitRequest)
            && self
                .conversation_port
                .apply_attached_antigravity_model(&conversation_id, model)
                .await?;
        let _anchor_commit = if already_persisted {
            aionui_db::lock_acp_session_anchor(&conversation_id).await
        } else {
            self.conversation_port
                .persist_confirmed_model(&conversation_id, model, expected_ticket)
                .await?
        };
        agent.model = model.to_owned();
        self.repo
            .update_team(
                user_id,
                team_id,
                &UpdateTeamParams {
                    agents: Some(serde_json::to_string(&team.agents)?),
                    ..Default::default()
                },
            )
            .await?;

        if let Some(session) = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session)) {
            session.update_agent_model(slot_id, model).await?;
        }
        info!(
            team_id,
            slot_id,
            conversation_id,
            model,
            trigger = trigger.as_str(),
            "team agent model preference persisted"
        );
        Ok(())
    }

    async fn reconcile_legacy_team_models(
        &self,
        user_id: &str,
        team_id: &str,
        team: &mut Team,
    ) -> Result<(), TeamError> {
        fn normalize_team_agent_model(model: Option<&str>, is_antigravity: bool) -> Option<&str> {
            if is_antigravity {
                aionui_common::ModelSelectionKind::explicit(model)
            } else {
                model.map(str::trim).filter(|value| !value.is_empty())
            }
        }

        let mut roster_changed = false;
        let mut repaired = Vec::new();

        for agent in &mut team.agents {
            let facts = self
                .conversation_port
                .conversation_model_facts(&agent.conversation_id)
                .await?;
            let is_antigravity = agent.backend.eq_ignore_ascii_case("antigravity")
                || agent
                    .conversation_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("antigravity"));
            let explicit_selection = normalize_team_agent_model(facts.confirmed_model_id.as_deref(), is_antigravity);
            let Some(model) = explicit_selection
                .or_else(|| normalize_team_agent_model(Some(&agent.model), is_antigravity))
                .map(str::to_owned)
            else {
                continue;
            };
            let seed_changed = facts.runtime_seed_model_id.as_deref() != Some(model.as_str());
            let agent_changed = explicit_selection.is_some() && agent.model != model;
            let mut repaired_seed = seed_changed;
            if explicit_selection.is_some() && (seed_changed || agent_changed) {
                drop(
                    self.conversation_port
                        .persist_confirmed_model(&agent.conversation_id, &model, None)
                        .await?,
                );
            } else if is_antigravity && explicit_selection.is_none() {
                repaired_seed = self
                    .conversation_port
                    .reconcile_antigravity_model_seed(&agent.conversation_id, &model, seed_changed)
                    .await?;
            } else if seed_changed {
                self.conversation_port
                    .patch_runtime_config(&agent.conversation_id, serde_json::json!({ "current_model_id": model }))
                    .await?;
            }
            if agent_changed {
                agent.model.clone_from(&model);
                roster_changed = true;
            }
            if repaired_seed || agent_changed {
                repaired.push((agent.slot_id.clone(), model));
            }
        }

        if roster_changed {
            self.repo
                .update_team(
                    user_id,
                    team_id,
                    &UpdateTeamParams {
                        agents: Some(serde_json::to_string(&team.agents)?),
                        ..Default::default()
                    },
                )
                .await?;
        }
        if let Some(session) = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session)) {
            for (slot_id, model) in &repaired {
                session.update_agent_model(slot_id, model).await?;
            }
        }
        if !repaired.is_empty() {
            info!(
                team_id,
                repaired_agent_count = repaired.len(),
                "reconciled legacy team model facts"
            );
        }
        Ok(())
    }

    /// Start the team's MCP server and rebuild every agent process so it
    /// carries a fresh `team_mcp_stdio_config` pointing at the new server.
    ///
    /// Flow (mcp.md §4.3):
    /// 1. Start `TeamSession` (opens the MCP TCP server).
    /// 2. For each agent: persist `team_mcp_stdio_config` into
    ///    `conversation.extra` → `task_manager.kill_and_wait(conv_id, TeamMcpRebuild)`
    ///    → `TeamConversationProvisioningPort::warmup_agent_process(...)`
    ///    rebuilds the ACP process with
    ///    the new extra.
    /// 3. Spawn per-agent event loops that drain the mailbox whenever notified.
    /// 4. Only insert into `sessions` after every step above succeeds — on
    ///    any failure, stop the session and leave the map untouched so a
    ///    retry can start cleanly.
    pub async fn ensure_session(&self, user_id: &str, team_id: &str) -> Result<(), TeamError> {
        self.ensure_session_with_context_recovery(user_id, team_id, Ok(()))
            .await
    }

    pub(crate) async fn ensure_session_with_context_recovery(
        &self,
        user_id: &str,
        team_id: &str,
        recovery: Result<(), aionui_auth::ContextOwnerRequired>,
    ) -> Result<(), TeamError> {
        self.load_owned_team_row(user_id, team_id).await?;
        // Warming the runtime changes its last activity timestamp.
        self.check_idle_leader(user_id, team_id, None, now_ms()).await;
        self.ensure_session_inner(team_id, Some(user_id)).await?;
        let session = self.published_session(team_id)?;
        if let Some(leader) = session.scheduler().find_lead_slot_id().await
            && session.work_coordinator().context_reset_gate(&leader).is_some()
        {
            let agent = session.scheduler().get_agent(&leader).await?;
            self.resume_failed_context_reset(&session, &agent, recovery).await?;
        }
        Ok(())
    }

    async fn ensure_session_inner(&self, team_id: &str, requested_user_id: Option<&str>) -> Result<(), TeamError> {
        self.ensure_session_inner_with_reset(team_id, requested_user_id, None)
            .await
    }

    async fn ensure_session_inner_with_reset(
        &self,
        team_id: &str,
        requested_user_id: Option<&str>,
        initial_reset: Option<(&TeamAgent, &ContextResetGate)>,
    ) -> Result<(), TeamError> {
        let membership_lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let membership_guard = membership_lock.lock().await;

        let row = match self.repo.get_team_for_restore(team_id).await {
            Ok(Some(row)) => row,
            Ok(None) => {
                if let Some(user_id) = requested_user_id {
                    self.broadcast_session_status(
                        user_id,
                        team_id,
                        TeamSessionStatus::Failed,
                        Some(TeamSessionPhase::LoadingTeam),
                        |p| {
                            p.error = Some(format!("team not found: {team_id}"));
                        },
                    );
                }
                return Err(TeamError::TeamNotFound(team_id.into()));
            }
            Err(e) => {
                if let Some(user_id) = requested_user_id {
                    self.broadcast_session_status(
                        user_id,
                        team_id,
                        TeamSessionStatus::Failed,
                        Some(TeamSessionPhase::LoadingTeam),
                        |p| {
                            p.error = Some(e.to_string());
                        },
                    );
                }
                return Err(e.into());
            }
        };
        let user_id = row.user_id.clone();
        let mut team = Team::from_row(&row)?;
        self.reconcile_legacy_team_models(&user_id, team_id, &mut team).await?;
        let agents_snapshot: Vec<TeamAgent> = team.agents.clone();

        if let Some(session) = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session)) {
            if initial_reset.is_some() {
                return Ok(());
            }
            let work = self
                .reserve_member_runtime_reconciliation(&session, &agents_snapshot)
                .await?;
            drop(membership_guard);
            self.complete_member_runtime_reconciliation(team_id, &user_id, Arc::clone(&session), work)
                .await?;
            self.sweep_auto_context_resets(&session).await;
            return Ok(());
        }

        let lock = self
            .ensure_session_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let ensure_guard = lock.lock().await;

        if let Some(session) = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session)) {
            if initial_reset.is_some() {
                return Ok(());
            }
            let work = self
                .reserve_member_runtime_reconciliation(&session, &agents_snapshot)
                .await?;
            drop(membership_guard);
            drop(ensure_guard);
            self.complete_member_runtime_reconciliation(team_id, &user_id, Arc::clone(&session), work)
                .await?;
            self.sweep_auto_context_resets(&session).await;
            return Ok(());
        }

        self.broadcast_session_status(
            &user_id,
            team_id,
            TeamSessionStatus::Starting,
            Some(TeamSessionPhase::LoadingTeam),
            |_| {},
        );

        self.broadcast_session_status(
            &user_id,
            team_id,
            TeamSessionStatus::Starting,
            Some(TeamSessionPhase::StartingBridge),
            |_| {},
        );

        let session = match TeamSession::start_with_prompt_dump(
            team,
            self.repo.clone(),
            self.broadcaster.clone(),
            self.backend_binary_path.clone(),
            self.task_manager.clone(),
            self.turn_port.clone(),
            self.cancellation_port.clone(),
            self.projection_store.clone(),
            user_id.clone(),
            self.self_ref.clone(),
            self.prompt_dump.clone(),
        )
        .await
        {
            Ok(session) => Arc::new(session.with_slash_command_port(self.slash_command_port.clone())),
            Err(e) => {
                self.broadcast_session_status(
                    &user_id,
                    team_id,
                    TeamSessionStatus::Failed,
                    Some(TeamSessionPhase::StartingBridge),
                    |p| {
                        p.error = Some(e.to_string());
                    },
                );
                return Err(e);
            }
        };

        self.broadcast_session_status(
            &user_id,
            team_id,
            TeamSessionStatus::Starting,
            Some(TeamSessionPhase::AttachingAgents),
            |_| {},
        );

        let service = self
            .self_ref
            .upgrade()
            .ok_or_else(|| TeamError::InvalidRequest("team service is shutting down".to_owned()))?;

        // Leader-only warmup: only the lead slot is attached at first start.
        // Teammates stay dormant (Absent in the registry) until a delivery
        // lazily wakes them (spec 5.1).
        let Some(leader) = agents_snapshot
            .iter()
            .find(|agent| agent.role == TeammateRole::Lead)
            .cloned()
        else {
            let error = TeamError::InvalidRequest("team has no lead agent".to_owned());
            self.broadcast_session_status(
                &user_id,
                team_id,
                TeamSessionStatus::Failed,
                Some(TeamSessionPhase::AttachingAgents),
                |p| p.error = Some(error.to_string()),
            );
            session.stop();
            return Err(error);
        };

        let reset_leader = if let Some((target, gate)) = initial_reset {
            if !agents_snapshot
                .iter()
                .any(|agent| agent.slot_id == target.slot_id && agent.conversation_id == target.conversation_id)
            {
                session.stop();
                return Err(TeamError::AgentNotFound(target.slot_id.clone()));
            }
            // Install before session publication, any leader warmup and recovery.
            session
                .work_coordinator()
                .begin_context_reset(
                    &target.slot_id,
                    crate::team_run::target_role_for(target.role),
                    gate,
                    false,
                )
                .map_err(|_| TeamError::ContextResetInterrupted)?;
            target.slot_id == leader.slot_id
        } else {
            false
        };

        // Publish the session BEFORE attaching so the single attach path
        // (`attach_member_runtime`) observes it as the current published
        // session. Drop the startup guards before awaiting the attach: that
        // path re-acquires the membership lock (via `refresh_member_runtime_status`)
        // and the ensure lock (via `cleanup_stale_member_runtime_task` on
        // failure), so holding them here would deadlock. Concurrent ensures
        // that were blocked on membership_guard now observe the published
        // session and take the reconciliation path instead of cold-starting.
        let slow_monitor_handle = Self::spawn_slow_monitor(session.clone());
        let entry = SessionEntry {
            session: session.clone(),
            slow_monitor_handle,
        };
        self.sessions.insert(team_id.to_owned(), entry);
        drop(membership_guard);
        drop(ensure_guard);

        let leader_outcome = if reset_leader {
            // The reset owns the leader's first attach, after its old anchor is cleared.
            AttachOutcome::Ready
        } else {
            self.broadcast_agent_runtime_status(&user_id, team_id, &leader, TeamAgentRuntimeStatus::Pending, None);
            match session.member_runtimes().reserve_attach(&leader.slot_id, false) {
                ReserveAttach::Start(lease) => {
                    attach_member_runtime(
                        Arc::clone(&service),
                        session.clone(),
                        user_id.clone(),
                        leader.clone(),
                        self.task_manager.clone(),
                        lease,
                        // Leader cold-start failure bubbles to a session-level Failed
                        // (full-screen card), not an inline per-member notice.
                        false,
                    )
                    .await
                }
                ReserveAttach::Join(waiter) | ReserveAttach::Removing(waiter) => waiter.wait().await,
                ReserveAttach::AlreadyReady => AttachOutcome::Ready,
                ReserveAttach::SessionStopped => AttachOutcome::SessionStopped,
            }
        };

        match leader_outcome {
            AttachOutcome::Ready | AttachOutcome::Removed => {}
            AttachOutcome::Failed(failure) => {
                self.broadcast_session_status(
                    &user_id,
                    team_id,
                    TeamSessionStatus::Failed,
                    Some(TeamSessionPhase::AttachingAgents),
                    |p| p.error = Some(failure.public_reason.clone()),
                );
                session.stop();
                self.sessions.remove(team_id);
                return Err(TeamError::MemberRuntimeFailed {
                    team_id: team_id.to_owned(),
                    slot_id: leader.slot_id.clone(),
                    conversation_id: leader.conversation_id.clone(),
                    public_reason: failure.public_reason,
                });
            }
            AttachOutcome::SessionStopped => {
                session.stop();
                self.sessions.remove(team_id);
                return Err(TeamError::InvalidRequest(
                    "team session stopped during leader warmup".to_owned(),
                ));
            }
        }

        // Teammates start dormant; the leader's Ready was already broadcast by
        // its successful attach.
        for agent in agents_snapshot.iter().filter(|a| a.role != TeammateRole::Lead) {
            self.broadcast_agent_runtime_status(&user_id, team_id, agent, TeamAgentRuntimeStatus::Dormant, None);
        }

        if reset_leader {
            return Ok(());
        }
        self.broadcast_session_status(
            &user_id,
            team_id,
            TeamSessionStatus::Starting,
            Some(TeamSessionPhase::Recovering),
            |_| {},
        );

        if let Err(err) = session.try_start_recovery_drain("ensure_session_ready").await {
            warn!(
                team_id,
                error = %err,
                "team recovery scan failed after session ensure"
            );
        }

        self.broadcast_session_status(&user_id, team_id, TeamSessionStatus::Ready, None, |p| {
            p.server_count = Some(agents_snapshot.len());
        });
        self.sweep_auto_context_resets(&session).await;

        Ok(())
    }

    async fn reserve_member_runtime_reconciliation(
        &self,
        session: &Arc<TeamSession>,
        agents: &[TeamAgent],
    ) -> Result<Vec<MemberRuntimeReconcileWork>, TeamError> {
        let scheduler_slots = session
            .scheduler()
            .list_agents()
            .await
            .into_iter()
            .map(|agent| agent.slot_id)
            .collect::<HashSet<_>>();
        let mut work = Vec::new();

        for agent in agents {
            if !scheduler_slots.contains(&agent.slot_id) {
                session.scheduler().add_agent(agent).await;
            }
            if session.work_coordinator().context_reset_gate(&agent.slot_id).is_some() {
                continue;
            }
            let snapshot = session.member_runtimes().snapshot(&agent.slot_id);
            // Skip dormant teammates: an Absent non-lead member was never
            // triggered, so a re-ensure (second warmupSession, model switch,
            // retry) must NOT wake it, or it would punch through lazy warmup
            // (spec 5.1). The leader, Ready-repair, Failed-retry, and in-flight
            // members still reconcile.
            if matches!(snapshot, MemberRuntimeSnapshot::Absent) && agent.role != TeammateRole::Lead {
                continue;
            }
            let reservation = match snapshot {
                MemberRuntimeSnapshot::Ready if self.task_manager.get_task(&agent.conversation_id).is_none() => {
                    session.member_runtimes().reserve_repair(&agent.slot_id)
                }
                MemberRuntimeSnapshot::Ready => ReserveAttach::AlreadyReady,
                _ => session.member_runtimes().reserve_attach(&agent.slot_id, true),
            };

            match reservation {
                ReserveAttach::Start(owner) => {
                    self.broadcast_agent_runtime_status(
                        session.user_id(),
                        session.team_id(),
                        agent,
                        TeamAgentRuntimeStatus::Pending,
                        None,
                    );
                    work.push(MemberRuntimeReconcileWork {
                        agent: agent.clone(),
                        waiter: owner.waiter(),
                        owner: Some(owner),
                    });
                }
                ReserveAttach::Join(waiter) | ReserveAttach::Removing(waiter) => {
                    info!(
                        team_id = session.team_id(),
                        slot_id = agent.slot_id,
                        conversation_id = agent.conversation_id,
                        operation_id = waiter.operation_id(),
                        generation = session.generation(),
                        duration_ms = 0,
                        error_classification = "none",
                        "team member runtime reconciliation waiting"
                    );
                    work.push(MemberRuntimeReconcileWork {
                        agent: agent.clone(),
                        waiter,
                        owner: None,
                    });
                }
                ReserveAttach::AlreadyReady => {}
                ReserveAttach::SessionStopped => {
                    return Err(TeamError::InvalidRequest(
                        "team session stopped during reconciliation reservation".to_owned(),
                    ));
                }
            }
        }
        Ok(work)
    }

    async fn complete_member_runtime_reconciliation(
        &self,
        team_id: &str,
        user_id: &str,
        session: Arc<TeamSession>,
        work: Vec<MemberRuntimeReconcileWork>,
    ) -> Result<(), TeamError> {
        // Session-level `Starting` is leader-scoped (spec 5.4/5.5): only a
        // leader (re)attach may raise the overlay. Reconciliation that touches
        // only teammates (Ready-repair, Failed-retry of a non-lead member) keeps
        // its progress inline via `agentRuntimeStatusChanged`.
        if work.iter().any(|item| item.agent.role == TeammateRole::Lead) {
            self.publish_member_runtime_starting_if_current(&session);
        }
        let mut waiters = Vec::with_capacity(work.len());
        for item in work {
            let waiter = item.waiter;
            if let Some(owner) = item.owner {
                tokio::spawn(attach_member_runtime(
                    self.self_ref
                        .upgrade()
                        .ok_or_else(|| TeamError::InvalidRequest("team service is shutting down".to_owned()))?,
                    Arc::clone(&session),
                    user_id.to_owned(),
                    item.agent.clone(),
                    self.task_manager.clone(),
                    owner,
                    // Reconciliation repairs runtimes without a fresh delivery to
                    // re-delegate; failures surface via runtime status only.
                    false,
                ));
            }
            waiters.push((item.agent, waiter));
        }

        let outcomes = futures_util::future::join_all(
            waiters
                .into_iter()
                .map(|(agent, waiter)| async move { (agent, waiter.wait().await) }),
        )
        .await;

        let membership_lock = self
            .add_agent_locks
            .entry(team_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _membership_guard = membership_lock.lock().await;
        let current_agents = match self.repo.get_team(user_id, team_id).await? {
            Some(row) => Team::from_row(&row)?.agents,
            None => return Err(TeamError::TeamNotFound(team_id.to_owned())),
        };
        let current_slots = current_agents
            .iter()
            .map(|agent| agent.slot_id.as_str())
            .collect::<HashSet<_>>();
        let current_session = self
            .sessions
            .get(team_id)
            .ok_or_else(|| TeamError::SessionNotFound(team_id.to_owned()))?;
        if !Arc::ptr_eq(&current_session.session, &session) {
            return Err(TeamError::SessionNotFound(team_id.to_owned()));
        }

        for (agent, outcome) in outcomes {
            if !current_slots.contains(agent.slot_id.as_str()) {
                continue;
            }
            match outcome {
                AttachOutcome::Ready | AttachOutcome::Removed => {}
                AttachOutcome::Failed(failure) => {
                    // Session-level Failed / the whole-team error are leader-scoped
                    // (spec 5.4/5.5): only a leader failure raises the full-screen
                    // failure card and blocks the team. A teammate reconciliation
                    // failure stays inline — its `agentRuntimeStatusChanged=failed`
                    // already fired in `attach_member_runtime` — and the team stays
                    // usable because the leader is ready. `ensure_session` (invoked
                    // on mount, model switches, and before sends via warmupSession)
                    // must not fail just because an unrelated teammate is broken.
                    if agent.role == TeammateRole::Lead {
                        self.broadcast_session_status(
                            user_id,
                            team_id,
                            TeamSessionStatus::Failed,
                            Some(TeamSessionPhase::AttachingAgents),
                            |payload| payload.error = Some(failure.public_reason.clone()),
                        );
                        return Err(TeamError::MemberRuntimeFailed {
                            team_id: team_id.to_owned(),
                            slot_id: agent.slot_id,
                            conversation_id: agent.conversation_id,
                            public_reason: failure.public_reason,
                        });
                    }
                }
                AttachOutcome::SessionStopped => {
                    return Err(TeamError::InvalidRequest(
                        "team session stopped during reconciliation".to_owned(),
                    ));
                }
            }
        }

        self.broadcast_session_status(user_id, team_id, TeamSessionStatus::Ready, None, |payload| {
            payload.server_count = Some(current_agents.len());
        });
        Ok(())
    }

    pub(crate) async fn cleanup_stale_member_runtime_task(
        &self,
        captured_session: &TeamSession,
        conversation_id: &str,
    ) {
        let lock = self
            .ensure_session_locks
            .entry(captured_session.team_id().to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _guard = lock.lock().await;
        if self
            .sessions
            .get(captured_session.team_id())
            .is_some_and(|entry| !std::ptr::eq(entry.session.as_ref(), captured_session))
        {
            return;
        }
        self.task_manager
            .kill_and_wait(conversation_id, Some(AgentKillReason::TeamMcpRebuild))
            .await;
    }

    pub async fn get_conversation_config_options(
        &self,
        user_id: &str,
        team_id: &str,
        conversation_id: &str,
    ) -> Result<GetConfigOptionsResponse, TeamError> {
        let row = self.load_owned_team_row(user_id, team_id).await?;

        let team = Team::from_row(&row)?;
        let member = team
            .agents
            .iter()
            .find(|agent| agent.conversation_id == conversation_id)
            .ok_or_else(|| TeamError::AgentNotFound(conversation_id.to_owned()))?;
        if self.member_runtime_is_starting(team_id, &member.slot_id) {
            return Err(Self::member_runtime_starting_error(team_id, member));
        }

        self.conversation_port.get_config_options(conversation_id).await
    }

    pub async fn set_conversation_config_option(
        &self,
        user_id: &str,
        team_id: &str,
        conversation_id: &str,
        option_id: &str,
        request: SetConfigOptionRequest,
    ) -> Result<SetConfigOptionResponse, TeamError> {
        let row = self.load_owned_team_row(user_id, team_id).await?;
        let team = Team::from_row(&row)?;
        let member = team
            .agents
            .iter()
            .find(|agent| agent.conversation_id == conversation_id)
            .ok_or_else(|| TeamError::AgentNotFound(conversation_id.to_owned()))?;
        if self.member_runtime_is_starting(team_id, &member.slot_id) {
            return Err(Self::member_runtime_starting_error(team_id, member));
        }

        let options = self.conversation_port.get_config_options(conversation_id).await?;
        let is_global_mode = member.role == TeammateRole::Lead
            && options.config_options.iter().any(|option| {
                option.id == option_id && (option.category.as_deref() == Some("mode") || option.id == "mode")
            });
        if is_global_mode
            && let Some(starting_member) = team
                .agents
                .iter()
                .find(|agent| self.member_runtime_is_starting(team_id, &agent.slot_id))
        {
            return Err(Self::member_runtime_starting_error(team_id, starting_member));
        }
        // Matches the frontend's own model-option lookup (category first, then a
        // literal `model` id), so both sides agree on which option is the model.
        let is_model_option = option_id == "model"
            || options.config_options.iter().any(|option| {
                option.id == option_id && (option.category.as_deref() == Some("model") || option.id == "model")
            });
        let slot_id = member.slot_id.clone();
        // Captured before the call moves `request`. This is the value to persist,
        // NOT the option's `current_value` in the response: a `PendingNextTurn`
        // confirmation deliberately still reads back the OLD value, so echoing the
        // readback would persist the model the user just switched away from.
        let requested_model = is_model_option.then(|| request.value.trim().to_owned());

        let (response, ticket) = self
            .conversation_port
            .set_config_option(conversation_id, option_id, request)
            .await?;

        // The runtime accepted the switch, so the roster and the persisted
        // conversation state must follow — including for `PendingNextTurn`, where
        // the value governs from the next turn and would otherwise be lost on the
        // next rebuild. Report a superseded attempt as a conflict. Other
        // persistence failures are logged for session-start reconciliation.
        if let Some(model) = requested_model.filter(|value| !value.is_empty())
            && matches!(
                response.confirmation,
                ConfigOptionConfirmation::Observed | ConfigOptionConfirmation::PendingNextTurn
            )
            && let Err(error) = self
                .persist_member_model_selection(
                    user_id,
                    team_id,
                    &slot_id,
                    &model,
                    ModelPersistTrigger::RuntimeConfirmed {
                        conversation_id: conversation_id.to_owned(),
                        ticket,
                    },
                )
                .await
        {
            if matches!(
                error,
                TeamError::ContextResetRejected(ContextResetDiagnostic::AnchorCasConflict)
            ) {
                return Err(error);
            }
            warn!(
                team_id,
                slot_id,
                conversation_id,
                model,
                error = %error,
                "team member model switch applied but could not be persisted"
            );
        }

        Ok(response)
    }

    fn member_runtime_is_starting(&self, team_id: &str, slot_id: &str) -> bool {
        self.sessions
            .get(team_id)
            .and_then(|entry| entry.session.work_coordinator().slot_snapshot(slot_id))
            .is_some_and(|snapshot| matches!(snapshot.runtime_constraint, RuntimeConstraint::Starting { .. }))
    }

    fn member_runtime_starting_error(team_id: &str, member: &TeamAgent) -> TeamError {
        TeamError::MemberRuntimeStarting {
            team_id: team_id.to_owned(),
            slot_id: member.slot_id.clone(),
            conversation_id: member.conversation_id.clone(),
        }
    }

    fn broadcast_session_status<F>(
        &self,
        user_id: &str,
        team_id: &str,
        status: TeamSessionStatus,
        phase: Option<TeamSessionPhase>,
        customize: F,
    ) where
        F: FnOnce(&mut TeamSessionStatusPayload),
    {
        let mut payload = TeamSessionStatusPayload {
            team_id: team_id.to_owned(),
            status,
            phase,
            server_count: None,
            error: None,
        };
        customize(&mut payload);
        // Session-level status drives the full-screen warmup overlay (leader-only,
        // spec 5.4/5.5). This is a low-volume lifecycle boundary per team, so log
        // at info for production diagnosability — the reason is already the
        // sanitized public failure text, never a raw payload.
        info!(
            team_id = %payload.team_id,
            status = ?payload.status,
            phase = ?payload.phase,
            server_count = ?payload.server_count,
            error = payload.error.as_deref().unwrap_or(""),
            "team session status broadcast"
        );
        // Keep per-user scoping so the overlay event reaches only the owning
        // user's WebSocket subscribers.
        let mut value = serde_json::to_value(payload).expect("serialize team session status payload");
        value["user_id"] = serde_json::Value::String(user_id.to_owned());
        let event = WebSocketMessage::new(TEAM_SESSION_STATUS_CHANGED_EVENT, value);
        self.broadcaster.broadcast(event);
    }

    fn spawn_slow_monitor(session: Arc<TeamSession>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let snapshot = session.work_coordinator().snapshot();
                session.team_run_manager().publish_snapshot_update(&snapshot);
            }
        })
    }

    fn broadcast_team_created(&self, user_id: &str, team_id: &str, team_name: &str) {
        info!(team_id = %team_id, event_name = TEAM_CREATED_EVENT, "team event broadcast");
        self.broadcaster.broadcast(WebSocketMessage::new(
            TEAM_CREATED_EVENT,
            serde_json::json!({ "user_id": user_id, "team_id": team_id, "team_name": team_name }),
        ));
        self.broadcast_team_list_changed(user_id, team_id, "created");
    }

    fn broadcast_team_removed(&self, user_id: &str, team_id: &str) {
        info!(team_id = %team_id, event_name = TEAM_REMOVED_EVENT, "team event broadcast");
        self.broadcaster.broadcast(WebSocketMessage::new(
            TEAM_REMOVED_EVENT,
            serde_json::json!({ "user_id": user_id, "team_id": team_id }),
        ));
        self.broadcast_team_list_changed(user_id, team_id, "removed");
    }

    fn broadcast_team_renamed(&self, user_id: &str, team_id: &str, team_name: &str) {
        info!(team_id = %team_id, event_name = TEAM_RENAMED_EVENT, "team event broadcast");
        self.broadcaster.broadcast(WebSocketMessage::new(
            TEAM_RENAMED_EVENT,
            serde_json::json!({ "user_id": user_id, "team_id": team_id, "team_name": team_name }),
        ));
        self.broadcast_team_list_changed(user_id, team_id, "renamed");
    }

    fn broadcast_team_list_changed(&self, user_id: &str, team_id: &str, action: &str) {
        info!(team_id = %team_id, event_name = crate::events::TEAM_LIST_CHANGED_EVENT, action, "team event broadcast");
        self.broadcaster.broadcast(WebSocketMessage::new(
            crate::events::TEAM_LIST_CHANGED_EVENT,
            serde_json::json!({ "user_id": user_id, "team_id": team_id, "action": action }),
        ));
    }

    pub(crate) fn broadcast_agent_runtime_status(
        &self,
        user_id: &str,
        team_id: &str,
        agent: &TeamAgent,
        status: TeamAgentRuntimeStatus,
        error: Option<String>,
    ) {
        TeamEventEmitter::new(team_id.to_owned(), user_id.to_owned(), self.broadcaster.clone())
            .broadcast_agent_runtime_status(agent, status, error);
    }

    /// Register an event loop for an attaching agent.
    ///
    /// Called from `attach_member_runtime` (the single attach path used by
    /// leader cold-start, reconciliation, `add_agent`, `spawn_agent`, and lazy
    /// wakeup) after the agent process warms up, so it gets its own drain loop.
    pub(crate) fn register_event_loop(
        &self,
        session: &Arc<TeamSession>,
        slot_id: &str,
    ) -> Result<bool, EventLoopRegistrationError> {
        let registry = session.event_loops();

        let ctx = AgentLoopContext {
            team_id: session.team_id().to_owned(),
            slot_id: slot_id.to_owned(),
            user_id: session.user_id().to_owned(),
            session: session.clone(),
            scheduler: session.scheduler().clone(),
            mailbox: session.mailbox().clone(),
            turn_port: self.turn_port.clone(),
            registry: registry.clone(),
        };
        match registry.spawn(slot_id, ctx) {
            Ok(()) => {
                info!(
                    team_id = session.team_id(),
                    slot_id,
                    generation = session.generation(),
                    "agent event loop registered"
                );
                Ok(true)
            }
            Err(EventLoopRegistrationError::Duplicate) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub async fn get_session_user_id(&self, team_id: &str) -> Option<String> {
        self.sessions.get(team_id).map(|e| e.session.user_id().to_owned())
    }

    pub(crate) fn capture_published_session(&self, expected: &TeamSession) -> Option<Arc<TeamSession>> {
        self.sessions
            .get(expected.team_id())
            .and_then(|entry| std::ptr::eq(entry.session.as_ref(), expected).then(|| Arc::clone(&entry.session)))
    }

    /// Run a synchronous side effect only while `expected` is still the
    /// published session. Keeping the map guard alive through `action`
    /// serializes the effect with session removal/replacement.
    pub(crate) fn with_published_session<R>(
        &self,
        expected: &TeamSession,
        action: impl FnOnce(&TeamSession) -> R,
    ) -> Option<R> {
        let entry = self.sessions.get(expected.team_id())?;
        std::ptr::eq(entry.session.as_ref(), expected).then(|| action(&entry.session))
    }

    pub(crate) fn publish_member_runtime_ready_if_current(&self, expected: &TeamSession, agent: &TeamAgent) -> bool {
        self.with_published_session(expected, |_| {
            self.broadcast_agent_runtime_status(
                expected.user_id(),
                expected.team_id(),
                agent,
                TeamAgentRuntimeStatus::Ready,
                None,
            );
        })
        .is_some()
    }

    pub(crate) fn publish_member_runtime_starting_if_current(&self, expected: &TeamSession) -> bool {
        self.with_published_session(expected, |_| {
            self.broadcast_session_status(
                expected.user_id(),
                expected.team_id(),
                TeamSessionStatus::Starting,
                Some(TeamSessionPhase::AttachingAgents),
                |_| {},
            );
        })
        .is_some()
    }

    pub(crate) fn publish_member_runtime_failed_if_current(&self, expected: &TeamSession, reason: &str) -> bool {
        self.with_published_session(expected, |_| {
            self.broadcast_session_status(
                expected.user_id(),
                expected.team_id(),
                TeamSessionStatus::Failed,
                Some(TeamSessionPhase::AttachingAgents),
                |payload| payload.error = Some(reason.to_owned()),
            );
        })
        .is_some()
    }

    pub(crate) async fn refresh_member_runtime_status(&self, expected: &TeamSession) {
        let membership_lock = self
            .add_agent_locks
            .entry(expected.team_id().to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
        let _membership_guard = membership_lock.lock().await;
        let Ok(Some(row)) = self.repo.get_team(expected.user_id(), expected.team_id()).await else {
            return;
        };
        let Ok(team) = Team::from_row(&row) else {
            return;
        };

        // Session-level status is leader-scoped: "Ready = leader ready = team
        // usable" (spec 5.2). It drives the full-screen warmup overlay, which
        // must reflect the leader only (spec 5.4/5.5). Teammate runtimes
        // (dormant/pending/ready/failed) are surfaced per-member via
        // `agentRuntimeStatusChanged` and must NOT flip the session status, or
        // the overlay would resurface on lazy wakeup / add-member and a teammate
        // failure would raise the full-screen failure card.
        let Some(leader) = team.agents.iter().find(|agent| agent.role == TeammateRole::Lead) else {
            // No lead in the roster is a malformed team; bootstrap already
            // reports it. Nothing to publish here.
            return;
        };

        match expected.member_runtimes().snapshot(&leader.slot_id) {
            MemberRuntimeSnapshot::Ready => {
                let _ = self.with_published_session(expected, |_| {
                    self.broadcast_session_status(
                        expected.user_id(),
                        expected.team_id(),
                        TeamSessionStatus::Ready,
                        None,
                        |payload| {
                            payload.server_count = Some(team.agents.len());
                        },
                    );
                });
            }
            MemberRuntimeSnapshot::Failed { failure, .. } => {
                self.publish_member_runtime_failed_if_current(expected, &failure.public_reason);
            }
            // An in-flight leader attach/remove (cold start, repair, retry) is
            // the only case that legitimately raises the overlay again. The lead
            // cannot be removed, so `Removing` is defensive.
            MemberRuntimeSnapshot::Attaching { .. } | MemberRuntimeSnapshot::Removing { .. } => {
                self.publish_member_runtime_starting_if_current(expected);
            }
            // The leader is attached at bootstrap and never dormant in steady
            // state; treat a stray Absent defensively as in-flight rather than
            // prematurely declaring Ready.
            MemberRuntimeSnapshot::Absent => {
                self.publish_member_runtime_starting_if_current(expected);
            }
            MemberRuntimeSnapshot::SessionStopped => {}
        }
    }

    pub async fn get_run_state(&self, user_id: &str, team_id: &str) -> Result<TeamRunStateResponse, TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        let session = self.sessions.get(team_id).map(|entry| Arc::clone(&entry.session));
        let Some(session) = session else {
            return Ok(TeamRunStateResponse {
                session_generation: None,
                active_run: None,
                slot_work: Vec::new(),
            });
        };
        let snapshot = session.work_coordinator().snapshot();
        let active_run = session.team_run_manager().current_payload(&snapshot).filter(|run| {
            matches!(
                run.status,
                aionui_api_types::TeamRunStatus::Accepted
                    | aionui_api_types::TeamRunStatus::Running
                    | aionui_api_types::TeamRunStatus::Cancelling
            )
        });
        let slot_work = snapshot.slots.iter().map(TeamRunManager::slot_payload).collect();
        Ok(TeamRunStateResponse {
            session_generation: Some(snapshot.session_generation),
            active_run,
            slot_work,
        })
    }

    pub fn get_session_scheduler(&self, team_id: &str) -> Option<Arc<crate::scheduler::TeammateManager>> {
        self.sessions.get(team_id).map(|e| e.session.scheduler().clone())
    }

    pub async fn resolve_team_tool_context(
        &self,
        user_id: &str,
        conversation_id: &str,
        seat: Option<aionui_ai_agent::team_seat::TeamSeatIdentity>,
    ) -> Result<ResolvedTeamToolContext, TeamToolErrorPayload> {
        let Some(binding_lookup) = self
            .conversation_port
            .lookup_team_binding_by_conversation(conversation_id)
            .await
            .map_err(|error| error_payload(TeamToolErrorCode::RuntimeContextMissing, error.to_string()))?
        else {
            return Err(error_payload(
                TeamToolErrorCode::ConversationNotFound,
                "conversation not found",
            ));
        };

        if binding_lookup.user_id != user_id {
            return Err(error_payload(
                TeamToolErrorCode::PermissionDenied,
                "conversation does not belong to user",
            ));
        }

        let Some(team_id) = binding_lookup.team_id.clone() else {
            return Ok(ResolvedTeamToolContext {
                response: TeamToolContextResponse {
                    in_team: false,
                    conversation_id: conversation_id.to_owned(),
                    team_id: None,
                    team_name: None,
                    slot_id: None,
                    role: None,
                    agent_name: None,
                    transport: None,
                    allowed_tools: Vec::new(),
                },
                context: None,
            });
        };

        let team_row = self
            .repo
            .get_team(user_id, &team_id)
            .await
            .map_err(|error| error_payload(TeamToolErrorCode::RuntimeContextMissing, error.to_string()))?
            .ok_or_else(|| error_payload(TeamToolErrorCode::TeamNotFound, "team not found"))?;

        let binding = TeamSessionBinding {
            team_id: team_id.clone(),
            slot_id: binding_lookup.slot_id,
            role: binding_lookup.role,
            runtime_seed: Default::default(),
            mcp: None,
        };
        let agents: Vec<crate::types::TeamAgent> = serde_json::from_str(&team_row.agents)
            .map_err(|error| error_payload(TeamToolErrorCode::RuntimeContextMissing, error.to_string()))?;
        let agent = agent_for_conversation(&agents, conversation_id, &binding)?;
        let invalid_seat = || error_payload(TeamToolErrorCode::RuntimeAuthFailed, "invalid or revoked team seat");
        let seat = seat
            .filter(|seat| seat.team_id == team_id && seat.slot_id == agent.slot_id)
            .ok_or_else(invalid_seat)?;
        let session = self.published_session(&team_id).map_err(|_| invalid_seat())?;
        let context = crate::tool_executor::TeamToolContext {
            seat,
            caller_role: agent.role,
            seats: session.seats().clone(),
            transport: TeamToolTransport::CliAssumed,
        };
        let tool_role = context
            .current_role(session.scheduler())
            .await
            .ok_or_else(invalid_seat)?;
        let allowed_tools = aionui_api_types::team_tool_descriptors_for_role(tool_role)
            .into_iter()
            .map(|descriptor| descriptor.name)
            .collect::<Vec<_>>();
        Ok(ResolvedTeamToolContext {
            response: TeamToolContextResponse {
                in_team: true,
                conversation_id: conversation_id.to_owned(),
                team_id: Some(team_id),
                team_name: Some(team_row.name),
                slot_id: Some(agent.slot_id.clone()),
                role: Some(tool_role),
                agent_name: Some(agent.name.clone()),
                transport: Some(TeamToolTransport::CliAssumed),
                allowed_tools,
            },
            context: Some(context),
        })
    }

    pub(crate) async fn verify_tool_caller(
        &self,
        caller: Option<&crate::tool_executor::TeamToolContext>,
        tool: &str,
    ) -> Result<(), TeamError> {
        if let Some(caller) = caller {
            let session = self
                .published_session(&caller.seat.team_id)
                .map_err(|_| TeamError::SeatCredentialRevoked)?;
            session.verify_tool_caller(Some(caller), tool).await?;
        }
        Ok(())
    }

    pub(crate) fn is_current_tool_session(&self, context: &crate::tool_executor::TeamToolContext) -> bool {
        self.sessions
            .get(&context.seat.team_id)
            .is_some_and(|entry| Arc::ptr_eq(entry.session.seats(), &context.seats))
    }

    pub async fn execute_team_tool(
        &self,
        context: &crate::tool_executor::TeamToolContext,
        call: TeamToolCall,
    ) -> Result<serde_json::Value, TeamToolErrorPayload> {
        let session = self
            .published_session(&context.seat.team_id)
            .map_err(|_| error_payload(TeamToolErrorCode::RuntimeAuthFailed, "team seat credential revoked"))?;
        execute_with_scheduler(session.scheduler(), &self.self_ref, context, call).await
    }

    #[cfg(test)]
    fn session_has_slow_monitor(&self, team_id: &str) -> bool {
        self.sessions
            .get(team_id)
            .map(|entry| !entry.slow_monitor_handle.is_finished())
            .unwrap_or(false)
    }

    #[cfg(test)]
    fn session_count_for_test(&self) -> usize {
        self.sessions.len()
    }

    /// Stop the team's coordination session (`DELETE /api/teams/{id}/session`)
    /// without killing underlying member `SessionAgentTask` processes (`🟡 #3`).
    ///
    /// Retention & reap contract: `stop_session` removes the `TeamSession` from
    /// `self.sessions` (shutting down the team MCP server, drain loops, and
    /// `SlotWorkCoordinator`) while leaving individual member conversations warm
    /// for quick resume or direct inspection. Once removed from `self.sessions`,
    /// `cleanup_idle_team_runtime_tasks` no longer claims those conversations, so
    /// `aionui_ai_agent::idle_scanner` automatically reaps any idle member
    /// processes on the standard solo idle timeout (`DEFAULT_SOLO_IDLE_TIMEOUT_SECS`)
    /// via `kill_if_still_idle`. Callers requiring immediate process termination
    /// (`remove_team`, `stop_team_processes` on archive, `remove_agent`, or
    /// server shutdown `task_manager.clear()`) explicitly invoke `kill_and_wait`.
    pub async fn stop_session(&self, user_id: &str, team_id: &str) -> Result<(), TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        self.stop_session_unchecked(team_id).await
    }

    /// Revoke immediately for the session-revoked hook, then let it await pending writes.
    pub fn stop_sessions_for_user(
        &self,
        user_id: &str,
    ) -> impl std::future::Future<Output = usize> + Send + 'static + use<> {
        let team_ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|entry| entry.session.user_id() == user_id)
            .map(|entry| entry.key().clone())
            .collect();
        let stops: Vec<_> = team_ids.iter().filter_map(|id| self.begin_session_stop(id)).collect();
        async move {
            futures_util::future::join_all(stops)
                .await
                .into_iter()
                .filter(Result::is_ok)
                .count()
        }
    }

    async fn stop_session_unchecked(&self, team_id: &str) -> Result<(), TeamError> {
        if let Some(stop) = self.begin_session_stop(team_id) {
            stop.await.map_err(|error| {
                warn!(team_id, %error, "could not finish stopping team session");
                TeamError::InvalidRequest("Team session stop did not complete".into())
            })?;
        }
        Ok(())
    }

    fn begin_session_stop(&self, team_id: &str) -> Option<tokio::task::JoinHandle<()>> {
        let entry = self.sessions.get(team_id)?;
        entry.slow_monitor_handle.abort();
        let session = Arc::clone(&entry.session);
        session.stop();
        let sessions = self.sessions.clone();
        // Keep the stopped generation available to concurrent stops. Finish
        // draining even if the request that initiated the stop disconnects.
        Some(tokio::spawn(async move {
            session.seats().fence_all().await;
            sessions.remove_if(session.team_id(), |_, entry| Arc::ptr_eq(&entry.session, &session));
        }))
    }

    pub async fn cleanup_idle_team_runtime_tasks(
        &self,
        idle_conversation_ids: Vec<String>,
        active_leases: &ActiveLeaseRegistry,
        idle_threshold_ms: TimestampMs,
    ) -> Vec<String> {
        if idle_conversation_ids.is_empty() {
            return Vec::new();
        }

        let leased_threshold_ms = idle_threshold_ms.max(self.task_manager.max_leased_idle_ms());
        let idle_conversation_set: HashSet<String> = idle_conversation_ids.iter().cloned().collect();
        let now = now_ms();
        let mut handled_conversations = HashSet::new();
        let mut candidate_teams = Vec::new();

        for entry in self.sessions.iter() {
            let team_id = entry.key().clone();
            let session = Arc::clone(&entry.session);
            let candidate_generation = session.generation().to_owned();
            let agents = session.scheduler().list_agents().await;
            let matched_idle_count = agents
                .iter()
                .filter(|agent| idle_conversation_set.contains(&agent.conversation_id))
                .count();
            if matched_idle_count == 0 {
                continue;
            }

            for agent in &agents {
                handled_conversations.insert(agent.conversation_id.clone());
            }

            if session.team_run_manager().current_active_run_id().is_some() {
                debug!(
                    team_id,
                    matched_idle_count, "team idle cleanup skipped because team run is active"
                );
                continue;
            }

            let has_active_lease = agents
                .iter()
                .any(|agent| active_leases.active_until(&agent.conversation_id).is_some());
            let effective_threshold_ms = if has_active_lease {
                leased_threshold_ms
            } else {
                idle_threshold_ms
            };
            if !self.all_team_members_idle_collectable(&session, &agents, now, effective_threshold_ms) {
                debug!(
                    team_id,
                    matched_idle_count,
                    has_active_lease,
                    effective_threshold_ms,
                    "team idle cleanup skipped because at least one member is ineligible"
                );
                continue;
            }

            candidate_teams.push((team_id, candidate_generation, matched_idle_count));
        }

        for (team_id, candidate_generation, matched_idle_count) in candidate_teams {
            // Acquire the same per-team `(membership_lock, ensure_lock)` hierarchy
            // used by `ensure_session_inner` so stopping generation G1 + killing G1's
            // member runtimes cannot interleave with a concurrent cold-start of G2.
            let membership_lock = self
                .add_agent_locks
                .entry(team_id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone();
            let _membership_guard = membership_lock.lock().await;
            let ensure_lock = self
                .ensure_session_locks
                .entry(team_id.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone();
            let _ensure_guard = ensure_lock.lock().await;

            let Some(session) = self.sessions.get(&team_id).map(|e| Arc::clone(&e.session)) else {
                continue;
            };
            if session.generation() != candidate_generation {
                debug!(
                    team_id,
                    candidate_generation,
                    current_generation = session.generation(),
                    "team idle cleanup aborted because session generation advanced"
                );
                continue;
            }

            let agents = session.scheduler().list_agents().await;
            for agent in &agents {
                handled_conversations.insert(agent.conversation_id.clone());
            }

            // Closed-loop R6 / M-R4 / `B11` / `R09`: hold `active_leases.lock_for_idle_recheck()`
            // outside the `SlotWorkCoordinator` mutex (strict acyclic order:
            // `membership_lock -> ensure_lock -> active_leases.admission_lock ->
            //  work_coordinator -> task_manager.entries -> idle_gate`, zero `.await`)
            // and atomically re-verify + commit ALL member claim tokens under sorted
            // leaf `idle_gate` locks right before `state.stopped = true` seals the
            // generation so neither `renew_active_lease`, direct `send_message`, nor
            // late event-pump background task registration can slip past!
            let stop_result = {
                let _lease_guard = active_leases.lock_for_idle_recheck();
                session.try_stop_if_idle_with(&candidate_generation, || {
                    let recheck_now = now_ms();
                    if session.team_run_manager().current_active_run_id().is_some() {
                        return false;
                    }
                    let has_active_lease = agents
                        .iter()
                        .any(|agent| active_leases.active_until(&agent.conversation_id).is_some());
                    let effective_threshold_ms = if has_active_lease {
                        leased_threshold_ms
                    } else {
                        idle_threshold_ms
                    };
                    let mut claimed_tasks = Vec::with_capacity(agents.len());
                    let mut claims = Vec::with_capacity(agents.len());
                    for agent in &agents {
                        if matches!(
                            session.member_runtimes().snapshot(&agent.slot_id),
                            MemberRuntimeSnapshot::Attaching { .. } | MemberRuntimeSnapshot::Removing { .. }
                        ) {
                            return false;
                        }
                        if let Some(task) = self.task_manager.get_task(&agent.conversation_id) {
                            let Some(claim) = task.try_claim_idle_stop(|| {
                                is_idle_collectable_team_member(&task, recheck_now, effective_threshold_ms)
                            }) else {
                                return false;
                            };
                            claimed_tasks.push((agent.slot_id.clone(), task));
                            claims.push(claim);
                        }
                    }
                    let commit_now = now_ms();
                    aionui_ai_agent::IdleStopClaimGuard::commit_all_if_valid(&mut claims, |idx| {
                        let (ref slot_id, ref task) = claimed_tasks[idx];
                        !matches!(
                            session.member_runtimes().snapshot(slot_id),
                            MemberRuntimeSnapshot::Attaching { .. } | MemberRuntimeSnapshot::Removing { .. }
                        ) && is_idle_collectable_team_member(task, commit_now, effective_threshold_ms)
                    })
                })
            };
            if let Err(busy_reason) = stop_result {
                info!(
                    team_id,
                    generation = %candidate_generation,
                    ?busy_reason,
                    "team idle cleanup aborted by atomic coordinator + member runtime recheck"
                );
                continue;
            }

            // The lease guard is out of scope. Invalidation acquires the admission lock again.
            for agent in &agents {
                active_leases.invalidate(&agent.conversation_id);
            }

            info!(
                team_id,
                generation = %candidate_generation,
                matched_idle_count,
                member_count = agents.len(),
                "team idle cleanup stopping idle team session"
            );
            let user_id = session.user_id().to_owned();
            if let Some((_, removed_entry)) = self.sessions.remove(&team_id) {
                removed_entry.slow_monitor_handle.abort();
            }
            info!(team_id, reason = "idle_cleanup", "broadcasting team session stopped");
            self.broadcast_session_status(&user_id, &team_id, TeamSessionStatus::Stopped, None, |_| {});

            for agent in agents {
                if let Err(err) = self
                    .task_manager
                    .kill_and_wait_checked(&agent.conversation_id, Some(AgentKillReason::IdleTimeout))
                    .await
                {
                    // `R05`: never silently swallow an unconfirmed member process exit!
                    // `WorkerTaskManagerImpl` retains the slot in `TeardownUnconfirmed` (blocking
                    // any `G2` spawn), and removing this conversation from `handled_conversations`
                    // hands it back to `idle_scanner` so teardown retry runs immediately and on
                    // subsequent scan ticks while releasing team locks for diagnostics/error reporting.
                    warn!(
                        team_id,
                        slot_id = %agent.slot_id,
                        conversation_id = %agent.conversation_id,
                        error = %err,
                        "team idle cleanup could not confirm member process exit; handing unconfirmed slot to idle scanner for retry"
                    );
                    handled_conversations.remove(&agent.conversation_id);
                }
            }
        }

        idle_conversation_ids
            .into_iter()
            .filter(|conversation_id| !handled_conversations.contains(conversation_id))
            .collect()
    }

    fn all_team_members_idle_collectable(
        &self,
        session: &TeamSession,
        agents: &[TeamAgent],
        now: TimestampMs,
        idle_threshold_ms: TimestampMs,
    ) -> bool {
        agents.iter().all(|agent| {
            if matches!(
                session.member_runtimes().snapshot(&agent.slot_id),
                MemberRuntimeSnapshot::Attaching { .. } | MemberRuntimeSnapshot::Removing { .. }
            ) {
                return false;
            }
            self.task_manager
                .get_task(&agent.conversation_id)
                .map(|task| is_idle_collectable_team_member(&task, now, idle_threshold_ms))
                .unwrap_or(true)
        })
    }

    pub async fn send_message(
        &self,
        user_id: &str,
        team_id: &str,
        content: &str,
        files: Option<Vec<ChatFileRef>>,
    ) -> Result<TeamRunAckResponse, TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        let (content, files) = self.resolve_message_attachments(user_id, content, files).await?;
        self.check_idle_leader(user_id, team_id, None, now_ms()).await;
        let mut already_projected = false;
        for attempt in 0..2 {
            self.ensure_session_inner(team_id, Some(user_id)).await?;
            let session = match self.published_session(team_id) {
                Ok(session) => session,
                Err(err) if attempt == 0 && is_session_stopped_before_enqueue(&err) => continue,
                Err(err) => return Err(err),
            };
            match session
                .send_message_with_projection_guard(&content, files.clone(), &mut already_projected)
                .await
            {
                Ok(ack) => return Ok(ack),
                Err(err) if attempt == 0 && is_session_stopped_before_enqueue(&err) => continue,
                Err(err) => return Err(err),
            }
        }
        unreachable!("loop returns on first or second attempt")
    }

    pub async fn send_message_to_agent(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        content: &str,
        files: Option<Vec<ChatFileRef>>,
    ) -> Result<TeamRunAckResponse, TeamError> {
        let team = self.load_owned_team(user_id, team_id).await?;
        let (content, files) = self.resolve_message_attachments(user_id, content, files).await?;
        if let Some(lead) = team
            .agents
            .iter()
            .find(|a| a.slot_id == slot_id && a.role == TeammateRole::Lead)
        {
            self.check_idle_leader(user_id, team_id, Some(&lead.conversation_id), now_ms())
                .await;
        }
        let mut already_projected = false;
        for attempt in 0..2 {
            self.ensure_session_inner(team_id, Some(user_id)).await?;
            let session = match self.published_session(team_id) {
                Ok(session) => session,
                Err(err) if attempt == 0 && is_session_stopped_before_enqueue(&err) => continue,
                Err(err) => return Err(err),
            };
            match session
                .send_message_to_agent_with_projection_guard(slot_id, &content, files.clone(), &mut already_projected)
                .await
            {
                Ok(ack) => return Ok(ack),
                Err(err) if attempt == 0 && is_session_stopped_before_enqueue(&err) => continue,
                Err(err) => return Err(err),
            }
        }
        unreachable!("loop returns on first or second attempt")
    }

    pub async fn interrupt_agent(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        request: InterruptTeamAgentRequest,
    ) -> Result<TeamInterruptAgentResponse, TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        self.ensure_session_inner(team_id, Some(user_id)).await?;
        let (message, files) = self
            .resolve_message_attachments(user_id, &request.message, request.files)
            .await?;
        self.published_session(team_id)?
            .interrupt_agent_from_user(slot_id, &message, files, request.reason, request.queued_policy)
            .await
    }

    pub(crate) fn published_session(&self, team_id: &str) -> Result<Arc<TeamSession>, TeamError> {
        self.sessions
            .get(team_id)
            .map(|entry| Arc::clone(&entry.session))
            .ok_or_else(|| TeamError::SessionNotFound(team_id.to_owned()))
    }

    pub(crate) async fn peek_agent_messages(
        &self,
        team_id: &str,
        slot_id: &str,
    ) -> Result<crate::session::AgentInboxPeek, TeamError> {
        self.published_session(team_id)?.peek_agent_messages(slot_id).await
    }

    pub(crate) async fn observe_agent_messages(
        &self,
        team_id: &str,
        slot_id: &str,
        expected_batch_id: &str,
        message_ids: &[String],
        caller: &crate::tool_executor::TeamToolContext,
    ) -> Result<ObserveMessagesResult, TeamError> {
        let session = self.published_session(team_id)?;
        session.verify_tool_caller(Some(caller), "team_read_messages").await?;
        session
            .observe_agent_messages(slot_id, expected_batch_id, message_ids)
            .await
    }

    /// Resolve a send's attachments to absolute paths and re-inline them into
    /// the content (`[[AION_FILES]]` form) at the team send boundary. Atomic;
    /// empty/absent `files` is a no-op needing no project service.
    async fn resolve_message_attachments(
        &self,
        user_id: &str,
        content: &str,
        files: Option<Vec<ChatFileRef>>,
    ) -> Result<(String, Option<Vec<String>>), TeamError> {
        let files = match files {
            Some(files) if !files.is_empty() => files,
            _ => return Ok((content.to_owned(), None)),
        };
        let project = self
            .project_service
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| {
                TeamError::InvalidRequest("project service unavailable; cannot resolve file attachments".into())
            })?;
        let upload_root = std::env::temp_dir().join("aionui");
        let resolved = project
            .resolve_chat_message(user_id, content, &files, &upload_root)
            .await
            .map_err(|err| TeamError::InvalidRequest(err.to_string()))?;
        Ok((resolved.content, Some(resolved.files)))
    }

    /// Directed retry/wakeup for a single member runtime (dormant or failed),
    /// reusing the one attach path. Backs the send-box "retry start" entry.
    /// `reserve_attach(slot, true)` retries a `Failed` member; a dormant
    /// (`Absent`) member is attached fresh. Non-blocking: the attach runs in
    /// the background and any preserved unread mailbox rows are re-drained by
    /// the member's event loop via `reconcile_mailbox`.
    pub async fn attach_agent_runtime(&self, user_id: &str, team_id: &str, slot_id: &str) -> Result<(), TeamError> {
        self.attach_agent_runtime_with_context_recovery(user_id, team_id, slot_id, Ok(()))
            .await
    }

    pub(crate) async fn attach_agent_runtime_with_context_recovery(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        recovery: Result<(), aionui_auth::ContextOwnerRequired>,
    ) -> Result<(), TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        self.ensure_session_inner(team_id, Some(user_id)).await?;
        let session = {
            let entry = self
                .sessions
                .get(team_id)
                .ok_or_else(|| TeamError::SessionNotFound(team_id.into()))?;
            Arc::clone(&entry.session)
        };
        let agent = session.scheduler().get_agent(slot_id).await?;
        if session.work_coordinator().context_reset_gate(slot_id).is_some() {
            if self.resume_failed_context_reset(&session, &agent, recovery).await? {
                return Ok(());
            }
            return Err(TeamError::MemberBusy {
                team_id: team_id.to_owned(),
                slot_id: slot_id.to_owned(),
                conversation_id: agent.conversation_id,
            });
        }
        let service = self
            .self_ref
            .upgrade()
            .ok_or_else(|| TeamError::InvalidRequest("team service is shutting down".to_owned()))?;
        let reservation = session.member_runtimes().reserve_attach(slot_id, true);
        if matches!(reservation, ReserveAttach::AlreadyReady) {
            let current = session.seats().mcp_enabled(slot_id, &agent.conversation_id);
            let selected = self.provisioner().team_tool_transport(user_id, &agent).await?;
            if current.is_some_and(|native| native != (selected == TeamToolTransport::Mcp)) {
                return self.restart_agent_runtime(user_id, team_id, slot_id).await;
            }
        }
        self.broadcast_agent_runtime_status(user_id, team_id, &agent, TeamAgentRuntimeStatus::Pending, None);
        spawn_attach_agent_process_bg(
            service,
            Arc::clone(&session),
            user_id.to_owned(),
            agent,
            self.task_manager.clone(),
            reservation,
            // Directed user retry: failures surface inline, do not wake the leader.
            false,
        );
        Ok(())
    }

    /// Force-rebuild one team member runtime while preserving its conversation
    /// and resume anchor. This waits for the shared attach path to reach a
    /// terminal outcome so callers only receive success once the runtime is
    /// ready.
    pub async fn restart_agent_runtime(&self, user_id: &str, team_id: &str, slot_id: &str) -> Result<(), TeamError> {
        self.restart_agent_runtime_inner(user_id, team_id, slot_id, RuntimeRestart::UserRequest)
            .await
    }

    pub(crate) async fn restart_agent_runtime_for_mcp_refresh(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
    ) -> Result<(), TeamError> {
        self.restart_agent_runtime_inner(user_id, team_id, slot_id, RuntimeRestart::DeferredMcpRefresh)
            .await
    }

    async fn restart_agent_runtime_inner(
        &self,
        user_id: &str,
        team_id: &str,
        slot_id: &str,
        restart: RuntimeRestart,
    ) -> Result<(), TeamError> {
        let allow_queued = !matches!(restart, RuntimeRestart::UserRequest);
        let team = self.load_owned_team(user_id, team_id).await?;
        let requested_agent = team
            .agents
            .iter()
            .find(|agent| agent.slot_id == slot_id)
            .ok_or_else(|| TeamError::AgentNotFound(slot_id.to_owned()))?;
        if allow_queued {
            self.ensure_session_inner(team_id, Some(user_id)).await?;
        }
        let session = {
            let entry = self.sessions.get(team_id).ok_or_else(|| TeamError::RuntimeNotReady {
                conversation_id: requested_agent.conversation_id.clone(),
            })?;
            Arc::clone(&entry.session)
        };
        let agent = session.scheduler().get_agent(slot_id).await?;
        let service = self
            .self_ref
            .upgrade()
            .ok_or_else(|| TeamError::InvalidRequest("team service is shutting down".to_owned()))?;
        let busy_error = || TeamError::MemberBusy {
            team_id: team_id.to_owned(),
            slot_id: slot_id.to_owned(),
            conversation_id: agent.conversation_id.clone(),
        };
        if !allow_queued {
            match session.member_runtimes().snapshot(slot_id) {
                MemberRuntimeSnapshot::Ready => {}
                MemberRuntimeSnapshot::Attaching { .. } => {
                    return Err(TeamError::MemberRuntimeStarting {
                        team_id: team_id.to_owned(),
                        slot_id: slot_id.to_owned(),
                        conversation_id: agent.conversation_id.clone(),
                    });
                }
                MemberRuntimeSnapshot::Removing { .. } => {
                    return Err(TeamError::InvalidRequest(format!(
                        "team member runtime is being removed: {slot_id}"
                    )));
                }
                MemberRuntimeSnapshot::Absent
                | MemberRuntimeSnapshot::Failed { .. }
                | MemberRuntimeSnapshot::SessionStopped => {
                    return Err(TeamError::RuntimeNotReady {
                        conversation_id: agent.conversation_id.clone(),
                    });
                }
            }
        }
        let restart_gate = if allow_queued {
            session.work_coordinator().begin_mcp_runtime_restart(slot_id)
        } else {
            session.work_coordinator().begin_runtime_restart(slot_id)
        }
        .map_err(|rejection| match rejection {
            RuntimeRestartRejection::Busy => busy_error(),
            RuntimeRestartRejection::Removing => {
                TeamError::InvalidRequest(format!("team member runtime is being removed: {slot_id}"))
            }
            RuntimeRestartRejection::SessionStopped => TeamError::SessionNotFound(team_id.to_owned()),
        })?;

        let lease = match session.member_runtimes().reserve_restart(slot_id) {
            ReserveAttach::Start(lease) => lease,
            ReserveAttach::Join(_) | ReserveAttach::AlreadyReady => {
                session.work_coordinator().abort_runtime_restart(slot_id, &restart_gate);
                return Err(busy_error());
            }
            ReserveAttach::Removing(_) => {
                session.work_coordinator().abort_runtime_restart(slot_id, &restart_gate);
                return Err(TeamError::InvalidRequest(format!(
                    "team member runtime is being removed: {slot_id}"
                )));
            }
            ReserveAttach::SessionStopped => {
                session.work_coordinator().abort_runtime_restart(slot_id, &restart_gate);
                return Err(TeamError::SessionNotFound(team_id.to_owned()));
            }
        };

        self.broadcast_agent_runtime_status(user_id, team_id, &agent, TeamAgentRuntimeStatus::Pending, None);
        info!(
            team_id,
            slot_id,
            conversation_id = agent.conversation_id,
            "team member runtime restart requested"
        );
        let task_manager = self.task_manager.clone();
        let user_id = user_id.to_owned();
        let attach_agent = agent.clone();
        let outcome = tokio::spawn(async move {
            let outcome = attach_member_runtime(
                service,
                Arc::clone(&session),
                user_id,
                attach_agent.clone(),
                task_manager,
                lease,
                false,
            )
            .await;
            session
                .work_coordinator()
                .finish_runtime_restart(&attach_agent.slot_id, &restart_gate);
            // Deferred refreshes resume dispatch only after their claim is released.
            if !matches!(restart, RuntimeRestart::DeferredMcpRefresh) {
                session.event_loops().notify(&attach_agent.slot_id);
            }
            outcome
        })
        .await
        .map_err(|_| TeamError::MemberRuntimeFailed {
            team_id: team_id.to_owned(),
            slot_id: slot_id.to_owned(),
            conversation_id: agent.conversation_id.clone(),
            public_reason: "Could not restart the team member runtime".into(),
        })?;
        match outcome {
            AttachOutcome::Ready => Ok(()),
            AttachOutcome::Failed(failure) => Err(TeamError::MemberRuntimeFailed {
                team_id: team_id.to_owned(),
                slot_id: slot_id.to_owned(),
                conversation_id: agent.conversation_id,
                public_reason: failure.public_reason,
            }),
            AttachOutcome::Removed => Err(TeamError::AgentNotFound(slot_id.to_owned())),
            AttachOutcome::SessionStopped => Err(TeamError::SessionNotFound(team_id.to_owned())),
        }
    }

    pub async fn cancel_run(
        &self,
        user_id: &str,
        team_id: &str,
        team_run_id: &str,
        target_slot_id: Option<String>,
        reason: Option<String>,
    ) -> Result<(), TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        self.ensure_session_inner(team_id, Some(user_id)).await?;
        let session = {
            let entry = self
                .sessions
                .get(team_id)
                .ok_or_else(|| TeamError::SessionNotFound(team_id.into()))?;
            Arc::clone(&entry.session)
        };
        session.cancel_run(team_run_id, target_slot_id, reason).await
    }

    pub async fn cancel_child_turn(
        &self,
        user_id: &str,
        team_id: &str,
        team_run_id: &str,
        slot_id: &str,
        reason: Option<String>,
    ) -> Result<(), TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        self.ensure_session_inner(team_id, Some(user_id)).await?;
        let session = {
            let entry = self
                .sessions
                .get(team_id)
                .ok_or_else(|| TeamError::SessionNotFound(team_id.into()))?;
            Arc::clone(&entry.session)
        };
        session.cancel_child_turn(team_run_id, slot_id, reason).await
    }

    pub async fn pause_slot_work(
        &self,
        user_id: &str,
        team_id: &str,
        team_run_id: &str,
        slot_id: &str,
        reason: Option<String>,
    ) -> Result<(), TeamError> {
        self.load_owned_team(user_id, team_id).await?;
        self.ensure_session_inner(team_id, Some(user_id)).await?;
        let session = {
            let entry = self
                .sessions
                .get(team_id)
                .ok_or_else(|| TeamError::SessionNotFound(team_id.into()))?;
            Arc::clone(&entry.session)
        };
        session.pause_slot_work(team_run_id, slot_id, reason).await
    }

    pub async fn set_session_mode(&self, user_id: &str, team_id: &str, mode: &str) -> Result<(), TeamError> {
        let team = self.load_owned_team(user_id, team_id).await?;
        if let Some(starting_member) = team
            .agents
            .iter()
            .find(|agent| self.member_runtime_is_starting(team_id, &agent.slot_id))
        {
            return Err(Self::member_runtime_starting_error(team_id, starting_member));
        }
        let provisioner = self.provisioner();
        let mut prepared = Vec::with_capacity(team.agents.len());
        for agent in &team.agents {
            let instance = self.task_manager.get_task(&agent.conversation_id);
            let ticket = match &instance {
                Some(instance) => instance
                    .configuration_anchor_ticket()
                    .await
                    .map_err(|_| TeamError::ContextResetRejected(ContextResetDiagnostic::AnchorCasConflict))?,
                None => None,
            };
            prepared.push((agent, instance, ticket));
        }

        for (agent, instance, ticket) in &prepared {
            if let Some(instance) = instance
                && let Err(error) = set_active_agent_session_mode(instance, mode).await
            {
                if matches!(error, AgentError::AnchorCasConflict) {
                    return Err(TeamError::ContextResetRejected(
                        ContextResetDiagnostic::AnchorCasConflict,
                    ));
                }
                warn!(
                    team_id,
                    slot_id = %agent.slot_id,
                    conversation_id = %agent.conversation_id,
                    error = %error,
                    "failed to set session mode on agent"
                );
                continue;
            }
            if let Err(err) = provisioner.update_session_mode_seed(agent, mode, ticket.as_ref()).await {
                if matches!(
                    err,
                    TeamError::ContextResetRejected(ContextResetDiagnostic::AnchorCasConflict)
                ) {
                    return Err(err);
                }
                warn!(
                    team_id,
                    slot_id = %agent.slot_id,
                    conversation_id = %agent.conversation_id,
                    error = %err,
                    "failed to persist team session mode seed"
                );
            }
        }

        self.repo
            .update_team(
                user_id,
                team_id,
                &UpdateTeamParams {
                    session_mode: Some(mode.to_owned()),
                    ..Default::default()
                },
            )
            .await?;

        Ok(())
    }

    pub async fn send_agent_message_from_agent(
        &self,
        team_id: &str,
        from_slot_id: &str,
        to_slot_id: &str,
        content: &str,
        files: Option<Vec<String>>,
    ) -> Result<AgentMessageQueueResult, TeamError> {
        let session = {
            let entry = self
                .sessions
                .get(team_id)
                .ok_or_else(|| TeamError::SessionNotFound(team_id.into()))?;
            Arc::clone(&entry.session)
        };
        session
            .send_agent_message_from_agent(from_slot_id, to_slot_id, content, files, None)
            .await
    }

    pub(crate) async fn send_agent_message_from_seat(
        &self,
        caller: &crate::tool_executor::TeamToolContext,
        to_slot_id: &str,
        content: &str,
        files: Option<Vec<String>>,
    ) -> Result<AgentMessageQueueResult, TeamError> {
        self.published_session(&caller.seat.team_id)?
            .send_agent_message_from_agent(&caller.seat.slot_id, to_slot_id, content, files, Some(caller))
            .await
    }

    pub(crate) async fn conversation_model_facts_for_review(
        &self,
        conversation_id: &str,
    ) -> Result<crate::TeamConversationModelFacts, TeamError> {
        self.conversation_port.conversation_model_facts(conversation_id).await
    }

    pub(crate) async fn send_agent_broadcast_from_seat(
        &self,
        caller: &crate::tool_executor::TeamToolContext,
        targets: &[String],
        content: &str,
        files: Option<Vec<String>>,
    ) -> Result<Vec<AgentMessageQueueResult>, TeamError> {
        self.published_session(&caller.seat.team_id)?
            .send_agent_broadcast_from_agent(caller, targets, content, files)
            .await
    }

    pub(crate) async fn interrupt_agent_from_seat(
        &self,
        caller: &crate::tool_executor::TeamToolContext,
        to_slot_id: &str,
        message: &str,
        files: Option<Vec<String>>,
        reason: Option<String>,
    ) -> Result<TeamInterruptAgentResponse, TeamError> {
        self.interrupt_agent_from_agent(caller, to_slot_id, message, files, reason)
            .await
    }

    pub async fn interrupt_agent_from_agent(
        &self,
        caller: &crate::tool_executor::TeamToolContext,
        to_slot_id: &str,
        message: &str,
        files: Option<Vec<String>>,
        reason: Option<String>,
    ) -> Result<TeamInterruptAgentResponse, TeamError> {
        self.published_session(&caller.seat.team_id)?
            .interrupt_agent_from_agent(&caller.seat.slot_id, to_slot_id, message, files, reason, caller)
            .await
    }

    pub(crate) async fn shutdown_agent_from_seat(
        &self,
        caller: &crate::tool_executor::TeamToolContext,
        target_slot_id: &str,
        reason: Option<String>,
    ) -> Result<(), TeamError> {
        self.published_session(&caller.seat.team_id)?
            .shutdown_agent(&caller.seat.slot_id, target_slot_id, reason, Some(caller))
            .await
    }

    pub async fn shutdown_agent_in_session(
        &self,
        team_id: &str,
        caller_slot_id: &str,
        target_slot_id: &str,
        reason: Option<String>,
    ) -> Result<(), TeamError> {
        let session = {
            let entry = self
                .sessions
                .get(team_id)
                .ok_or_else(|| TeamError::SessionNotFound(team_id.into()))?;
            Arc::clone(&entry.session)
        };
        session
            .shutdown_agent(caller_slot_id, target_slot_id, reason, None)
            .await
    }

    pub(crate) async fn wake_leader_after_recovery_message(
        &self,
        team_id: &str,
        source_slot_id: &str,
        source: WorkSource,
    ) -> Result<(), TeamError> {
        let entry = self
            .sessions
            .get(team_id)
            .ok_or_else(|| TeamError::SessionNotFound(team_id.into()))?;
        entry
            .session
            .wake_leader_after_recovery_message(source_slot_id, source)
            .await
    }
}

async fn set_active_agent_session_mode(instance: &AgentInstance, mode: &str) -> Result<(), AgentError> {
    #[allow(unreachable_patterns)]
    match instance {
        AgentInstance::Acp(_) => instance.set_config_option("mode", mode).await.map(|_| ()),
        AgentInstance::Aionrs(manager) => manager.set_mode(mode).await,
        _ => instance.set_config_option("mode", mode).await.map(|_| ()),
    }
}

fn is_session_stopped_before_enqueue(err: &TeamError) -> bool {
    match err {
        TeamError::SessionNotFound(_) => true,
        TeamError::InvalidRequest(msg) => msg.starts_with("Team session stopped for slot:"),
        _ => false,
    }
}

fn is_idle_collectable_team_member(task: &AgentInstance, now: TimestampMs, idle_threshold_ms: TimestampMs) -> bool {
    if !matches!(
        task.status(),
        None | Some(ConversationStatus::Pending | ConversationStatus::Finished)
    ) {
        return false;
    }
    if task.live_background_tasks() > 0 {
        return false;
    }
    now.saturating_sub(task.last_activity_at()) > idle_threshold_ms
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use aionui_ai_agent::types::{BuildTaskOptions, SendMessageData};
    use aionui_ai_agent::{
        ActiveLeaseRegistry, AgentError, AgentInstance, AgentSendError, AgentStreamEvent, IAgentTask, IMockAgent,
        IWorkerTaskManager, IdleCleanupCoordinator,
    };
    use aionui_api_types::{
        AddAgentRequest, ConfigOptionConfirmation, SetConfigOptionRequest, SetConfigOptionResponse,
        TeamContextResetAvailability, TeamContextResetRuntimeStatus, TeamContextResetStatus, TeamRunTargetRole,
    };
    use aionui_common::{AgentKillReason, AgentType, ConversationStatus, TimestampMs, now_ms};
    use aionui_db::{IConversationRepository, ITeamRepository};
    use tokio::sync::broadcast;

    use super::TeamIdleCleanupCoordinator;
    use crate::member_runtime::{MemberRuntimeFailure, MemberRuntimeSnapshot, ReserveAttach};
    use crate::test_utils::workspace_harness::{
        setup_with_factory_metadata_team_repo_and_conversation_repo,
        setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster,
        setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager,
        single_agent_team_request,
    };
    use crate::types::MailboxMessageType;
    use crate::work_coordinator::{
        CausalBinding, ContextResetGate, EnqueueRequest, ReconcileDecision, RuntimeConstraint,
    };
    use crate::work_source::WorkSource;
    use crate::{TeamError, TeamSession};

    struct ModeSettingAgent {
        conversation_id: String,
        agent_type: AgentType,
        mode_result: Mutex<Result<(), String>>,
        event_tx: broadcast::Sender<AgentStreamEvent>,
        status: Option<ConversationStatus>,
        last_activity_at: TimestampMs,
        live_background_tasks: usize,
    }

    impl ModeSettingAgent {
        fn accepts_mode(conversation_id: &str) -> Self {
            Self::new(conversation_id, Ok(()))
        }

        fn rejects_mode(conversation_id: &str, message: &str) -> Self {
            Self::new(conversation_id, Err(message.to_owned()))
        }

        fn new(conversation_id: &str, mode_result: Result<(), String>) -> Self {
            let (event_tx, _) = broadcast::channel(1);
            Self {
                conversation_id: conversation_id.to_owned(),
                agent_type: AgentType::Acp,
                mode_result: Mutex::new(mode_result),
                event_tx,
                status: None,
                last_activity_at: now_ms(),
                live_background_tasks: 0,
            }
        }

        fn idle_finished(conversation_id: &str) -> Self {
            Self::accepts_mode(conversation_id)
                .with_status(Some(ConversationStatus::Finished))
                .with_last_activity(now_ms() - 600_000)
        }

        fn idle_pending_aionrs(conversation_id: &str) -> Self {
            Self::accepts_mode(conversation_id)
                .with_agent_type(AgentType::Aionrs)
                .with_status(Some(ConversationStatus::Pending))
                .with_last_activity(now_ms() - 600_000)
        }

        fn with_agent_type(mut self, agent_type: AgentType) -> Self {
            self.agent_type = agent_type;
            self
        }

        fn with_status(mut self, status: Option<ConversationStatus>) -> Self {
            self.status = status;
            self
        }

        fn with_last_activity(mut self, last_activity_at: TimestampMs) -> Self {
            self.last_activity_at = last_activity_at;
            self
        }

        fn with_live_background_tasks(mut self, count: usize) -> Self {
            self.live_background_tasks = count;
            self
        }
    }

    #[async_trait::async_trait]
    impl IAgentTask for ModeSettingAgent {
        fn agent_type(&self) -> AgentType {
            self.agent_type
        }

        fn conversation_id(&self) -> &str {
            &self.conversation_id
        }

        fn workspace(&self) -> &str {
            "/tmp/aioncore-team-mode-test"
        }

        fn status(&self) -> Option<ConversationStatus> {
            self.status
        }

        fn last_activity_at(&self) -> TimestampMs {
            self.last_activity_at
        }

        fn live_background_tasks(&self) -> usize {
            self.live_background_tasks
        }

        fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
            self.event_tx.subscribe()
        }

        async fn send_message(&self, _data: SendMessageData) -> Result<(), AgentSendError> {
            Ok(())
        }

        async fn cancel(&self) -> Result<(), AgentError> {
            Ok(())
        }

        fn kill(&self, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl IMockAgent for ModeSettingAgent {
        async fn set_config_option(&self, option_id: &str, value: &str) -> Result<SetConfigOptionResponse, AgentError> {
            assert_eq!(option_id, "mode");
            assert_eq!(value, "read-only");
            match self.mode_result.lock().unwrap().clone() {
                Ok(()) => Ok(SetConfigOptionResponse {
                    confirmation: ConfigOptionConfirmation::Observed,
                    config_options: None,
                }),
                Err(message) => Err(AgentError::bad_request(message)),
            }
        }
    }

    struct StaticTaskManager {
        tasks: HashMap<String, AgentInstance>,
    }

    impl StaticTaskManager {
        fn new(tasks: HashMap<String, AgentInstance>) -> Self {
            Self { tasks }
        }
    }

    #[async_trait::async_trait]
    impl IWorkerTaskManager for StaticTaskManager {
        fn get_task(&self, conversation_id: &str) -> Option<AgentInstance> {
            self.tasks.get(conversation_id).cloned()
        }

        async fn get_or_build_task(
            &self,
            _conversation_id: &str,
            _options: BuildTaskOptions,
        ) -> Result<AgentInstance, AgentError> {
            Err(AgentError::internal("static task manager does not build tasks"))
        }

        fn kill(&self, _conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
            Ok(())
        }

        fn kill_and_wait(
            &self,
            _conversation_id: &str,
            _reason: Option<AgentKillReason>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(std::future::ready(()))
        }

        async fn clear(&self) {}

        fn active_count(&self) -> usize {
            self.tasks.len()
        }

        fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
            Vec::new()
        }
    }

    struct MutableTaskManager {
        tasks: Mutex<HashMap<String, AgentInstance>>,
        kills: Mutex<Vec<String>>,
        max_leased_idle_ms: TimestampMs,
    }

    impl MutableTaskManager {
        fn new() -> Self {
            Self {
                tasks: Mutex::new(HashMap::new()),
                kills: Mutex::new(Vec::new()),
                max_leased_idle_ms: aionui_ai_agent::task_manager::DEFAULT_MAX_LEASED_IDLE_MS,
            }
        }

        fn insert_mode_agent(&self, conversation_id: &str) {
            self.tasks.lock().unwrap().insert(
                conversation_id.to_owned(),
                AgentInstance::Mock(Arc::new(ModeSettingAgent::accepts_mode(conversation_id))),
            );
        }

        fn insert_idle_finished_agent(&self, conversation_id: &str) {
            self.tasks.lock().unwrap().insert(
                conversation_id.to_owned(),
                AgentInstance::Mock(Arc::new(ModeSettingAgent::idle_finished(conversation_id))),
            );
        }

        fn insert_idle_pending_aionrs_agent(&self, conversation_id: &str) {
            self.tasks.lock().unwrap().insert(
                conversation_id.to_owned(),
                AgentInstance::Mock(Arc::new(ModeSettingAgent::idle_pending_aionrs(conversation_id))),
            );
        }

        fn remove(&self, conversation_id: &str) {
            self.tasks.lock().unwrap().remove(conversation_id);
        }

        fn reset_kills(&self) {
            self.kills.lock().unwrap().clear();
        }

        fn kills(&self) -> Vec<String> {
            self.kills.lock().unwrap().clone()
        }
    }

    fn two_agent_team_request(name: &str) -> aionui_api_types::CreateTeamRequest {
        aionui_api_types::CreateTeamRequest {
            name: name.into(),
            agents: vec![
                aionui_api_types::TeamAgentInput {
                    name: "Lead".into(),
                    role: "lead".into(),
                    backend: Some("acp".into()),
                    model: "claude".into(),
                    assistant_id: None,
                    conversation_id: None,
                },
                aionui_api_types::TeamAgentInput {
                    name: "Worker".into(),
                    role: "teammate".into(),
                    backend: Some("acp".into()),
                    model: "claude".into(),
                    assistant_id: None,
                    conversation_id: None,
                },
            ],
            workspace: None,
        }
    }

    fn team_with_aionrs_worker_request(name: &str) -> aionui_api_types::CreateTeamRequest {
        let mut request = two_agent_team_request(name);
        request.agents.push(aionui_api_types::TeamAgentInput {
            name: "Butler".into(),
            role: "teammate".into(),
            backend: Some("aionrs".into()),
            model: "claude-sonnet".into(),
            assistant_id: None,
            conversation_id: None,
        });
        request
    }

    fn mark_member_runtime_ready(session: &TeamSession, slot_id: &str) {
        let lease = match session.member_runtimes().reserve_attach(slot_id, false) {
            ReserveAttach::Start(lease) => lease,
            other => panic!("ready-state seed must start, got {other:?}"),
        };
        assert!(session.member_runtimes().commit_ready(&lease));
        session
            .work_coordinator()
            .set_runtime_constraint(slot_id, RuntimeConstraint::Ready);
    }

    #[async_trait::async_trait]
    impl IWorkerTaskManager for MutableTaskManager {
        fn max_leased_idle_ms(&self) -> TimestampMs {
            self.max_leased_idle_ms
        }

        fn get_task(&self, conversation_id: &str) -> Option<AgentInstance> {
            self.tasks.lock().unwrap().get(conversation_id).cloned()
        }

        async fn get_or_build_task(
            &self,
            _conversation_id: &str,
            _options: BuildTaskOptions,
        ) -> Result<AgentInstance, AgentError> {
            Err(AgentError::internal("mutable task manager does not build tasks"))
        }

        fn kill(&self, conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
            self.kills.lock().unwrap().push(conversation_id.to_owned());
            self.remove(conversation_id);
            Ok(())
        }

        fn kill_and_wait(
            &self,
            conversation_id: &str,
            reason: Option<AgentKillReason>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            let _ = self.kill(conversation_id, reason);
            Box::pin(std::future::ready(()))
        }

        async fn clear(&self) {
            self.tasks.lock().unwrap().clear();
        }

        fn active_count(&self) -> usize {
            self.tasks.lock().unwrap().len()
        }

        fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn session_has_slow_monitor() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Slow Monitor"))
            .await
            .unwrap();

        svc.ensure_session("user-test", &created.id).await.unwrap();

        assert!(svc.session_has_slow_monitor(&created.id));
        svc.stop_session("user-test", &created.id).await.unwrap();
    }

    #[tokio::test]
    async fn stop_sessions_for_user_keeps_other_user_sessions() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let owned = svc
            .create_team("user-test", single_agent_team_request("Owned Session"))
            .await
            .unwrap();
        let other = svc
            .create_team("user-other", single_agent_team_request("Other Session"))
            .await
            .unwrap();

        svc.ensure_session("user-test", &owned.id).await.unwrap();
        svc.ensure_session("user-other", &other.id).await.unwrap();

        assert_eq!(svc.stop_sessions_for_user("user-test").await, 1);
        assert_eq!(svc.session_count_for_test(), 1);
        assert!(!svc.session_has_slow_monitor(&owned.id));
        assert!(svc.session_has_slow_monitor(&other.id));

        svc.stop_session("user-other", &other.id).await.unwrap();
    }

    #[tokio::test]
    async fn admitted_tool_cannot_commit_after_seat_rotation() {
        use crate::mcp::server::register_pause_after_check_commit;
        use crate::types::{TaskStatus, TeammateRole};
        use aionui_api_types::{TeamToolCall, TeamToolErrorCode, TeamToolName, TeamToolTransport};
        use std::future::Future as _;
        use std::task::{Context, Waker};

        let (service, _, _, _) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let team = service
            .create_team("user-test", two_agent_team_request("Seat Rotation"))
            .await
            .unwrap();
        service.ensure_session("user-test", &team.id).await.unwrap();
        let session = service.published_session(&team.id).unwrap();
        let lead = team.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let worker = team.assistants.iter().find(|agent| agent.role == "teammate").unwrap();
        let seeded_task = session
            .scheduler()
            .create_task("initial subject", Some("original description"), None, &[])
            .await
            .unwrap();

        // 1) Admitted write (`team_task_update`) passes `check_commit`, suspends before
        //    the durable write, then `rotate_and_fence` completes -> write is rejected
        //    and the task board on SQLite keeps its original value.
        let lead_seat = service.team_seats.current("user-test", &lead.conversation_id).unwrap();
        let caller = crate::tool_executor::TeamToolContext {
            seat: lead_seat.clone(),
            caller_role: TeammateRole::Lead,
            transport: TeamToolTransport::CliAssumed,
            seats: session.seats().clone(),
        };
        assert_eq!(
            caller.current_role(session.scheduler()).await,
            Some(aionui_api_types::TeamToolRole::Lead)
        );

        let pause_lead = register_pause_after_check_commit(&lead.conversation_id);
        let entered_lead = pause_lead.entered.notified();
        let update_fut = service.execute_team_tool(
            &caller,
            TeamToolCall {
                tool: TeamToolName::TeamTaskUpdate,
                arguments: serde_json::json!({
                    "task_id": seeded_task.id,
                    "status": "completed",
                    "description": "mutated by stale seat",
                }),
            },
        );
        tokio::pin!(update_fut);
        tokio::pin!(entered_lead);
        tokio::select! {
            _ = &mut entered_lead => {}
            res = &mut update_fut => panic!("expected update_fut to pause after check_commit, got {res:?}"),
        }
        let rotated_seat = session
            .seats()
            .rotate_and_fence(&lead.slot_id, &lead.conversation_id, false)
            .await
            .unwrap();
        pause_lead.release.notify_waiters();
        assert_eq!(update_fut.await.unwrap_err().code, TeamToolErrorCode::RuntimeAuthFailed);

        // 2) Same guarantee for `revoke_and_fence` on a teammate's suspended write.
        let worker_seat = session
            .seats()
            .rotate(&worker.slot_id, &worker.conversation_id, false)
            .unwrap();
        let worker_caller = crate::tool_executor::TeamToolContext {
            seat: worker_seat,
            caller_role: TeammateRole::Teammate,
            transport: TeamToolTransport::CliAssumed,
            seats: session.seats().clone(),
        };
        let pause_worker = register_pause_after_check_commit(&worker.conversation_id);
        let entered_worker = pause_worker.entered.notified();
        let worker_update_fut = service.execute_team_tool(
            &worker_caller,
            TeamToolCall {
                tool: TeamToolName::TeamTaskUpdate,
                arguments: serde_json::json!({
                    "task_id": seeded_task.id,
                    "status": "completed",
                }),
            },
        );
        tokio::pin!(worker_update_fut);
        tokio::pin!(entered_worker);
        tokio::select! {
            _ = &mut entered_worker => {}
            res = &mut worker_update_fut => panic!("expected worker_update_fut to pause, got {res:?}"),
        }
        session.seats().revoke_and_fence(&worker.slot_id).await;
        pause_worker.release.notify_waiters();
        assert_eq!(
            worker_update_fut.await.unwrap_err().code,
            TeamToolErrorCode::RuntimeAuthFailed
        );

        let tasks = session.scheduler().list_tasks().await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, seeded_task.id);
        assert_eq!(tasks[0].status, TaskStatus::Pending);
        assert_eq!(tasks[0].description.as_deref(), Some("original description"));

        // 3) Strict happens-before fence: while a seat holds `begin_commit`,
        //    `rotate_and_fence` waits until the active commit guard drops, and no
        //    subsequent commit under the displaced version can start afterward.
        let active_commit = session.seats().begin_commit(&rotated_seat).await.unwrap();
        let mut fenced_rotate = Box::pin(
            session
                .seats()
                .rotate_and_fence(&lead.slot_id, &lead.conversation_id, false),
        );
        let mut poller = Context::from_waker(Waker::noop());
        assert!(
            fenced_rotate.as_mut().poll(&mut poller).is_pending(),
            "rotate_and_fence must wait for an in-flight durable commit guard to finish"
        );
        assert!(!session.seats().is_current(&rotated_seat));

        let wait = std::time::Duration::from_millis(50);
        let mut first_stop = Box::pin(service.stop_session("user-test", &team.id));
        assert!(
            tokio::time::timeout(wait, &mut first_stop).await.is_err(),
            "stop must also wait for the old write while rotation is fencing it"
        );
        drop(first_stop);
        let mut second_stop = Box::pin(service.stop_session("user-test", &team.id));
        assert!(
            tokio::time::timeout(wait, &mut second_stop).await.is_err(),
            "another stop must not report completion before the write drains"
        );

        drop(active_commit);
        assert!(fenced_rotate.await.is_some());
        second_stop.await.unwrap();
        assert!(session.seats().begin_commit(&rotated_seat).await.is_none());
    }

    #[tokio::test]
    async fn ensure_session_emits_agent_runtime_ready_after_member_warmup() {
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
        let created = svc
            .create_team("user-test", single_agent_team_request("Runtime Events"))
            .await
            .unwrap();
        let assistant = created.assistants.first().expect("team assistant");

        svc.ensure_session("user-test", &created.id).await.unwrap();

        let events = broadcaster.events_by_name("team.agentRuntimeStatusChanged");
        let statuses: Vec<&str> = events
            .iter()
            .map(|event| event.data.get("status").and_then(serde_json::Value::as_str).unwrap())
            .collect();

        assert_eq!(statuses, vec!["pending", "ready"]);
        assert_eq!(
            events[0].data.get("team_id").and_then(serde_json::Value::as_str),
            Some(created.id.as_str())
        );
        assert_eq!(
            events[0].data.get("slot_id").and_then(serde_json::Value::as_str),
            Some(assistant.slot_id.as_str())
        );
        assert_eq!(
            events[0]
                .data
                .get("conversation_id")
                .and_then(serde_json::Value::as_str),
            Some(assistant.conversation_id.as_str())
        );
    }

    #[tokio::test]
    async fn ensure_session_repairs_only_missing_member_runtime_in_place() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Runtime Repair"))
            .await
            .unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();

        svc.ensure_session("user-test", &created.id).await.unwrap();
        // Leader-only warmup: only the lead runtime exists after first start;
        // the worker stays dormant (spec 5.1), so repair now targets the lead.
        task_manager.insert_mode_agent(&lead.conversation_id);
        task_manager.reset_kills();
        let original_session = Arc::clone(&svc.sessions.get(&created.id).expect("session").session);
        let original_generation = original_session.generation();
        // Simulate the lead runtime disappearing so reconciliation repairs it in place.
        task_manager.remove(&lead.conversation_id);

        svc.ensure_session("user-test", &created.id).await.unwrap();

        let current_session = Arc::clone(&svc.sessions.get(&created.id).expect("session").session);
        assert!(Arc::ptr_eq(&original_session, &current_session));
        assert_eq!(current_session.generation(), original_generation);
        assert_eq!(task_manager.kills(), vec![lead.conversation_id.clone()]);
        assert!(current_session.event_loops().has(&lead.slot_id));
        // The dormant worker is never woken by reconciliation (spec 5.1).
        assert!(!current_session.event_loops().has(&worker.slot_id));

        let events = broadcaster.events_by_name("team.agentRuntimeStatusChanged");
        let lead_statuses: Vec<&str> = events
            .iter()
            .filter(|event| {
                event.data.get("slot_id").and_then(serde_json::Value::as_str) == Some(lead.slot_id.as_str())
            })
            .map(|event| event.data.get("status").and_then(serde_json::Value::as_str).unwrap())
            .collect();
        assert_eq!(lead_statuses, vec!["pending", "ready", "pending", "ready"]);

        let worker_statuses: Vec<&str> = events
            .iter()
            .filter(|event| {
                event.data.get("slot_id").and_then(serde_json::Value::as_str) == Some(worker.slot_id.as_str())
            })
            .map(|event| event.data.get("status").and_then(serde_json::Value::as_str).unwrap())
            .collect();
        assert_eq!(worker_statuses, vec!["dormant"]);
    }

    #[tokio::test]
    async fn restart_agent_runtime_forces_a_ready_member_through_the_attach_chain() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", single_agent_team_request("Runtime Restart Ready"))
            .await
            .unwrap();
        let lead = created.assistants.first().unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        task_manager.insert_mode_agent(&lead.conversation_id);
        task_manager.reset_kills();

        svc.restart_agent_runtime("user-test", &created.id, &lead.slot_id)
            .await
            .unwrap();

        assert_eq!(task_manager.kills(), vec![lead.conversation_id.clone()]);
        let statuses = broadcaster
            .events_by_name("team.agentRuntimeStatusChanged")
            .into_iter()
            .filter(|event| {
                event.data.get("slot_id").and_then(serde_json::Value::as_str) == Some(lead.slot_id.as_str())
            })
            .filter_map(|event| {
                event
                    .data
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>();
        assert_eq!(statuses, vec!["pending", "ready", "pending", "ready"]);
    }

    #[tokio::test]
    async fn restart_agent_runtime_rejects_absent_and_failed_members() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Runtime Restart Dormant"))
            .await
            .unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        task_manager.reset_kills();

        let absent_error = svc
            .restart_agent_runtime("user-test", &created.id, &worker.slot_id)
            .await
            .unwrap_err();
        assert!(matches!(
            absent_error,
            TeamError::RuntimeNotReady { conversation_id }
                if conversation_id == worker.conversation_id
        ));
        assert!(task_manager.kills().is_empty());

        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        let failed_lease = match session.member_runtimes().reserve_restart(&worker.slot_id) {
            ReserveAttach::Start(lease) => lease,
            other => panic!("failed state seed must start, got {other:?}"),
        };
        let attaching_error = svc
            .restart_agent_runtime("user-test", &created.id, &worker.slot_id)
            .await
            .unwrap_err();
        assert!(matches!(
            attaching_error,
            TeamError::MemberRuntimeStarting {
                team_id,
                slot_id,
                conversation_id,
            } if team_id == created.id
                && slot_id == worker.slot_id
                && conversation_id == worker.conversation_id
        ));
        assert!(task_manager.kills().is_empty());

        assert!(session.member_runtimes().commit_failed(
            &failed_lease,
            MemberRuntimeFailure {
                classification: "transport",
                public_reason: "Agent runtime failed to start".to_owned(),
            },
        ));
        session.work_coordinator().set_runtime_constraint(
            &worker.slot_id,
            RuntimeConstraint::Failed {
                operation_id: failed_lease.operation_id(),
                classification: "transport",
            },
        );
        task_manager.reset_kills();

        let failed_error = svc
            .restart_agent_runtime("user-test", &created.id, &worker.slot_id)
            .await
            .unwrap_err();
        assert!(matches!(
            failed_error,
            TeamError::RuntimeNotReady { conversation_id }
                if conversation_id == worker.conversation_id
        ));
        assert!(task_manager.kills().is_empty());
    }

    #[tokio::test]
    async fn restart_agent_runtime_does_not_start_an_unpublished_team_session() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", single_agent_team_request("Runtime Restart Starting"))
            .await
            .unwrap();
        let lead = created.assistants.first().unwrap();

        let error = svc
            .restart_agent_runtime("user-test", &created.id, &lead.slot_id)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            TeamError::RuntimeNotReady { conversation_id }
                if conversation_id == lead.conversation_id
        ));
        assert!(!svc.sessions.contains_key(&created.id));
        assert!(task_manager.kills().is_empty());
    }

    #[tokio::test]
    async fn restart_agent_runtime_rejects_active_work_without_killing_the_runtime() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", single_agent_team_request("Runtime Restart Busy"))
            .await
            .unwrap();
        let lead = created.assistants.first().unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        task_manager.insert_mode_agent(&lead.conversation_id);
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        let lease = session
            .work_coordinator()
            .acquire_enqueue(EnqueueRequest {
                slot_id: lead.slot_id.clone(),
                role: TeamRunTargetRole::Lead,
                source: WorkSource::UserMessage,
                binding: CausalBinding::UserVisible,
            })
            .unwrap();
        session
            .work_coordinator()
            .commit_enqueue(&lease, Some("message-1".to_owned()))
            .unwrap();
        assert!(matches!(
            session.work_coordinator().next(&lead.slot_id),
            ReconcileDecision::Claim(_)
        ));
        task_manager.reset_kills();

        let error = svc
            .restart_agent_runtime("user-test", &created.id, &lead.slot_id)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            TeamError::MemberBusy {
                team_id,
                slot_id,
                conversation_id,
            } if team_id == created.id
                && slot_id == lead.slot_id
                && conversation_id == lead.conversation_id
        ));
        assert!(task_manager.kills().is_empty());
    }

    #[tokio::test]
    async fn restart_agent_runtime_rejects_a_stopped_member_registry() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", single_agent_team_request("Runtime Restart Stopped"))
            .await
            .unwrap();
        let lead = created.assistants.first().unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        task_manager.insert_mode_agent(&lead.conversation_id);
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        assert!(session.member_runtimes().stop());
        task_manager.reset_kills();

        let error = svc
            .restart_agent_runtime("user-test", &created.id, &lead.slot_id)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            TeamError::RuntimeNotReady { conversation_id }
                if conversation_id == lead.conversation_id
        ));
        assert!(task_manager.kills().is_empty());
    }

    #[tokio::test]
    async fn starting_member_blocks_only_its_config_and_model_updates() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", two_agent_team_request("Starting Config Gate"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        session
            .work_coordinator()
            .set_runtime_constraint(&lead.slot_id, RuntimeConstraint::Ready);
        session
            .work_coordinator()
            .set_runtime_constraint(&worker.slot_id, RuntimeConstraint::Starting { operation_id: 42 });

        let lead_result = svc
            .set_conversation_config_option(
                "user-test",
                &created.id,
                &lead.conversation_id,
                "model",
                SetConfigOptionRequest {
                    value: "ready-slot-model".to_owned(),
                },
            )
            .await
            .expect("a Ready slot remains configurable");
        assert_eq!(lead_result.confirmation, ConfigOptionConfirmation::Observed);

        let global_mode_error = svc
            .set_conversation_config_option(
                "user-test",
                &created.id,
                &lead.conversation_id,
                "mode",
                SetConfigOptionRequest {
                    value: "full_auto".to_owned(),
                },
            )
            .await
            .expect_err("leader mode must not partially update while another member is Starting");
        assert!(matches!(
            global_mode_error,
            TeamError::MemberRuntimeStarting { ref slot_id, .. } if slot_id == &worker.slot_id
        ));

        let config_error = svc
            .set_conversation_config_option(
                "user-test",
                &created.id,
                &worker.conversation_id,
                "model",
                SetConfigOptionRequest {
                    value: "blocked-model".to_owned(),
                },
            )
            .await
            .expect_err("a Starting slot must reject config changes");
        assert!(matches!(
            config_error,
            TeamError::MemberRuntimeStarting { ref slot_id, .. } if slot_id == &worker.slot_id
        ));

        let model_error = svc
            .update_agent_model("user-test", &created.id, &worker.slot_id, "blocked-model")
            .await
            .expect_err("the model endpoint must share the Starting gate");
        assert!(matches!(
            model_error,
            TeamError::MemberRuntimeStarting { ref slot_id, .. } if slot_id == &worker.slot_id
        ));
    }

    #[tokio::test]
    async fn session_mode_update_is_rejected_before_persistence_when_any_member_is_starting() {
        let (svc, repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", two_agent_team_request("Starting Mode Gate"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        session
            .work_coordinator()
            .set_runtime_constraint(&worker.slot_id, RuntimeConstraint::Starting { operation_id: 42 });
        let before = repo
            .get_team("user-test", &created.id)
            .await
            .unwrap()
            .expect("team row")
            .session_mode;

        let error = svc
            .set_session_mode("user-test", &created.id, "full_auto")
            .await
            .expect_err("global mode must wait for every member runtime");

        assert!(matches!(
            error,
            TeamError::MemberRuntimeStarting { ref slot_id, .. } if slot_id == &worker.slot_id
        ));
        let after = repo
            .get_team("user-test", &created.id)
            .await
            .unwrap()
            .expect("team row")
            .session_mode;
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn clear_agent_context_resets_anchor_and_runtime_state_without_membership_noise() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Clear Context"))
            .await
            .unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        mark_member_runtime_ready(&session, &worker.slot_id);
        assert!(session.scheduler().take_needs_role_prompt(&worker.slot_id).await);
        let original_mail = session
            .mailbox()
            .write(
                &created.id,
                &worker.slot_id,
                "lead",
                MailboxMessageType::Message,
                "stale unread",
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            session
                .mailbox()
                .peek_unread(&created.id, &worker.slot_id)
                .await
                .unwrap()
                .len(),
            1
        );
        svc.set_session_mode("user-test", &created.id, "full_auto")
            .await
            .unwrap();
        let original_mode = conv_repo.get_extra(&worker.conversation_id).unwrap()["session_mode"].clone();
        let original_model = worker.model.clone();
        task_manager.insert_mode_agent(&worker.conversation_id);
        task_manager.reset_kills();
        let spawned_before = broadcaster.events_by_name("team.agentSpawned").len();
        let removed_before = broadcaster.events_by_name("team.agentRemoved").len();
        let outcome = svc
            .reset_agent_context("user-test", &created.id, &worker.slot_id, Default::default())
            .await
            .unwrap();

        assert_eq!(outcome.reset_status, TeamContextResetStatus::Completed);
        assert_eq!(outcome.runtime_status, TeamContextResetRuntimeStatus::Ready);
        assert_eq!(outcome.state.preserved_unread_count, 1);
        assert_eq!(task_manager.kills(), vec![worker.conversation_id.clone()]);
        let extra = conv_repo.get_extra(&worker.conversation_id).unwrap();
        assert_eq!(extra["mock_acp_session_id"], serde_json::Value::Null);
        assert_eq!(extra["session_mode"], original_mode);
        assert_eq!(
            svc.get_team("user-test", &created.id)
                .await
                .unwrap()
                .assistants
                .into_iter()
                .find(|agent| agent.slot_id == worker.slot_id)
                .unwrap()
                .model,
            original_model
        );
        // A reset without a handoff can release the saved row before the
        // response reaches its caller. Verify its identity and durable ack.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let history = session
                    .mailbox()
                    .get_history(&created.id, &worker.slot_id, None)
                    .await
                    .unwrap();
                let matching = history
                    .iter()
                    .filter(|row| row.id == original_mail.id)
                    .collect::<Vec<_>>();
                assert_eq!(matching.len(), 1);
                assert_eq!(matching[0].content, original_mail.content);
                if matching[0].read {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("preserved mail should complete its first ordinary turn");
        assert!(!session.scheduler().take_needs_role_prompt(&worker.slot_id).await);
        assert_eq!(broadcaster.events_by_name("team.agentSpawned").len(), spawned_before);
        assert_eq!(broadcaster.events_by_name("team.agentRemoved").len(), removed_before);
        let notices = broadcaster
            .events_by_name("team.teammateMessage")
            .into_iter()
            .filter_map(|event| {
                serde_json::from_str::<aionui_api_types::TeamContextResetNotice>(event.data.get("content")?.as_str()?)
                    .ok()
            })
            .collect::<Vec<_>>();
        let [notice] = notices.as_slice() else {
            panic!("the reset should publish exactly one semantic notice");
        };
        assert_eq!(notice.kind, "context_reset");
        assert_eq!(notice.member_name, worker.name);
        assert_eq!(notice.runtime_status, TeamContextResetRuntimeStatus::Ready);
    }

    #[tokio::test]
    async fn clear_agent_context_rejects_queued_work_without_kill_or_anchor_change() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Clear Busy"))
            .await
            .unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        mark_member_runtime_ready(&session, &worker.slot_id);
        let lease = session
            .work_coordinator()
            .acquire_enqueue(EnqueueRequest {
                slot_id: worker.slot_id.clone(),
                role: TeamRunTargetRole::Teammate,
                source: WorkSource::UserMessage,
                binding: CausalBinding::UserVisible,
            })
            .unwrap();
        session
            .work_coordinator()
            .commit_enqueue(&lease, Some("queued-message".to_owned()))
            .unwrap();
        task_manager.reset_kills();

        let error = svc
            .reset_agent_context("user-test", &created.id, &worker.slot_id, Default::default())
            .await
            .unwrap_err();

        assert!(matches!(error, TeamError::MemberBusy { .. }));
        assert!(task_manager.kills().is_empty());
        assert_eq!(
            conv_repo.get_extra(&worker.conversation_id).unwrap()["mock_acp_session_id"],
            "anchor"
        );
    }

    #[tokio::test]
    async fn context_reset_fences_old_seat_commits_before_clearing_the_anchor() {
        let (svc, _repo, _task_manager, conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", two_agent_team_request("Reset seat fence"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        let session = svc.published_session(&created.id).unwrap();
        mark_member_runtime_ready(&session, &worker.slot_id);
        let seat = session
            .seats()
            .rotate(&worker.slot_id, &worker.conversation_id, true)
            .unwrap();
        let revoked = session.seats().cancellation_token(&seat);
        let commit = session.seats().begin_commit(&seat).await.unwrap();
        let reset_service = svc.clone();
        let team_id = created.id.clone();
        let slot_id = worker.slot_id.clone();
        let reset = tokio::spawn(async move {
            reset_service
                .reset_agent_context("user-test", &team_id, &slot_id, Default::default())
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), revoked.cancelled())
            .await
            .expect("the old seat must be revoked during reset");
        assert_eq!(
            conv_repo.get_extra(&worker.conversation_id).unwrap()["mock_acp_session_id"],
            "anchor"
        );
        drop(commit);
        assert_eq!(
            reset.await.unwrap().unwrap().runtime_status,
            TeamContextResetRuntimeStatus::Ready
        );
        assert!(conv_repo.get_extra(&worker.conversation_id).unwrap()["mock_acp_session_id"].is_null());
    }

    #[tokio::test]
    async fn context_reset_rechecks_role_prompt_after_fencing_the_old_seat() {
        use aionui_api_types::{ContextResetDiagnostic, ContextResetRequest};

        for rename_team in [false, true] {
            let (svc, _repo, _task_manager, conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
            let workspace = tempfile::tempdir().unwrap();
            std::fs::write(workspace.path().join("handoff.md"), "Restore the previous plan").unwrap();
            let mut request = two_agent_team_request("Reset seat fence");
            request.workspace = Some(workspace.path().to_string_lossy().into_owned());
            let created = svc.create_team("user-test", request).await.unwrap();
            svc.ensure_session("user-test", &created.id).await.unwrap();
            let worker = created
                .assistants
                .iter()
                .find(|agent| agent.role == "teammate")
                .unwrap();
            let before = conv_repo.get_extra(&worker.conversation_id).unwrap();
            let session = svc.published_session(&created.id).unwrap();
            let seat = session
                .seats()
                .rotate(&worker.slot_id, &worker.conversation_id, true)
                .unwrap();
            let revoked = session.seats().cancellation_token(&seat);
            let commit = session.seats().begin_commit(&seat).await.unwrap();
            let reset_service = svc.clone();
            let team_id = created.id.clone();
            let slot_id = worker.slot_id.clone();
            let reset = tokio::spawn(async move {
                reset_service
                    .reset_agent_context(
                        "user-test",
                        &team_id,
                        &slot_id,
                        ContextResetRequest {
                            handoff_path: Some("handoff.md".into()),
                            idempotency_key: Some("stale-role-prompt".into()),
                        },
                    )
                    .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), revoked.cancelled())
                .await
                .expect("reset must wait for the old seat to finish");
            if rename_team {
                svc.rename_team("user-test", &created.id, "Renamed team").await.unwrap();
            } else {
                svc.rename_agent("user-test", &created.id, &worker.slot_id, "Renamed worker")
                    .await
                    .unwrap();
            }
            drop(commit);
            let result = reset.await.unwrap();
            let after = conv_repo.get_extra(&worker.conversation_id).unwrap();
            assert_eq!(
                after["mock_acp_session_id"], before["mock_acp_session_id"],
                "{result:?}"
            );
            assert_eq!(after["mock_anchor_control"], before["mock_anchor_control"]);
            assert!(
                matches!(
                    result,
                    Err(TeamError::ContextResetRejected(
                        ContextResetDiagnostic::GuardFailedRulesChanged
                    ))
                ),
                "{result:?}"
            );
            let team = svc.get_team("user-test", &created.id).await.unwrap();
            let worker = team.assistants.iter().find(|agent| agent.role == "teammate").unwrap();
            assert!(worker.context_reset_state.is_none(), "no handoff should start");
            assert!(session.work_coordinator().context_reset_gate(&worker.slot_id).is_none());
        }
    }

    #[tokio::test]
    async fn owner_context_reset_silently_clears_stopped_team_without_starting_session_and_preserves_config() {
        let (svc, _repo, _task_manager, conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", two_agent_team_request("Stopped reset"))
            .await
            .unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        let before = conv_repo.get_extra(&worker.conversation_id).unwrap();
        assert!(!svc.sessions.contains_key(&created.id));
        let outcome = svc
            .reset_agent_context("user-test", &created.id, &worker.slot_id, Default::default())
            .await
            .unwrap();
        assert_eq!(outcome.reset_status, TeamContextResetStatus::Completed);
        assert_eq!(outcome.runtime_status, TeamContextResetRuntimeStatus::Dormant);
        assert!(!svc.sessions.contains_key(&created.id));
        let after = conv_repo.get_extra(&worker.conversation_id).unwrap();
        assert_eq!(after["mock_acp_session_id"], serde_json::Value::Null);
        assert_eq!(after["session_mode"], before["session_mode"]);
    }

    #[tokio::test]
    async fn owner_context_reset_silently_clears_failed_member_to_dormant_without_changing_its_config() {
        let (svc, _repo, _task_manager, conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", two_agent_team_request("Recover failed slot"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        svc.set_session_mode("user-test", &created.id, "plan").await.unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        let ReserveAttach::Start(lease) = session.member_runtimes().reserve_restart(&worker.slot_id) else {
            panic!("dormant worker should own the attach lease");
        };
        assert!(session.member_runtimes().commit_failed(
            &lease,
            MemberRuntimeFailure {
                classification: "fixture_runtime_failure",
                public_reason: "The first runtime could not start".into(),
            }
        ));
        let outcome = svc
            .reset_agent_context("user-test", &created.id, &worker.slot_id, Default::default())
            .await
            .unwrap();
        assert_eq!(outcome.runtime_status, TeamContextResetRuntimeStatus::Dormant);
        let extra = conv_repo.get_extra(&worker.conversation_id).unwrap();
        assert_eq!(extra["session_mode"], "plan");
        assert_eq!(extra["mock_acp_session_id"], serde_json::Value::Null);
        let after = svc.get_team("user-test", &created.id).await.unwrap();
        let after = after
            .assistants
            .iter()
            .find(|agent| agent.slot_id == worker.slot_id)
            .unwrap();
        assert_eq!(after.model, worker.model);
        assert_eq!(after.context_reset.availability, TeamContextResetAvailability::Dormant);
    }

    #[tokio::test]
    async fn clear_agent_context_reports_completed_when_fresh_runtime_attach_fails() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Clear Partial"))
            .await
            .unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        mark_member_runtime_ready(&session, &worker.slot_id);
        task_manager.insert_mode_agent(&worker.conversation_id);
        conv_repo.mark_runtime_attach_failed(&worker.conversation_id);

        let outcome = svc
            .reset_agent_context("user-test", &created.id, &worker.slot_id, Default::default())
            .await
            .unwrap();

        assert_eq!(outcome.reset_status, TeamContextResetStatus::Completed);
        assert_eq!(outcome.runtime_status, TeamContextResetRuntimeStatus::Failed);
        assert_eq!(
            conv_repo.get_extra(&worker.conversation_id).unwrap()["mock_acp_session_id"],
            serde_json::Value::Null
        );
        let notices = broadcaster.events_by_name("team.teammateMessage");
        let notice: aionui_api_types::TeamContextResetNotice = serde_json::from_str(
            notices
                .last()
                .and_then(|event| event.data.get("content"))
                .and_then(serde_json::Value::as_str)
                .expect("partial-success semantic reset notice"),
        )
        .unwrap();
        assert_eq!(notice.runtime_status, TeamContextResetRuntimeStatus::Failed);
    }

    #[tokio::test]
    async fn team_context_reset_availability_uses_role_and_acp_session_support() {
        use crate::TeammateRole;
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager);
        let owner = "user-test";
        let created = svc
            .create_team(owner, two_agent_team_request("Context reset capability"))
            .await
            .unwrap();
        let stored = svc.load_owned_team(owner, &created.id).await.unwrap();
        let worker = stored
            .agents
            .iter()
            .find(|agent| agent.role != TeammateRole::Lead)
            .unwrap();
        let source = conv_repo.get(owner, &worker.conversation_id).await.unwrap().unwrap();

        use TeamContextResetAvailability::{LeaderNotTargetable, SessionStopped, Unsupported};
        for (suffix, backend, has_anchor, expected) in [
            ("agy", "antigravity", true, SessionStopped),
            ("agy-missing", "antigravity", false, Unsupported),
            ("aionrs", "aionrs", false, SessionStopped),
            ("gemini-legacy", "gemini", false, Unsupported),
        ] {
            let mut row = source.clone();
            row.id = format!("{}-{suffix}", row.id);
            row.r#type = backend.to_owned();
            let mut extra: serde_json::Value = serde_json::from_str(&row.extra).unwrap();
            extra["backend"] = serde_json::json!(backend);
            extra["mock_has_acp_session"] = serde_json::json!(has_anchor);
            row.extra = extra.to_string();
            conv_repo.create(&row).await.unwrap();

            let mut agent = worker.clone();
            agent.backend = backend.to_owned();
            agent.conversation_id = row.id;
            let capability = svc
                .context_reset_capability_for_session(owner, &agent, None)
                .await
                .unwrap();
            assert_eq!(capability.supported, expected == SessionStopped, "{suffix}");
            assert_eq!(capability.availability, expected, "{suffix}");

            if expected == SessionStopped {
                agent.role = TeammateRole::Lead;
                let capability = svc
                    .context_reset_capability_for_session(owner, &agent, None)
                    .await
                    .unwrap();
                assert!(!capability.supported);
                assert_eq!(capability.availability, LeaderNotTargetable);
            }
        }
    }

    #[tokio::test]
    async fn clear_agent_context_rejects_wrong_owner_and_leader_while_supporting_aionrs_teammate() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", team_with_aionrs_worker_request("Clear Aionrs"))
            .await
            .unwrap();
        let butler = created.assistants.iter().find(|agent| agent.name == "Butler").unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        task_manager.insert_mode_agent(&lead.conversation_id);
        task_manager.reset_kills();

        let ownership_error = svc
            .reset_agent_context("other-user", &created.id, &butler.slot_id, Default::default())
            .await
            .unwrap_err();
        assert!(matches!(ownership_error, TeamError::TeamNotFound(_)));
        assert!(task_manager.kills().is_empty());

        let refreshed = svc.get_team("user-test", &created.id).await.unwrap();
        let leader_capability = &refreshed
            .assistants
            .iter()
            .find(|agent| agent.slot_id == lead.slot_id)
            .unwrap()
            .context_reset;
        assert!(!leader_capability.supported);
        assert_eq!(
            leader_capability.availability,
            TeamContextResetAvailability::LeaderNotTargetable
        );
        let butler_capability = &refreshed
            .assistants
            .iter()
            .find(|agent| agent.slot_id == butler.slot_id)
            .unwrap()
            .context_reset;
        assert!(butler_capability.supported);
        assert_eq!(butler_capability.availability, TeamContextResetAvailability::Dormant);

        let leader_error = svc
            .reset_agent_context("user-test", &created.id, &lead.slot_id, Default::default())
            .await
            .unwrap_err();
        assert!(matches!(
            leader_error,
            TeamError::ContextResetLeaderNotTargetable { .. }
        ));
        assert!(task_manager.kills().is_empty());

        // Dormant AionRS teammate clears silently without spawning or killing an idle process.
        let outcome = svc
            .reset_agent_context("user-test", &created.id, &butler.slot_id, Default::default())
            .await
            .unwrap();
        assert_eq!(outcome.reset_status, TeamContextResetStatus::Completed);
        assert_eq!(outcome.runtime_status, TeamContextResetRuntimeStatus::Dormant);
        assert!(task_manager.kills().is_empty());
        assert_eq!(
            conv_repo.get_extra(&butler.conversation_id).unwrap()["mock_acp_session_id"],
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn dormant_context_reset_preserves_unread_marks_role_prompt_and_stays_unmounted() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Dormant Clear"))
            .await
            .unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        assert!(session.scheduler().take_needs_role_prompt(&worker.slot_id).await);
        session
            .mailbox()
            .write(
                &created.id,
                &worker.slot_id,
                "lead",
                MailboxMessageType::Message,
                "keep unread until wake",
                None,
            )
            .await
            .unwrap();
        task_manager.reset_kills();

        let outcome = svc
            .reset_agent_context(
                "user-test",
                &created.id,
                &worker.slot_id,
                aionui_api_types::ContextResetRequest {
                    handoff_path: None,
                    idempotency_key: Some("dormant-k1".into()),
                },
            )
            .await
            .unwrap();

        assert_eq!(outcome.reset_status, TeamContextResetStatus::Completed);
        assert_eq!(outcome.runtime_status, TeamContextResetRuntimeStatus::Dormant);
        assert_eq!(outcome.state.preserved_unread_count, 1);
        assert_eq!(
            session.member_runtimes().snapshot(&worker.slot_id),
            MemberRuntimeSnapshot::Absent
        );
        assert!(session.work_coordinator().context_reset_gate(&worker.slot_id).is_none());
        assert!(!session.work_coordinator().context_reset_busy(&worker.slot_id));
        assert!(session.scheduler().take_needs_role_prompt(&worker.slot_id).await);
        assert_eq!(
            session
                .mailbox()
                .peek_unread(&created.id, &worker.slot_id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(task_manager.kills().is_empty());
        assert_eq!(
            conv_repo.get_extra(&worker.conversation_id).unwrap()["mock_acp_session_id"],
            serde_json::Value::Null
        );

        // Idempotent retry with the same key returns the same dormant receipt without a second clear.
        let retry = svc
            .reset_agent_context(
                "user-test",
                &created.id,
                &worker.slot_id,
                aionui_api_types::ContextResetRequest {
                    handoff_path: None,
                    idempotency_key: Some("dormant-k1".into()),
                },
            )
            .await
            .unwrap();
        assert_eq!(retry.runtime_status, TeamContextResetRuntimeStatus::Dormant);
        assert_eq!(retry.state.request_id, outcome.state.request_id);
        assert_eq!(retry.state.preserved_unread_count, 1);

        let notices = broadcaster
            .events_by_name("team.teammateMessage")
            .into_iter()
            .filter_map(|event| {
                serde_json::from_str::<aionui_api_types::TeamContextResetNotice>(event.data.get("content")?.as_str()?)
                    .ok()
            })
            .collect::<Vec<_>>();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].runtime_status, TeamContextResetRuntimeStatus::Dormant);
    }

    #[tokio::test]
    async fn clear_messages_follow_normal_team_send_paths_without_resetting_context() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, repo, _task_manager, conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let mut request = two_agent_team_request("Clear Slash");
        request.agents[1].name = "My Worker".into();
        let created = svc.create_team("user-test", request).await.unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        task_manager.insert_mode_agent(&lead.conversation_id);
        task_manager.insert_mode_agent(&worker.conversation_id);
        task_manager.reset_kills();

        let leader_ack = svc
            .send_message("user-test", &created.id, "/clear", None)
            .await
            .unwrap();
        let member_ack = svc
            .send_message_to_agent("user-test", &created.id, &worker.slot_id, "/clear", None)
            .await
            .unwrap();
        let named_ack = svc
            .send_message("user-test", &created.id, " \t/clear\t  My Worker \t", None)
            .await
            .unwrap();

        assert_eq!(leader_ack.run.target_slot_id, lead.slot_id);
        assert_eq!(named_ack.run.target_slot_id, lead.slot_id);
        let worker_messages = repo
            .list_messages_by_ids(std::slice::from_ref(&member_ack.message_id))
            .await
            .unwrap();
        assert!(
            worker_messages
                .iter()
                .any(|message| { message.id == member_ack.message_id && message.content == "/clear" })
        );
        assert_eq!(
            conv_repo.get_extra(&lead.conversation_id).unwrap()["mock_acp_session_id"],
            "anchor"
        );
        assert_eq!(
            conv_repo.get_extra(&worker.conversation_id).unwrap()["mock_acp_session_id"],
            "anchor"
        );
        assert!(broadcaster.events_by_name("team.teammateMessage").is_empty());
    }

    #[tokio::test]
    async fn no_work_reconciliation_rejects_replaced_session() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("No work replacement"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let old = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        svc.stop_session("user-test", &created.id).await.unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();

        let result = svc
            .complete_member_runtime_reconciliation(&created.id, "user-test", old, Vec::new())
            .await;
        assert!(matches!(result, Err(crate::TeamError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn replaced_session_cannot_publish_dynamic_runtime_ready() {
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
        let created = svc
            .create_team("user-test", single_agent_team_request("Runtime ready generation fence"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let old = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        let agent = old.scheduler().list_agents().await.remove(0);

        svc.stop_session("user-test", &created.id).await.unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let ready_before = broadcaster
            .events_by_name("team.agentRuntimeStatusChanged")
            .into_iter()
            .filter(|event| event.data.get("status").and_then(serde_json::Value::as_str) == Some("ready"))
            .count();

        assert!(!svc.publish_member_runtime_ready_if_current(&old, &agent));
        let ready_after = broadcaster
            .events_by_name("team.agentRuntimeStatusChanged")
            .into_iter()
            .filter(|event| event.data.get("status").and_then(serde_json::Value::as_str) == Some("ready"))
            .count();
        assert_eq!(ready_after, ready_before, "old generations must not publish Ready");
    }

    #[tokio::test]
    async fn stale_cleanup_does_not_kill_replacement_runtime() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", single_agent_team_request("Cleanup fence"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let old = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        svc.stop_session("user-test", &created.id).await.unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let conversation_id = created.assistants[0].conversation_id.clone();
        task_manager.insert_mode_agent(&conversation_id);

        svc.cleanup_stale_member_runtime_task(&old, &conversation_id).await;

        assert!(task_manager.get_task(&conversation_id).is_some());
    }

    #[tokio::test]
    async fn idle_cleanup_stops_team_session_and_kills_all_members_when_team_is_collectable() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Idle Cleanup"))
            .await
            .unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        task_manager.insert_idle_finished_agent(&lead.conversation_id);
        task_manager.insert_idle_finished_agent(&worker.conversation_id);

        svc.ensure_session("user-test", &created.id).await.unwrap();

        let unhandled = svc
            .cleanup_idle_team_runtime_tasks(vec![lead.conversation_id.clone()], &ActiveLeaseRegistry::new(), 300_000)
            .await;

        assert!(unhandled.is_empty());
        assert_eq!(svc.session_count_for_test(), 0);
        assert_eq!(task_manager.active_count(), 0);
    }

    #[tokio::test]
    async fn cleanup_idle_team_runtime_tasks_enforces_max_leased_idle_cap() {
        let idle_threshold_ms = 60_000;
        let max_leased_idle_ms = 180_000;
        let protected_idle_ms = 120_000;
        let overdue_idle_ms = 240_000;
        let task_manager = Arc::new(MutableTaskManager {
            max_leased_idle_ms,
            ..MutableTaskManager::new()
        });
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Team Idle Lease Cap"))
            .await
            .expect("create two-member team");
        let lead = created
            .assistants
            .iter()
            .find(|agent| agent.role == "lead")
            .expect("lead");
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .expect("teammate");
        svc.ensure_session("user-test", &created.id)
            .await
            .expect("start team session");
        let session = svc.published_session(&created.id).expect("published team session");
        mark_member_runtime_ready(&session, &worker.slot_id);
        task_manager.reset_kills();

        let active_leases = ActiveLeaseRegistry::with_ttl_ms(3_600_000);
        svc.renew_active_lease("user-test", &created.id, &active_leases)
            .await
            .expect("renew both member leases");

        for (lead_idle_ms, worker_idle_ms, threshold_ms, expected_running) in [
            (protected_idle_ms, protected_idle_ms, idle_threshold_ms, true),
            (overdue_idle_ms, protected_idle_ms, idle_threshold_ms, true),
            (overdue_idle_ms, overdue_idle_ms, 300_000, true),
            (overdue_idle_ms, overdue_idle_ms, idle_threshold_ms, false),
        ] {
            let now = now_ms();
            for (member, idle_ms) in [(lead, lead_idle_ms), (worker, worker_idle_ms)] {
                task_manager.tasks.lock().expect("test task map lock").insert(
                    member.conversation_id.clone(),
                    AgentInstance::Mock(Arc::new(
                        ModeSettingAgent::idle_finished(&member.conversation_id).with_last_activity(now - idle_ms),
                    )),
                );
            }

            let unhandled = svc
                .cleanup_idle_team_runtime_tasks(vec![lead.conversation_id.clone()], &active_leases, threshold_ms)
                .await;

            assert!(unhandled.is_empty());
            assert_eq!(
                svc.sessions.contains_key(&created.id),
                expected_running,
                "lead idle {lead_idle_ms} ms, worker idle {worker_idle_ms} ms, threshold {threshold_ms} ms"
            );
            for member in [lead, worker] {
                assert_eq!(
                    task_manager.get_task(&member.conversation_id).is_some(),
                    expected_running,
                    "runtime for {}",
                    member.role
                );
                assert_eq!(
                    active_leases.active_until(&member.conversation_id).is_some(),
                    expected_running,
                    "foreground lease for {}",
                    member.role
                );
            }
            assert_eq!(task_manager.kills().len(), if expected_running { 0 } else { 2 });
        }

        for member in [lead, worker] {
            assert_eq!(
                session.member_runtimes().snapshot(&member.slot_id),
                MemberRuntimeSnapshot::SessionStopped
            );
        }
    }

    #[tokio::test]
    async fn idle_cleanup_broadcasts_team_session_stopped() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Idle Cleanup Stopped Broadcast"))
            .await
            .unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();
        task_manager.insert_idle_finished_agent(&lead.conversation_id);
        task_manager.insert_idle_finished_agent(&worker.conversation_id);

        svc.ensure_session("user-test", &created.id).await.unwrap();

        let unhandled = svc
            .cleanup_idle_team_runtime_tasks(vec![lead.conversation_id.clone()], &ActiveLeaseRegistry::new(), 300_000)
            .await;

        assert!(unhandled.is_empty());
        assert_eq!(svc.session_count_for_test(), 0);
        assert_eq!(task_manager.active_count(), 0);

        let stopped_events: Vec<_> = broadcaster
            .events_by_name("team.sessionStatusChanged")
            .into_iter()
            .filter(|event| event.data.get("status").and_then(serde_json::Value::as_str) == Some("stopped"))
            .collect();
        assert_eq!(
            stopped_events.len(),
            1,
            "idle cleanup must broadcast exactly one stopped status"
        );
        assert_eq!(
            stopped_events[0]
                .data
                .get("team_id")
                .and_then(serde_json::Value::as_str),
            Some(created.id.as_str())
        );
    }

    #[tokio::test]
    async fn explicit_stop_session_does_not_broadcast_team_session_stopped() {
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
        let created = svc
            .create_team(
                "user-test",
                single_agent_team_request("Explicit Stop No Stopped Broadcast"),
            )
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();

        svc.stop_session("user-test", &created.id).await.unwrap();

        let stopped_count = broadcaster
            .events_by_name("team.sessionStatusChanged")
            .into_iter()
            .filter(|event| event.data.get("status").and_then(serde_json::Value::as_str) == Some("stopped"))
            .count();
        assert_eq!(stopped_count, 0, "explicit stop must not broadcast a stopped status");
    }

    #[test]
    fn idle_collectable_team_member_accepts_idle_pending_aionrs_runtime() {
        let task = AgentInstance::Mock(Arc::new(ModeSettingAgent::idle_pending_aionrs("aionrs-idle")));

        assert!(super::is_idle_collectable_team_member(&task, now_ms(), 300_000));
    }

    #[test]
    fn idle_collectable_team_member_rejects_running_aionrs_runtime() {
        let task = AgentInstance::Mock(Arc::new(
            ModeSettingAgent::accepts_mode("aionrs-running")
                .with_agent_type(AgentType::Aionrs)
                .with_status(Some(ConversationStatus::Running))
                .with_last_activity(now_ms() - 600_000),
        ));

        assert!(!super::is_idle_collectable_team_member(&task, now_ms(), 300_000));
    }

    #[tokio::test]
    async fn idle_cleanup_stops_team_session_when_aionrs_member_is_idle_pending() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", team_with_aionrs_worker_request("Idle Aionrs Cleanup"))
            .await
            .unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let acp_worker = created.assistants.iter().find(|agent| agent.name == "Worker").unwrap();
        let aionrs_worker = created.assistants.iter().find(|agent| agent.name == "Butler").unwrap();
        task_manager.insert_idle_finished_agent(&lead.conversation_id);
        task_manager.insert_idle_finished_agent(&acp_worker.conversation_id);
        task_manager.insert_idle_pending_aionrs_agent(&aionrs_worker.conversation_id);

        svc.ensure_session("user-test", &created.id).await.unwrap();

        let unhandled = svc
            .cleanup_idle_team_runtime_tasks(
                vec![lead.conversation_id.clone(), acp_worker.conversation_id.clone()],
                &ActiveLeaseRegistry::new(),
                300_000,
            )
            .await;

        assert!(unhandled.is_empty());
        assert_eq!(svc.session_count_for_test(), 0);
        assert_eq!(task_manager.active_count(), 0);
    }

    #[tokio::test]
    async fn team_idle_cleanup_coordinator_delegates_to_team_service() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Idle Coordinator"))
            .await
            .unwrap();
        for agent in &created.assistants {
            task_manager.insert_idle_finished_agent(&agent.conversation_id);
        }

        svc.ensure_session("user-test", &created.id).await.unwrap();
        let coordinator = TeamIdleCleanupCoordinator::new(svc.clone(), Arc::new(ActiveLeaseRegistry::new()));

        let unhandled = coordinator
            .cleanup_idle_conversations(vec![created.assistants[0].conversation_id.clone()], 300_000)
            .await;

        assert!(unhandled.is_empty());
        assert_eq!(svc.session_count_for_test(), 0);
        assert_eq!(task_manager.active_count(), 0);
    }

    #[tokio::test]
    async fn manual_add_agent_in_active_session_emits_runtime_ready_after_background_attach() {
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
        let created = svc
            .create_team("user-test", single_agent_team_request("Manual Runtime Events"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();

        let added = svc
            .add_agent(
                "user-test",
                &created.id,
                AddAgentRequest {
                    name: "Worker".to_owned(),
                    role: "teammate".to_owned(),
                    backend: Some("acp".to_owned()),
                    model: "claude".to_owned(),
                    assistant_id: None,
                },
            )
            .await
            .unwrap();

        let events = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                let events = broadcaster.events_by_name("team.agentRuntimeStatusChanged");
                let added_events: Vec<_> = events
                    .into_iter()
                    .filter(|event| {
                        event.data.get("slot_id").and_then(serde_json::Value::as_str) == Some(added.slot_id.as_str())
                    })
                    .collect();
                if added_events
                    .iter()
                    .any(|event| event.data.get("status").and_then(serde_json::Value::as_str) == Some("ready"))
                {
                    break added_events;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("runtime ready event should be emitted");
        let statuses: Vec<&str> = events
            .iter()
            .map(|event| event.data.get("status").and_then(serde_json::Value::as_str).unwrap())
            .collect();

        assert_eq!(statuses, vec!["pending", "ready"]);
        let session = Arc::clone(&svc.sessions.get(&created.id).expect("session").session);
        assert_eq!(session.event_loops().len(), 2, "new slot must own one event loop");
        assert!(session.event_loops().has(&added.slot_id));
        assert_eq!(
            session.member_runtimes().snapshot(&added.slot_id),
            crate::member_runtime::MemberRuntimeSnapshot::Ready
        );
    }

    #[tokio::test]
    async fn dynamic_member_is_reserved_before_membership_event() {
        let (svc, _repo, _task_manager, _conv_repo, broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_and_broadcaster();
        let created = svc
            .create_team("user-test", single_agent_team_request("Reservation ordering"))
            .await
            .unwrap();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        let session = Arc::clone(&svc.sessions.get(&created.id).unwrap().session);
        let observed = Arc::new(std::sync::Mutex::new(None));
        let observed_for_event = Arc::clone(&observed);
        broadcaster.set_observer(Arc::new(move |event| {
            if event.name != crate::events::TEAM_AGENT_SPAWNED_EVENT {
                return;
            }
            let slot_id = event
                .data
                .get("assistant")
                .and_then(|assistant| assistant.get("slot_id"))
                .and_then(serde_json::Value::as_str);
            if let Some(slot_id) = slot_id {
                *observed_for_event.lock().unwrap() = Some(session.member_runtimes().snapshot(slot_id));
            }
        }));

        svc.add_agent(
            "user-test",
            &created.id,
            AddAgentRequest {
                name: "Worker".to_owned(),
                role: "teammate".to_owned(),
                backend: Some("acp".to_owned()),
                model: "claude".to_owned(),
                assistant_id: None,
            },
        )
        .await
        .unwrap();

        assert!(matches!(
            observed.lock().unwrap().as_ref(),
            Some(
                crate::member_runtime::MemberRuntimeSnapshot::Attaching { .. }
                    | crate::member_runtime::MemberRuntimeSnapshot::Ready
            )
        ));
    }

    #[tokio::test]
    async fn set_session_mode_persists_team_mode_and_new_agents_inherit_it() {
        let (svc, repo, _task_manager, conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Team Mode Seed"))
            .await
            .unwrap();

        svc.set_session_mode("user-test", &created.id, "full_auto")
            .await
            .unwrap();

        let row = repo
            .get_team("user-test", &created.id)
            .await
            .unwrap()
            .expect("team row");
        assert_eq!(row.session_mode.as_deref(), Some("full_auto"));

        let added = svc
            .add_agent(
                "user-test",
                &created.id,
                AddAgentRequest {
                    name: "Worker".to_owned(),
                    role: "teammate".to_owned(),
                    backend: Some("acp".to_owned()),
                    model: "claude".to_owned(),
                    assistant_id: None,
                },
            )
            .await
            .unwrap();
        let extra = conv_repo
            .get_extra(&added.conversation_id)
            .expect("added conversation extra");

        assert_eq!(
            extra.get("session_mode").and_then(serde_json::Value::as_str),
            Some("full_auto")
        );
    }

    #[tokio::test]
    async fn set_session_mode_does_not_persist_agent_seed_when_active_runtime_rejects_mode() {
        let accepting_conversation_id = "conv-accepts";
        let rejecting_conversation_id = "conv-rejects";
        let task_manager = Arc::new(StaticTaskManager::new(HashMap::from([
            (
                accepting_conversation_id.to_owned(),
                AgentInstance::Mock(Arc::new(ModeSettingAgent::accepts_mode(accepting_conversation_id))),
            ),
            (
                rejecting_conversation_id.to_owned(),
                AgentInstance::Mock(Arc::new(ModeSettingAgent::rejects_mode(
                    rejecting_conversation_id,
                    "Value 'read-only' is not selectable for config option 'mode'",
                ))),
            ),
        ])));
        let (svc, repo, _task_manager, conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager);
        let created = svc
            .create_team("user-test", single_agent_team_request("Partial Mode Seed"))
            .await
            .unwrap();
        let mut row = repo
            .get_team("user-test", &created.id)
            .await
            .unwrap()
            .expect("team row");
        row.agents = serde_json::json!([
            {
                "slot_id": "slot-accepts",
                "name": "Codex CLI",
                "role": "lead",
                "conversation_id": accepting_conversation_id,
                "backend": "codex",
                "model": "openai.gpt-5.5",
                "assistant_id": "bare:codex"
            },
            {
                "slot_id": "slot-rejects",
                "name": "Claude Code",
                "role": "teammate",
                "conversation_id": rejecting_conversation_id,
                "backend": "claude",
                "model": "global.anthropic.claude-opus-4-8",
                "assistant_id": "bare:claude"
            }
        ])
        .to_string();
        repo.update_team(
            "user-test",
            &created.id,
            &aionui_db::UpdateTeamParams {
                agents: Some(row.agents),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        conv_repo
            .create(&aionui_db::models::ConversationRow {
                id: accepting_conversation_id.to_owned(),
                user_id: "user-test".to_owned(),
                name: "Codex CLI".to_owned(),
                r#type: AgentType::Acp.serde_name().to_owned(),
                extra: serde_json::json!({
                    "current_mode_id": "default",
                    "session_mode": "default"
                })
                .to_string(),
                model: None,
                status: Some("pending".to_owned()),
                source: None,
                channel_chat_id: None,
                pinned: false,
                pinned_at: None,
                created_at: now_ms(),
                updated_at: now_ms(),
                project_id: None,
                folder_id: None,
                name_source: None,
            })
            .await
            .unwrap();
        conv_repo
            .create(&aionui_db::models::ConversationRow {
                id: rejecting_conversation_id.to_owned(),
                user_id: "user-test".to_owned(),
                name: "Claude Code".to_owned(),
                r#type: AgentType::Acp.serde_name().to_owned(),
                extra: serde_json::json!({
                    "current_mode_id": "default",
                    "session_mode": "default"
                })
                .to_string(),
                model: None,
                status: Some("pending".to_owned()),
                source: None,
                channel_chat_id: None,
                pinned: false,
                pinned_at: None,
                created_at: now_ms(),
                updated_at: now_ms(),
                project_id: None,
                folder_id: None,
                name_source: None,
            })
            .await
            .unwrap();

        svc.set_session_mode("user-test", &created.id, "read-only")
            .await
            .unwrap();

        let team = repo
            .get_team("user-test", &created.id)
            .await
            .unwrap()
            .expect("team row");
        assert_eq!(team.session_mode.as_deref(), Some("read-only"));

        let accepting_extra = conv_repo.get_extra(accepting_conversation_id).unwrap();
        assert_eq!(
            accepting_extra.get("session_mode").and_then(serde_json::Value::as_str),
            Some("read-only")
        );

        let rejecting_extra = conv_repo.get_extra(rejecting_conversation_id).unwrap();
        assert_eq!(
            rejecting_extra.get("session_mode").and_then(serde_json::Value::as_str),
            Some("default")
        );
    }

    #[tokio::test]
    async fn run_state_returns_none_without_session_and_does_not_create_session() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Run State"))
            .await
            .unwrap();
        svc.stop_session("user-test", &created.id).await.unwrap();

        assert_eq!(svc.session_count_for_test(), 0);

        let state = svc.get_run_state("user-test", &created.id).await.unwrap();

        assert!(state.active_run.is_none());
        assert_eq!(svc.session_count_for_test(), 0);
    }

    #[tokio::test]
    async fn config_options_returns_snapshot_without_creating_team_session() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Config Options"))
            .await
            .unwrap();
        let conversation_id = &created.assistants[0].conversation_id;

        assert_eq!(svc.session_count_for_test(), 0);

        let options = svc
            .get_conversation_config_options("user-test", &created.id, conversation_id)
            .await
            .unwrap();

        assert_eq!(options.config_options[0].id, "model");
        assert_eq!(svc.session_count_for_test(), 0);
    }

    #[tokio::test]
    async fn run_state_returns_current_active_payload() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Active Run State"))
            .await
            .unwrap();

        let ack = svc.send_message("user-test", &created.id, "hello", None).await.unwrap();
        let state = svc.get_run_state("user-test", &created.id).await.unwrap();
        let active_run = state.active_run.expect("active run state");

        assert_eq!(active_run.team_id, created.id);
        assert_eq!(active_run.team_run_id, ack.run.team_run_id);
        assert_eq!(active_run.status, ack.run.status);
        assert_eq!(active_run.target_slot_id, ack.run.target_slot_id);
        assert_eq!(active_run.target_role, ack.run.target_role);
        assert_eq!(active_run.queued_intent_count, 1);
        assert_eq!(active_run.slot_work.len(), 1);
        assert_eq!(active_run.slot_work[0].slot_id, ack.run.slot_work[0].slot_id);
    }

    #[tokio::test]
    async fn config_options_return_member_runtime_snapshot() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Team Config"))
            .await
            .unwrap();
        let conversation_id = created.assistants[0].conversation_id.clone();

        let response = svc
            .get_conversation_config_options("user-test", &created.id, &conversation_id)
            .await
            .unwrap();

        let model = response
            .config_options
            .iter()
            .find(|option| option.id == "model")
            .expect("model config option");
        assert_eq!(model.current_value.as_deref(), Some("claude"));
    }

    #[tokio::test]
    async fn config_options_reports_runtime_not_ready_for_member_conversation() {
        let (svc, _repo, _task_manager, conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Team Config Pending"))
            .await
            .unwrap();
        let conversation_id = created.assistants[0].conversation_id.clone();
        conv_repo.mark_runtime_not_ready(&conversation_id);

        let err = svc
            .get_conversation_config_options("user-test", &created.id, &conversation_id)
            .await
            .expect_err("member runtime readiness should be reported distinctly");

        assert!(matches!(
            err,
            crate::error::TeamError::RuntimeNotReady {
                conversation_id: ref id
            } if id == &conversation_id
        ));
    }

    #[tokio::test]
    async fn config_options_reject_non_member_conversation() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Team Config Reject"))
            .await
            .unwrap();

        let err = svc
            .get_conversation_config_options("user-test", &created.id, "other-conversation")
            .await
            .expect_err("non-member conversation must be rejected");

        assert!(matches!(err, crate::error::TeamError::AgentNotFound(_)));
    }

    #[tokio::test]
    async fn config_options_reject_cross_user_access() {
        let (svc, _repo, _task_manager, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", single_agent_team_request("Team Config Owner"))
            .await
            .unwrap();
        let conversation_id = created.assistants[0].conversation_id.clone();

        let err = svc
            .get_conversation_config_options("other-user", &created.id, &conversation_id)
            .await
            .expect_err("team config options must reject cross-user access");

        assert!(matches!(err, crate::error::TeamError::TeamNotFound(_)));
    }

    #[tokio::test]
    async fn idle_cleanup_aborts_when_any_teammate_has_live_background_tasks() {
        let task_manager = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(task_manager.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Idle Protected By Background Task"))
            .await
            .unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();

        svc.ensure_session("user-test", &created.id).await.unwrap();

        // Lead is idle (>30m) and selected by `collect_idle`, while Worker finished its
        // turn >30m ago (`status=Finished`) but still has 1 live background task.
        task_manager.tasks.lock().unwrap().insert(
            lead.conversation_id.clone(),
            AgentInstance::Mock(Arc::new(
                ModeSettingAgent::idle_finished(&lead.conversation_id).with_agent_type(AgentType::Antigravity),
            )),
        );
        task_manager.tasks.lock().unwrap().insert(
            worker.conversation_id.clone(),
            AgentInstance::Mock(Arc::new(
                ModeSettingAgent::idle_finished(&worker.conversation_id)
                    .with_agent_type(AgentType::Antigravity)
                    .with_live_background_tasks(1),
            )),
        );
        task_manager.reset_kills();

        let unhandled = svc
            .cleanup_idle_team_runtime_tasks(vec![lead.conversation_id.clone()], &ActiveLeaseRegistry::new(), 300_000)
            .await;

        assert!(
            unhandled.is_empty(),
            "team member conversation IDs must still be claimed by team coordinator so solo scanner does not kill lead"
        );
        assert_eq!(svc.session_count_for_test(), 1, "team session must remain active");
        assert!(
            task_manager.kills().is_empty(),
            "no member runtime may be killed when a teammate has a live background task"
        );
        assert_eq!(task_manager.active_count(), 2);
    }

    #[tokio::test]
    async fn idle_cleanup_aborts_on_four_priority_queues_pure_signals_pending_enqueues_settling_and_handoff() {
        let handoff_root = tempfile::tempdir().unwrap();
        let handoff_path = handoff_root.path().join("handoff.md");
        std::fs::write(&handoff_path, "handoff in progress").unwrap();
        // Verify every coordinator-level busy state under the same-generation atomic check:
        // 1. Foreground queue message intent
        // 2. Control queue message intent
        // 3. Directed queue message intent
        // 4. Background queue PURE SIGNAL (`mailbox_message_id == None`, `team_run_id == None`)
        // 5. Uncommitted `acquire_enqueue` (`pending_enqueues > 0`)
        // 6. `settling_batch_id.is_some()`
        // 7. `pending_handoff_first_turn == true`
        for case in [
            "foreground_queue",
            "control_queue",
            "directed_queue",
            "background_pure_signal",
            "pending_enqueue_lease",
            "settling_batch",
            "pending_handoff_first_turn",
        ] {
            let task_manager = Arc::new(MutableTaskManager::new());
            let (svc, _repo, _task_manager, _conv_repo, _broadcaster) =
                setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(
                    task_manager.clone(),
                );
            let created = svc
                .create_team("user-test", two_agent_team_request(&format!("Idle Guard {case}")))
                .await
                .unwrap();
            let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
            let worker = created
                .assistants
                .iter()
                .find(|agent| agent.role == "teammate")
                .unwrap();

            task_manager.insert_idle_finished_agent(&lead.conversation_id);
            task_manager.insert_idle_finished_agent(&worker.conversation_id);
            svc.ensure_session("user-test", &created.id).await.unwrap();
            task_manager.reset_kills();

            let session = Arc::clone(&svc.sessions.get(&created.id).expect("session").session);
            mark_member_runtime_ready(&session, &worker.slot_id);
            let coord = session.work_coordinator();

            let _held_lease = match case {
                "foreground_queue" => {
                    let lease = coord
                        .acquire_enqueue(EnqueueRequest {
                            slot_id: worker.slot_id.clone(),
                            role: TeamRunTargetRole::Teammate,
                            source: WorkSource::UserMessage,
                            binding: CausalBinding::Background,
                        })
                        .unwrap();
                    coord.commit_enqueue(&lease, Some("msg-fg".into())).unwrap();
                    None
                }
                "control_queue" => {
                    let lease = coord
                        .acquire_enqueue(EnqueueRequest {
                            slot_id: worker.slot_id.clone(),
                            role: TeamRunTargetRole::Teammate,
                            source: WorkSource::McpShutdownRequest,
                            binding: CausalBinding::Background,
                        })
                        .unwrap();
                    coord.commit_enqueue(&lease, Some("msg-ctrl".into())).unwrap();
                    None
                }
                "directed_queue" => {
                    let lease = coord
                        .acquire_enqueue(EnqueueRequest {
                            slot_id: worker.slot_id.clone(),
                            role: TeamRunTargetRole::Teammate,
                            source: WorkSource::McpSendMessage,
                            binding: CausalBinding::Background,
                        })
                        .unwrap();
                    coord.commit_enqueue(&lease, Some("msg-dir".into())).unwrap();
                    None
                }
                "background_pure_signal" => {
                    // Pure signal: NO mailbox row (`None`) and run-less `Background` binding
                    // (`current_active_run_id()` is `None`!), proving coordinator queue inspection
                    // catches pure signals that `team_run_manager` alone cannot see.
                    let lease = coord
                        .acquire_enqueue(EnqueueRequest {
                            slot_id: lead.slot_id.clone(),
                            role: TeamRunTargetRole::Lead,
                            source: WorkSource::IdleNotification,
                            binding: CausalBinding::Background,
                        })
                        .unwrap();
                    coord.commit_enqueue(&lease, None).unwrap();
                    assert!(
                        session.team_run_manager().current_active_run_id().is_none(),
                        "precondition: pure background signal has no active team_run_id"
                    );
                    None
                }
                "pending_enqueue_lease" => Some(
                    coord
                        .acquire_enqueue(EnqueueRequest {
                            slot_id: lead.slot_id.clone(),
                            role: TeamRunTargetRole::Lead,
                            source: WorkSource::UserMessage,
                            binding: CausalBinding::Background,
                        })
                        .unwrap(),
                ),
                "settling_batch" => {
                    let lease = coord
                        .acquire_enqueue(EnqueueRequest {
                            slot_id: worker.slot_id.clone(),
                            role: TeamRunTargetRole::Teammate,
                            source: WorkSource::UserMessage,
                            binding: CausalBinding::Background,
                        })
                        .unwrap();
                    coord.commit_enqueue(&lease, Some("settling-mail".into())).unwrap();
                    let ReconcileDecision::Claim(batch) = coord.next(&worker.slot_id) else {
                        panic!("a real delivery batch must be claimed");
                    };
                    let _settlement = coord.complete_batch_for_settlement(&batch);
                    assert!(matches!(
                        svc.reset_agent_context("user-test", &created.id, &worker.slot_id, Default::default())
                            .await,
                        Err(TeamError::MemberBusy { .. }),
                    ));
                    None
                }
                "pending_handoff_first_turn" => {
                    let file = Arc::new(
                        aionui_ai_agent::handoff_guard::verify_handoff_file(
                            &handoff_path,
                            aionui_ai_agent::handoff_guard::HandoffPathScope::ConversationWorkspace(
                                handoff_root.path(),
                            ),
                        )
                        .unwrap(),
                    );
                    coord
                        .begin_context_reset(
                            &worker.slot_id,
                            TeamRunTargetRole::Teammate,
                            &ContextResetGate {
                                resume_paused: false,
                                request_id: "idle-test-handoff".into(),
                                handoff: Some(file),
                                _anchor_pin: None,
                            },
                            false,
                        )
                        .unwrap();
                    None
                }
                _ => unreachable!(),
            };

            let unhandled = svc
                .cleanup_idle_team_runtime_tasks(
                    vec![lead.conversation_id.clone(), worker.conversation_id.clone()],
                    &ActiveLeaseRegistry::new(),
                    300_000,
                )
                .await;

            assert!(unhandled.is_empty(), "case={case}");
            assert_eq!(
                svc.session_count_for_test(),
                1,
                "case={case}: idle cleanup must abort and keep session alive"
            );
            assert!(
                task_manager.kills().is_empty(),
                "case={case}: no member process may be killed"
            );
        }
    }

    #[tokio::test]
    async fn incoming_message_racing_idle_cleanup_is_never_dropped_and_preserves_new_generation() {
        use tokio::sync::Notify;

        struct SafeGatedTaskManager {
            tasks: Mutex<HashMap<String, AgentInstance>>,
            kill_entered: Arc<Notify>,
            release_kill: Arc<Notify>,
            gate_next_idle_kill: std::sync::atomic::AtomicBool,
            events: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl IWorkerTaskManager for SafeGatedTaskManager {
            fn get_task(&self, conversation_id: &str) -> Option<AgentInstance> {
                self.tasks.lock().unwrap().get(conversation_id).cloned()
            }

            async fn get_or_build_task(
                &self,
                conversation_id: &str,
                _options: BuildTaskOptions,
            ) -> Result<AgentInstance, AgentError> {
                let inst = AgentInstance::Mock(Arc::new(
                    ModeSettingAgent::accepts_mode(conversation_id).with_agent_type(AgentType::Antigravity),
                ));
                self.tasks
                    .lock()
                    .unwrap()
                    .insert(conversation_id.to_owned(), inst.clone());
                Ok(inst)
            }

            fn kill(&self, conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
                self.tasks.lock().unwrap().remove(conversation_id);
                Ok(())
            }

            fn kill_and_wait(
                &self,
                conversation_id: &str,
                reason: Option<AgentKillReason>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                self.tasks.lock().unwrap().remove(conversation_id);
                let events = Arc::clone(&self.events);
                let cid = conversation_id.to_owned();
                if matches!(reason, Some(AgentKillReason::IdleTimeout)) {
                    if self
                        .gate_next_idle_kill
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                    {
                        let entered = Arc::clone(&self.kill_entered);
                        let release = Arc::clone(&self.release_kill);
                        return Box::pin(async move {
                            events.lock().unwrap().push(format!("idle_kill_start:{cid}"));
                            entered.notify_waiters();
                            release.notified().await;
                            events.lock().unwrap().push(format!("idle_kill_done:{cid}"));
                        });
                    }
                    events.lock().unwrap().push(format!("idle_kill_done:{cid}"));
                } else if matches!(reason, Some(AgentKillReason::TeamMcpRebuild)) {
                    events.lock().unwrap().push(format!("g2_rebuild_kill:{cid}"));
                }
                Box::pin(std::future::ready(()))
            }

            async fn clear(&self) {
                self.tasks.lock().unwrap().clear();
            }

            fn active_count(&self) -> usize {
                self.tasks.lock().unwrap().len()
            }

            fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
                Vec::new()
            }
        }

        let kill_entered = Arc::new(Notify::new());
        let release_kill = Arc::new(Notify::new());
        let events = Arc::new(Mutex::new(Vec::new()));
        let tm = Arc::new(SafeGatedTaskManager {
            tasks: Mutex::new(HashMap::new()),
            kill_entered: Arc::clone(&kill_entered),
            release_kill: Arc::clone(&release_kill),
            gate_next_idle_kill: std::sync::atomic::AtomicBool::new(true),
            events: Arc::clone(&events),
        });

        let (svc, repo, _tm_dyn, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(tm.clone());
        let created = svc
            .create_team("user-test", two_agent_team_request("Idle Race Incoming Message"))
            .await
            .unwrap();
        let lead = created.assistants.iter().find(|agent| agent.role == "lead").unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|agent| agent.role == "teammate")
            .unwrap();

        svc.ensure_session("user-test", &created.id).await.unwrap();
        events.lock().unwrap().clear();
        let gen_1 = svc.sessions.get(&created.id).unwrap().session.generation().to_owned();

        // Mark both runtimes idle past threshold.
        tm.tasks.lock().unwrap().insert(
            lead.conversation_id.clone(),
            AgentInstance::Mock(Arc::new(
                ModeSettingAgent::idle_finished(&lead.conversation_id).with_agent_type(AgentType::Antigravity),
            )),
        );
        tm.tasks.lock().unwrap().insert(
            worker.conversation_id.clone(),
            AgentInstance::Mock(Arc::new(
                ModeSettingAgent::idle_finished(&worker.conversation_id).with_agent_type(AgentType::Antigravity),
            )),
        );

        // Start idle cleanup in background; pause it mid-flight inside `kill_and_wait(IdleTimeout)`.
        let entered_waiter = kill_entered.notified();
        let svc_cleanup = Arc::clone(&svc);
        let lead_conv_cleanup = lead.conversation_id.clone();
        let cleanup_task = tokio::spawn(async move {
            svc_cleanup
                .cleanup_idle_team_runtime_tasks(vec![lead_conv_cleanup], &ActiveLeaseRegistry::new(), 300_000)
                .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), entered_waiter)
            .await
            .expect("idle cleanup entered kill_and_wait");

        // Concurrently send a user message while generation G1 teardown is in progress!
        let svc_send = Arc::clone(&svc);
        let team_id_send = created.id.clone();
        let send_task = tokio::spawn(async move {
            svc_send
                .send_message("user-test", &team_id_send, "incoming during idle reap", None)
                .await
        });
        tokio::task::yield_now().await;

        // Release G1 teardown; `send_message` must wait for G1 teardown to finish,
        // cold-start generation G2, persist the message in mailbox, and keep G2's
        // leader runtime alive!
        release_kill.notify_waiters();

        let unhandled = cleanup_task.await.unwrap();
        assert!(unhandled.is_empty());
        let ack = send_task
            .await
            .unwrap()
            .expect("concurrent send_message during idle cleanup must succeed without dropping message");

        let session_2 = Arc::clone(
            &svc.sessions
                .get(&created.id)
                .expect("new generation G2 must be active")
                .session,
        );
        let gen_2 = session_2.generation().to_owned();
        assert_ne!(gen_1, gen_2, "incoming message must start a fresh team generation G2");
        assert!(
            session_2.event_loops().has(&lead.slot_id),
            "G2's leader event loop must be attached and ready"
        );
        // Verify strict serialization: G1's `IdleTimeout` kills completed BEFORE G2's
        // leader `TeamMcpRebuild` attach began, so G1 idle cleanup NEVER touched G2!
        let recorded = events.lock().unwrap().clone();
        let last_idle_idx = recorded
            .iter()
            .rposition(|e| e.starts_with("idle_kill_done:"))
            .expect("G1 idle kills recorded");
        let first_g2_idx = recorded
            .iter()
            .position(|e| e.starts_with("g2_rebuild_kill:"))
            .expect("G2 leader attach recorded");
        assert!(
            last_idle_idx < first_g2_idx,
            "G1 idle_kill_done must complete strictly before G2 leader attach begins, got: {recorded:?}"
        );
        let unread_or_saved = repo.list_messages_by_team(&created.id, 100).await.unwrap();
        assert!(
            unread_or_saved
                .iter()
                .any(|m| m.id == ack.message_id && m.content.contains("incoming during idle reap")),
            "incoming message must be durably persisted in mailbox"
        );
    }

    #[tokio::test]
    async fn team_renew_active_lease_blocks_idle_cleanup_and_compensation_failure_is_not_retried() {
        // Part A (`Y01`): an enqueue rejection whose mailbox compensation ALSO failed
        // MUST NOT be classified as retryable `is_session_stopped_before_enqueue`,
        // preventing `TeamSessionService::send_message*` from writing a duplicate row.
        let retryable_stop = TeamError::InvalidRequest("Team session stopped for slot: lead-1".into());
        assert!(super::is_session_stopped_before_enqueue(&retryable_stop));
        let comp_failed = TeamError::InvalidRequest(
            "enqueue rejected (Team session stopped for slot: lead-1) and mailbox compensation failed: db busy".into(),
        );
        assert!(
            !super::is_session_stopped_before_enqueue(&comp_failed),
            "compensation failure must NOT trigger automatic duplicate-row retry (Y01)"
        );

        // Part B (`B11`): `renew_active_lease` shares `membership_lock` and
        // `ActiveLeaseRegistry::admission_lock` with `cleanup_idle_team_runtime_tasks`,
        // so renewing a team's lease prevents idle cleanup from sealing or killing members.
        let tm = Arc::new(MutableTaskManager::new());
        let (svc, _repo, _tm_dyn, _conv_repo, _broadcaster) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(tm.clone());
        let created = svc
            .create_team("user-test", single_agent_team_request("LeaseTeam"))
            .await
            .unwrap();
        let lead = created.assistants[0].clone();
        svc.ensure_session("user-test", &created.id).await.unwrap();
        tm.tasks.lock().unwrap().insert(
            lead.conversation_id.clone(),
            AgentInstance::Mock(Arc::new(
                ModeSettingAgent::idle_finished(&lead.conversation_id).with_agent_type(AgentType::Antigravity),
            )),
        );
        tm.reset_kills();

        let active_leases = ActiveLeaseRegistry::new();
        svc.renew_active_lease("user-test", &created.id, &active_leases)
            .await
            .unwrap();
        let unhandled = svc
            .cleanup_idle_team_runtime_tasks(vec![lead.conversation_id.clone()], &active_leases, 300_000)
            .await;
        assert!(unhandled.is_empty());
        assert!(
            svc.sessions.contains_key(&created.id),
            "renewed team lease must keep team session alive across idle cleanup (B11)"
        );
        assert!(
            tm.tasks.lock().unwrap().contains_key(&lead.conversation_id),
            "renewed team lease must prevent member kill (B11)"
        );
    }

    #[tokio::test]
    async fn team_idle_cleanup_rejects_late_background_work_and_surfaces_unconfirmed_teardown() {
        struct UnconfirmedIdleKillTaskManager {
            tasks: Mutex<HashMap<String, AgentInstance>>,
            fail_idle_kill_for: Mutex<Option<String>>,
        }

        #[async_trait::async_trait]
        impl IWorkerTaskManager for UnconfirmedIdleKillTaskManager {
            fn get_task(&self, conversation_id: &str) -> Option<AgentInstance> {
                self.tasks.lock().unwrap().get(conversation_id).cloned()
            }

            async fn get_or_build_task(
                &self,
                conversation_id: &str,
                _options: BuildTaskOptions,
            ) -> Result<AgentInstance, AgentError> {
                let inst = AgentInstance::Mock(Arc::new(
                    ModeSettingAgent::accepts_mode(conversation_id).with_agent_type(AgentType::Antigravity),
                ));
                self.tasks
                    .lock()
                    .unwrap()
                    .insert(conversation_id.to_owned(), inst.clone());
                Ok(inst)
            }

            fn kill(&self, conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
                self.tasks.lock().unwrap().remove(conversation_id);
                Ok(())
            }

            fn kill_and_wait(
                &self,
                conversation_id: &str,
                _reason: Option<AgentKillReason>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                self.tasks.lock().unwrap().remove(conversation_id);
                Box::pin(std::future::ready(()))
            }

            fn kill_and_wait_checked(
                &self,
                conversation_id: &str,
                reason: Option<AgentKillReason>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AgentError>> + Send>> {
                let should_fail = matches!(reason, Some(AgentKillReason::IdleTimeout))
                    && self.fail_idle_kill_for.lock().unwrap().as_deref() == Some(conversation_id);
                if should_fail {
                    return Box::pin(std::future::ready(Err(AgentError::internal(
                        "simulated unconfirmed Windows JobObject drain",
                    ))));
                }
                self.tasks.lock().unwrap().remove(conversation_id);
                Box::pin(std::future::ready(Ok(())))
            }

            async fn clear(&self) {
                self.tasks.lock().unwrap().clear();
            }

            fn active_count(&self) -> usize {
                self.tasks.lock().unwrap().len()
            }

            fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
                Vec::new()
            }
        }

        // Part A (`R09`): verify `IdleAdmissionGate` multi-member commit rejects a member
        // whose background task count turns positive after `try_claim_idle_stop`, and dropping
        // the aborted claim guards does not clear permanent revocation.
        let gate_lead = Arc::new(aionui_ai_agent::IdleAdmissionGate::new());
        let gate_worker = Arc::new(aionui_ai_agent::IdleAdmissionGate::new());
        let claim_lead = gate_lead.try_claim_idle_stop(|| true).expect("lead claimed");
        let claim_worker = gate_worker.try_claim_idle_stop(|| true).expect("worker claimed");
        // Late background task arrives on lead after claim:
        gate_lead.set_live_background_tasks(1);
        let mut claims = vec![claim_lead, claim_worker];
        assert!(
            !aionui_ai_agent::IdleStopClaimGuard::commit_all_if_valid(&mut claims, |_| true),
            "late background task on first member must abort whole-team commit_all_if_valid (R09)"
        );
        drop(claims);
        assert!(
            gate_worker.enter_send().is_some(),
            "aborted temporary claim must release worker admission cleanly"
        );

        // Part B (`R05`): unconfirmed member process exit during `cleanup_idle_team_runtime_tasks`
        // MUST NOT be swallowed as handled — it must be returned in `unhandled` so `idle_scanner` retries!
        let fail_tm = Arc::new(UnconfirmedIdleKillTaskManager {
            tasks: Mutex::new(HashMap::new()),
            fail_idle_kill_for: Mutex::new(None),
        });
        let (svc2, _repo2, _tm_dyn2, _conv_repo2, _broadcaster2) =
            setup_with_factory_metadata_team_repo_conversation_repo_broadcaster_and_task_manager(fail_tm.clone());
        let created2 = svc2
            .create_team("user-test", two_agent_team_request("R05 Unconfirmed Kill"))
            .await
            .unwrap();
        let lead2 = created2.assistants.iter().find(|a| a.role == "lead").unwrap().clone();
        let worker2 = created2
            .assistants
            .iter()
            .find(|a| a.role == "teammate")
            .unwrap()
            .clone();
        *fail_tm.fail_idle_kill_for.lock().unwrap() = Some(worker2.conversation_id.clone());
        svc2.ensure_session("user-test", &created2.id).await.unwrap();
        fail_tm.tasks.lock().unwrap().insert(
            lead2.conversation_id.clone(),
            AgentInstance::Mock(Arc::new(
                ModeSettingAgent::idle_finished(&lead2.conversation_id).with_agent_type(AgentType::Antigravity),
            )),
        );
        fail_tm.tasks.lock().unwrap().insert(
            worker2.conversation_id.clone(),
            AgentInstance::Mock(Arc::new(
                ModeSettingAgent::idle_finished(&worker2.conversation_id).with_agent_type(AgentType::Antigravity),
            )),
        );

        let unhandled = svc2
            .cleanup_idle_team_runtime_tasks(
                vec![lead2.conversation_id.clone(), worker2.conversation_id.clone()],
                &ActiveLeaseRegistry::new(),
                300_000,
            )
            .await;
        assert_eq!(
            unhandled,
            vec![worker2.conversation_id.clone()],
            "member whose kill_and_wait_checked failed must be returned as unhandled for idle_scanner retry (R05)"
        );
    }

    #[tokio::test]
    async fn reopen_retains_deferred_wake_ids_on_list_tasks_failure_and_flushes_after_recovery() {
        let (svc, repo, _tm, _conv_repo) = setup_with_factory_metadata_team_repo_and_conversation_repo();
        let created = svc
            .create_team("user-test", two_agent_team_request("B3 Deferred Retry"))
            .await
            .unwrap();
        let worker = created
            .assistants
            .iter()
            .find(|a| a.role == "teammate")
            .unwrap()
            .clone();

        // Seed an eligible deferred downstream task for worker and lock worker on t-orig.
        let now = now_ms();
        repo.push_task(aionui_db::models::TeamTaskRow {
            id: "t-deferred".into(),
            team_id: created.id.clone(),
            subject: "Deferred Downstream After Reopen".into(),
            description: None,
            status: "pending".into(),
            owner: Some(worker.slot_id.clone()),
            blocked_by: "[]".into(),
            blocks: "[]".into(),
            metadata: None,
            created_at: now,
            updated_at: now,
        });
        svc.lock_agent_after_module_completion("user-test", &created.id, &worker.slot_id, "t-orig", "Original Module")
            .await
            .unwrap();
        // Completing a [fix] task while already locked must NOT overwrite t-orig.
        let still_locked = svc
            .lock_agent_after_module_completion("user-test", &created.id, &worker.slot_id, "t-fix", "Fix Task")
            .await
            .unwrap();
        assert_eq!(
            still_locked.context_governance.completed_module_task_id.as_deref(),
            Some("t-orig")
        );
        svc.record_deferred_wake_task("user-test", &created.id, &worker.slot_id, "t-deferred")
            .await
            .unwrap();

        // Force `list_tasks` failure during reopen unlock: lock clears, but deferred task ID MUST be retained!
        repo.set_fail_task_lists(true);
        let unlocked = svc
            .unlock_agent_after_task_reopen("user-test", &created.id, &worker.slot_id)
            .await
            .unwrap();
        assert!(!unlocked.context_governance.awaiting_context_reset);

        let retained_team = svc.load_owned_team("user-test", &created.id).await.unwrap();
        let retained_worker = retained_team
            .agents
            .iter()
            .find(|a| a.slot_id == worker.slot_id)
            .unwrap();
        assert_eq!(
            retained_worker.context_governance.deferred_wake_task_ids,
            vec!["t-deferred".to_owned()],
            "list_tasks failure must not drop deferred_wake_task_ids"
        );
        assert!(
            repo.messages_snapshot().is_empty(),
            "no mailbox notice should exist while list_tasks failed"
        );

        // Once list_tasks recovers, dispatching deferred wakes delivers the mailbox notice and clears the pending ID.
        repo.set_fail_task_lists(false);
        let pending = retained_worker.context_governance.deferred_wake_task_ids.clone();
        svc.dispatch_deferred_task_wakes("user-test", &created.id, &worker.slot_id, None, &pending)
            .await;

        let flushed_team = svc.load_owned_team("user-test", &created.id).await.unwrap();
        let flushed_worker = flushed_team
            .agents
            .iter()
            .find(|a| a.slot_id == worker.slot_id)
            .unwrap();
        assert!(
            flushed_worker.context_governance.deferred_wake_task_ids.is_empty(),
            "settled deferred_wake_task_ids must be cleared after successful delivery"
        );
        assert!(
            repo.messages_snapshot()
                .iter()
                .any(|m| m.to_agent_id == worker.slot_id && m.content.contains("Deferred Downstream After Reopen")),
            "recovered dispatch must deliver deferred downstream task notice"
        );
    }
}
