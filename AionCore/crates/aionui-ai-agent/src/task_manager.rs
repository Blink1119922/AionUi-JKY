use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use aionui_common::{AgentKillReason, AgentType, ConversationStatus, OnConversationDelete, TimestampMs, now_ms};
use aionui_session::StartupCleanup;
use async_trait::async_trait;
use dashmap::DashMap;
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared, join_all};
use tokio::sync::OnceCell;
use tracing::{debug, info, warn};

use crate::active_lease::ActiveLeaseRegistry;
use crate::agent_task::AgentInstance;
use crate::error::AgentError;
use crate::runtime_token::RuntimeTokenService;
#[cfg(test)]
use crate::runtime_token::{RuntimeTokenScope, TEAM_RUNTIME_TOKEN_SESSION_GENERATION};
use crate::types::{AIONUI_RUNTIME_TOKEN_ENV, BuildTaskOptions, RuntimeCapabilities};

pub const DEFAULT_MAX_LEASED_IDLE_MS: TimestampMs = 30 * 60 * 1000;
pub const ENV_MAX_LEASED_IDLE_MS: &str = "AIONUI_MAX_LEASED_IDLE_MS";

pub fn resolve_max_leased_idle_ms(raw: Option<&str>) -> TimestampMs {
    raw.and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|&value| value > 0)
        .unwrap_or(DEFAULT_MAX_LEASED_IDLE_MS)
}

pub fn max_leased_idle_ms_from_env() -> TimestampMs {
    resolve_max_leased_idle_ms(std::env::var(ENV_MAX_LEASED_IDLE_MS).ok().as_deref())
}

/// Factory function that creates an [`AgentInstance`] from build options.
///
/// Async so the factory can do real I/O (spawn a CLI process, negotiate the
/// ACP initialize handshake, etc.) without needing to `block_on` inside the
/// `IWorkerTaskManager` call site. Returning `BoxFuture` keeps the trait
/// object-safe for DI.
pub type AgentFactory =
    Arc<dyn Fn(BuildTaskOptions) -> BoxFuture<'static, Result<AgentInstance, AgentError>> + Send + Sync>;

/// Manages the lifecycle of active Agent tasks.
///
/// Each conversation has at most one active task (keyed by conversation ID).
/// The trait is object-safe for dependency injection.
pub type CheckedTaskTeardown = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AgentError>> + Send>>;

#[async_trait]
pub trait IWorkerTaskManager: Send + Sync {
    /// Get an existing task by conversation ID.
    fn get_task(&self, conversation_id: &str) -> Option<AgentInstance>;

    /// Get an existing task or build a new one if none exists.
    ///
    /// Concurrent callers with the same `conversation_id` block on a shared
    /// [`OnceCell`] so the factory runs at most once per conversation —
    /// avoiding the race where two concurrent HTTP requests (e.g.
    /// `/messages` + `/runtime/ensure`) would each spawn their own CLI process and
    /// ACP connection, with one of them leaking.
    async fn get_or_build_task(
        &self,
        conversation_id: &str,
        options: BuildTaskOptions,
    ) -> Result<AgentInstance, AgentError>;

    /// Kill and remove a task.
    fn kill(&self, conversation_id: &str, reason: Option<AgentKillReason>) -> Result<(), AgentError>;

    /// Kill a task and return a future that resolves when the process has terminated.
    fn kill_and_wait(
        &self,
        conversation_id: &str,
        reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

    /// Checked teardown (`B07`): returns `Err` when the underlying OS process /
    /// JobObject termination could not be verified, blocking subsequent `G2`
    /// creation until teardown succeeds.
    fn kill_and_wait_checked(
        &self,
        conversation_id: &str,
        reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AgentError>> + Send>> {
        let wait = self.kill_and_wait(conversation_id, reason);
        Box::pin(async move {
            wait.await;
            Ok(())
        })
    }

    /// Claim teardown only for the exact task that reported the failure.
    fn kill_matching_task_and_wait(
        &self,
        conversation_id: &str,
        expected: &AgentInstance,
        reason: Option<AgentKillReason>,
    ) -> Option<CheckedTaskTeardown> {
        self.get_task(conversation_id)
            .filter(|current| current.is_same_task(expected))
            .map(|_| self.kill_and_wait_checked(conversation_id, reason))
    }

    /// Kill, remove, and wait for all active tasks to stop.
    async fn clear(&self);

    /// Number of active tasks (useful for diagnostics).
    fn active_count(&self) -> usize;

    /// Conversation IDs for active tasks, used by callers that need to apply
    /// owner-aware filtering outside the task manager.
    fn active_conversation_ids(&self) -> Vec<String> {
        Vec::new()
    }

    /// Return true if at least one active task matches the quota provider.
    fn has_active_provider_tasks(&self, _provider: &str) -> bool {
        false
    }

    /// Return matching active conversation IDs that are running or have live background work.
    fn list_in_flight_by_provider(&self, _provider: &str) -> Vec<String> {
        Vec::new()
    }

    /// Invalidate matching leases and reap each task at its next safe idle point.
    /// Returns `(reaped_immediately, marked_reap_on_turn_end)`.
    fn reap_by_provider(
        &self,
        _provider: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (usize, usize)> + Send>> {
        Box::pin(std::future::ready((0, 0)))
    }

    /// Reap tasks with a known birth identity different from the current provider identity.
    fn reap_by_provider_if_fingerprint_mismatch(
        &self,
        _provider: &str,
        _current_fingerprint: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (usize, usize)> + Send>> {
        Box::pin(std::future::ready((0, 0)))
    }

    /// Collect warm or finished ACP and Antigravity tasks eligible for idle cleanup.
    /// A live background task protects the runtime. Foreground leases protect it up
    /// to the configured cap. A provider reap mark bypasses timing and lease checks.
    fn collect_idle(&self, idle_threshold_ms: TimestampMs) -> Vec<String>;

    /// Idle time past which a foreground lease no longer protects a task.
    fn max_leased_idle_ms(&self) -> TimestampMs {
        DEFAULT_MAX_LEASED_IDLE_MS
    }

    /// Atomically re-verify under the task-map shard lock that `conversation_id`
    /// STILL satisfies the idle-reap predicates, including background work,
    /// pending settlement, and the applicable timing and lease checks,
    /// at the instant of removal (`🔴 #9`), and if so, await full teardown (`🔴 #8`).
    fn kill_if_still_idle(
        &self,
        conversation_id: &str,
        idle_threshold_ms: TimestampMs,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
        let _ = idle_threshold_ms;
        let wait = self.kill_and_wait(conversation_id, Some(AgentKillReason::IdleTimeout));
        Box::pin(async move {
            wait.await;
            true
        })
    }
}

#[derive(Clone)]
struct ManagedAgentTask {
    agent: AgentInstance,
    runtime_capabilities: RuntimeCapabilities,
}

#[derive(Default)]
struct SlotBuildState {
    revoked: bool,
    active_builders: usize,
    teardown_wait: Option<SharedTeardownResult>,
}

/// Per-generation task slot (`R07`): pairs the [`OnceCell`] with a synchronous
/// revocation latch + active-builder count so teardown waits for every admitted
/// builder to drain and no pre-empted builder can ever spawn `G1` after its
/// `Terminating` entry leaves `entries`.
struct GenerationSlot {
    cell: OnceCell<ManagedAgentTask>,
    /// Generation-scoped marker also used by backends without task-local reap hooks.
    reap_on_turn_end: AtomicBool,
    build_state: std::sync::Mutex<SlotBuildState>,
    build_done: tokio::sync::Notify,
    startup: Arc<StartupCleanup>,
}

struct BuildPermit {
    slot: Arc<GenerationSlot>,
}

impl Drop for BuildPermit {
    fn drop(&mut self) {
        let drained = {
            let mut guard = self.slot.build_state.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_builders = guard.active_builders.saturating_sub(1);
            guard.active_builders == 0
        };
        if drained {
            self.slot.build_done.notify_waiters();
        }
    }
}

impl GenerationSlot {
    fn new() -> Self {
        Self {
            cell: OnceCell::new(),
            reap_on_turn_end: AtomicBool::new(false),
            build_state: std::sync::Mutex::new(SlotBuildState::default()),
            build_done: tokio::sync::Notify::new(),
            startup: Arc::default(),
        }
    }

    #[cfg(test)]
    fn with_managed_for_test(managed: ManagedAgentTask) -> Self {
        let cell = OnceCell::new();
        let _ = cell.set(managed);
        Self {
            cell,
            reap_on_turn_end: AtomicBool::new(false),
            build_state: std::sync::Mutex::new(SlotBuildState::default()),
            build_done: tokio::sync::Notify::new(),
            startup: Arc::default(),
        }
    }

    #[cfg(test)]
    fn empty_for_test() -> Self {
        Self::new()
    }

    fn get(&self) -> Option<&ManagedAgentTask> {
        self.cell.get()
    }

    fn try_acquire_build_permit(self: &Arc<Self>) -> Option<BuildPermit> {
        let mut guard = self.build_state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.revoked {
            return None;
        }
        guard.active_builders = guard.active_builders.saturating_add(1);
        Some(BuildPermit { slot: Arc::clone(self) })
    }

    fn revoke_with_wait(&self, wait: SharedTeardownResult) {
        {
            let mut guard = self.build_state.lock().unwrap_or_else(|e| e.into_inner());
            guard.revoked = true;
            guard.teardown_wait = Some(wait);
        }
        self.build_done.notify_waiters();
    }

    fn is_revoked(&self) -> bool {
        self.build_state.lock().unwrap_or_else(|e| e.into_inner()).revoked
    }

    async fn wait_revoked(&self) {
        loop {
            let changed = self.build_done.notified();
            if self.is_revoked() {
                return;
            }
            changed.await;
        }
    }

    fn revoked_teardown_wait(&self) -> Option<SharedTeardownResult> {
        let guard = self.build_state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.revoked {
            guard.teardown_wait.clone()
        } else {
            None
        }
    }

    async fn wait_builders_drained(&self) {
        loop {
            let notified = self.build_done.notified();
            {
                let guard = self.build_state.lock().unwrap_or_else(|e| e.into_inner());
                if guard.active_builders == 0 {
                    return;
                }
            }
            notified.await;
        }
    }
}

type TaskSlot = Arc<GenerationSlot>;

fn retain_failed_startup(entries: &DashMap<String, LifecycleEntry>, id: &str, slot: &TaskSlot, error: &str) {
    if let dashmap::mapref::entry::Entry::Occupied(mut entry) = entries.entry(id.to_owned())
        && matches!(entry.get(), LifecycleEntry::Active { slot: current } if Arc::ptr_eq(current, slot))
    {
        slot.build_state.lock().unwrap_or_else(|e| e.into_inner()).revoked = true;
        slot.build_done.notify_waiters();
        entry.insert(LifecycleEntry::TeardownUnconfirmed {
            slot: Arc::clone(slot),
            last_error: error.to_owned(),
        });
    }
}

type SharedTeardownResult = Shared<BoxFuture<'static, Result<(), String>>>;

fn checked_teardown(conversation_id: &str, shared: SharedTeardownResult) -> CheckedTaskTeardown {
    let cid = conversation_id.to_owned();
    Box::pin(async move {
        shared.await.map_err(|error| {
            AgentError::bad_gateway(format!(
                "runtime teardown for {cid} failed to confirm process exit: {error}"
            ))
        })
    })
}

/// Wrap `done_rx` so an unexpectedly dropped/aborted background teardown task
/// surfaces an explicit unconfirmed-exit `Err` instead of `Ok(())` (`R08`).
fn make_shared_teardown_result(done_rx: tokio::sync::oneshot::Receiver<Result<(), String>>) -> SharedTeardownResult {
    async move {
        match done_rx.await {
            Ok(res) => res,
            Err(_) => Err("teardown background task aborted before confirming process exit".to_owned()),
        }
    }
    .boxed()
    .shared()
}

/// RAII supervisor for an installed `LifecycleEntry::Terminating` (`R08`):
/// guarantees that even if the spawned teardown task panics or is aborted during
/// runtime shutdown before reaching normal completion, the map entry transitions
/// out of `Terminating` into retryable `TeardownUnconfirmed` and notifies waiters
/// with `Err` rather than stranding `Terminating` or reporting false success.
struct TeardownCompletionGuard {
    entries_map: Arc<DashMap<String, LifecycleEntry>>,
    id: String,
    slot: TaskSlot,
    teardown_seq: u64,
    done_tx: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

impl TeardownCompletionGuard {
    fn finish(mut self, outcome: Result<(), String>) {
        match &outcome {
            Ok(()) => {
                self.entries_map.remove_if(&self.id, |_, entry| {
                    matches!(entry, LifecycleEntry::Terminating { teardown_seq: s, .. } if *s == self.teardown_seq)
                });
            }
            Err(err_msg) => {
                if let dashmap::mapref::entry::Entry::Occupied(mut occ) = self.entries_map.entry(self.id.clone())
                    && matches!(occ.get(), LifecycleEntry::Terminating { teardown_seq: s, .. } if *s == self.teardown_seq)
                {
                    occ.insert(LifecycleEntry::TeardownUnconfirmed {
                        slot: Arc::clone(&self.slot),
                        last_error: err_msg.clone(),
                    });
                }
            }
        }
        if let Some(tx) = self.done_tx.take() {
            let _ = tx.send(outcome);
        }
    }
}

impl Drop for TeardownCompletionGuard {
    fn drop(&mut self) {
        let Some(tx) = self.done_tx.take() else {
            return;
        };
        let err_msg = "teardown background task aborted unexpectedly before confirming process exit".to_owned();
        if let dashmap::mapref::entry::Entry::Occupied(mut occ) = self.entries_map.entry(self.id.clone())
            && matches!(occ.get(), LifecycleEntry::Terminating { teardown_seq: s, .. } if *s == self.teardown_seq)
        {
            occ.insert(LifecycleEntry::TeardownUnconfirmed {
                slot: Arc::clone(&self.slot),
                last_error: err_msg.clone(),
            });
        }
        let _ = tx.send(Err(err_msg));
    }
}

static NEXT_TEARDOWN_SEQ: AtomicU64 = AtomicU64::new(1);

/// Single per-conversation lifecycle state (`B07` + `B09` + `B10` + `B11`).
///
/// Storing `Active`, `Terminating`, and `TeardownUnconfirmed` inside ONE
/// `DashMap<String, LifecycleEntry>` eliminates the two-map race window (`B09`),
/// installs `Terminating` BEFORE `rt.spawn` (`B10`), and blocks `G2` creation
/// while retaining the unkilled `TaskSlot` when OS termination fails (`B07`).
enum LifecycleEntry {
    Active {
        slot: TaskSlot,
    },
    Terminating {
        slot: TaskSlot,
        teardown_seq: u64,
        wait: SharedTeardownResult,
    },
    TeardownUnconfirmed {
        slot: TaskSlot,
        #[allow(dead_code)]
        last_error: String,
    },
}

/// Default implementation of [`IWorkerTaskManager`] using a concurrent hash map.
#[derive(Clone)]
pub struct WorkerTaskManagerImpl {
    entries: Arc<DashMap<String, LifecycleEntry>>,
    factory: AgentFactory,
    active_leases: Arc<ActiveLeaseRegistry>,
    runtime_token_service: Option<Arc<RuntimeTokenService>>,
    max_leased_idle_ms_override: Option<TimestampMs>,
}

impl WorkerTaskManagerImpl {
    pub fn new(factory: AgentFactory) -> Self {
        Self::new_with_active_leases(factory, Arc::new(ActiveLeaseRegistry::new()))
    }

    pub fn new_with_active_leases(factory: AgentFactory, active_leases: Arc<ActiveLeaseRegistry>) -> Self {
        Self {
            entries: Arc::new(DashMap::new()),
            factory,
            active_leases,
            runtime_token_service: None,
            max_leased_idle_ms_override: None,
        }
    }

    #[cfg(test)]
    fn with_max_leased_idle_ms_for_test(mut self, max_leased_idle_ms: TimestampMs) -> Self {
        self.max_leased_idle_ms_override = Some(max_leased_idle_ms);
        self
    }

    pub fn with_runtime_token_service(mut self, runtime_token_service: Arc<RuntimeTokenService>) -> Self {
        self.runtime_token_service = Some(runtime_token_service);
        self
    }

    #[cfg(test)]
    fn insert_slot_for_test(&self, conversation_id: &str, slot: TaskSlot) {
        self.entries
            .insert(conversation_id.to_owned(), LifecycleEntry::Active { slot });
    }

    /// Look up a fully-initialised active instance by conversation id.
    fn initialised_instance(&self, conversation_id: &str) -> Option<AgentInstance> {
        self.entries.get(conversation_id).and_then(|entry| match entry.value() {
            LifecycleEntry::Active { slot } => slot.get().map(|managed| managed.agent.clone()),
            LifecycleEntry::Terminating { .. } | LifecycleEntry::TeardownUnconfirmed { .. } => None,
        })
    }

    fn invalidate_runtime_tokens(&self, conversation_id: &str) {
        if let Some(service) = &self.runtime_token_service {
            service.invalidate_conversation_id(conversation_id);
        }
    }

    fn refresh_runtime_token_for_new_task(&self, options: &mut BuildTaskOptions) {
        let Some(service) = &self.runtime_token_service else {
            return;
        };
        let issue = service.issue_for_runtime(
            &options.context.conversation.user_id,
            &options.context.conversation.conversation_id,
            options.context.team.as_ref().map(|team| team.team_id.as_str()),
        );
        options
            .context
            .runtime_env
            .retain(|(key, _)| key != AIONUI_RUNTIME_TOKEN_ENV);
        if let Some(issue) = issue {
            options
                .context
                .runtime_env
                .push((AIONUI_RUNTIME_TOKEN_ENV.to_owned(), issue.token));
        }
    }

    fn effective_max_leased_idle_ms(&self) -> TimestampMs {
        self.max_leased_idle_ms_override
            .unwrap_or_else(max_leased_idle_ms_from_env)
    }

    fn is_agent_idle_eligible(
        &self,
        conversation_id: &str,
        agent: &AgentInstance,
        now: TimestampMs,
        idle_threshold_ms: TimestampMs,
        slot_marked: bool,
    ) -> bool {
        let status = agent.status();
        if !matches!(agent.agent_type(), AgentType::Acp | AgentType::Antigravity)
            || !matches!(status, None | Some(ConversationStatus::Finished))
        {
            return false;
        }

        let idle_ms = now.saturating_sub(agent.last_activity_at());
        let marked = slot_marked || agent.reap_on_turn_end();
        if !marked && (idle_ms < 0 || (idle_threshold_ms > 0 && idle_ms <= idle_threshold_ms)) {
            return false;
        }

        let live_background_tasks = agent.live_background_tasks();
        if live_background_tasks > 0 {
            info!(
                conversation_id,
                ?status,
                idle_ms,
                live_background_tasks,
                reason = %"LiveBackgroundTask",
                "Idle scan: live background task protects idle agent"
            );
            return false;
        }
        if agent.idle_reap_work_pending() {
            return false;
        }
        if marked {
            return true;
        }

        if let Some(expires_at) = self.active_leases.active_until(conversation_id) {
            let max_leased_idle_ms = self.effective_max_leased_idle_ms();
            if idle_ms <= max_leased_idle_ms {
                debug!(
                    conversation_id,
                    ?status,
                    idle_ms,
                    lease_expires_in_ms = expires_at.saturating_sub(now),
                    reason = %"ActiveLease",
                    "Idle scan: active lease protects idle agent"
                );
                return false;
            }
            info!(
                conversation_id,
                idle_ms,
                max_leased_idle_ms,
                reason = %"MaxLeasedIdleExceeded",
                "Idle cleanup: foreground lease exceeded the idle cap"
            );
        }
        true
    }

    fn active_provider_tasks<'a>(&'a self, provider: &'a str) -> impl Iterator<Item = (String, AgentInstance)> + 'a {
        let provider = provider.trim();
        self.entries.iter().filter_map(move |entry| {
            let LifecycleEntry::Active { slot } = entry.value() else {
                return None;
            };
            let agent = &slot.get()?.agent;
            agent
                .runtime_provider_label()
                .is_some_and(|label| label.eq_ignore_ascii_case(provider))
                .then(|| (entry.key().clone(), agent.clone()))
        })
    }

    fn mark_provider_reap(&self, conversation_id: &str, expected: &AgentInstance) -> Option<(TaskSlot, bool)> {
        let mut marked = None;
        self.active_leases.invalidate_if(conversation_id, || {
            let Some(entry) = self.entries.get(conversation_id) else {
                return false;
            };
            let LifecycleEntry::Active { slot } = entry.value() else {
                return false;
            };
            let Some(managed) = slot.get() else {
                return false;
            };
            if !managed.agent.is_same_task(expected) {
                return false;
            }
            let already_marked = slot.reap_on_turn_end.swap(true, Ordering::AcqRel);
            managed.agent.mark_reap_on_turn_end();
            marked = Some((Arc::clone(slot), already_marked));
            true
        });
        marked
    }

    fn observe_session_identity_reap(&self, conversation_id: &str, slot: &TaskSlot, agent: &AgentInstance) {
        let AgentInstance::Session(task) = agent else {
            return;
        };

        let Self {
            entries,
            factory,
            active_leases,
            runtime_token_service,
            max_leased_idle_ms_override,
        } = self.clone();
        let entries = Arc::downgrade(&entries);
        let slot = Arc::downgrade(slot);
        let conversation_id = conversation_id.to_owned();
        let runtime = tokio::runtime::Handle::current();
        task.observe_identity_reap(move || {
            runtime.spawn(async move {
                let (Some(entries), Some(slot)) = (entries.upgrade(), slot.upgrade()) else {
                    return;
                };
                let Some(managed) = slot.get() else {
                    return;
                };
                let expected = managed.agent.clone();
                let manager = Self {
                    entries,
                    factory,
                    active_leases,
                    runtime_token_service,
                    max_leased_idle_ms_override,
                };
                if let Some((slot, false)) = manager.mark_provider_reap(&conversation_id, &expected) {
                    manager.observe_provider_reap(conversation_id, expected, slot);
                }
            });
        });
    }

    fn observe_provider_reap(&self, conversation_id: String, expected: AgentInstance, slot: TaskSlot) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if !matches!(expected.agent_type(), AgentType::Acp | AgentType::Antigravity) {
            return;
        }
        let manager = self.clone();
        runtime.spawn(async move {
            loop {
                if let Some(ready) = expected.wait_reap_ready() {
                    tokio::select! {
                        () = slot.wait_revoked() => return,
                        () = ready => {}
                    }
                }
                if !manager
                    .initialised_instance(&conversation_id)
                    .is_some_and(|current| current.is_same_task(&expected))
                {
                    return;
                }
                if manager
                    .kill_if_still_idle_inner(&conversation_id, 0, Some(&expected))
                    .await
                {
                    return;
                }
                // Legacy ACP has no readiness notification. A session seal can also
                // encounter a concurrent B11 claim, so retry while the slot is active.
                tokio::select! {
                    () = slot.wait_revoked() => return,
                    () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                }
            }
        });
    }

    fn reap_provider_targets(
        &self,
        targets: Vec<(String, AgentInstance)>,
        count_existing_marks: bool,
    ) -> BoxFuture<'static, (usize, usize)> {
        let manager = self.clone();
        Box::pin(async move {
            let outcomes = join_all(targets.into_iter().map(|(id, agent)| {
                let manager = &manager;
                async move {
                    let Some((slot, already_marked)) = manager.mark_provider_reap(&id, &agent) else {
                        return (0, 0);
                    };
                    if matches!(agent.status(), None | Some(ConversationStatus::Finished))
                        && agent.live_background_tasks() == 0
                        && manager.kill_if_still_idle_inner(&id, 0, Some(&agent)).await
                    {
                        return (1, 0);
                    }
                    if slot.is_revoked() {
                        return (0, 0);
                    }
                    if !already_marked {
                        manager.observe_provider_reap(id, agent, slot);
                    }
                    (0, usize::from(!already_marked || count_existing_marks))
                }
            }))
            .await;
            outcomes
                .into_iter()
                .fold((0, 0), |(reaped, marked), (now, later)| (reaped + now, marked + later))
        })
    }

    /// Spawn an uncancellable teardown task for `slot` AFTER `LifecycleEntry::Terminating`
    /// and `slot.revoke()` have ALREADY been installed inside the shard lock (`B09` + `B10` + `R07` + `R08`).
    fn spawn_installed_teardown(
        &self,
        id: String,
        slot: TaskSlot,
        teardown_seq: u64,
        reason: Option<AgentKillReason>,
        done_tx: tokio::sync::oneshot::Sender<Result<(), String>>,
        retry_startup: bool,
    ) {
        let id_for_log = id.clone();
        let guard = TeardownCompletionGuard {
            entries_map: Arc::clone(&self.entries),
            id,
            slot,
            teardown_seq,
            done_tx: Some(done_tx),
        };
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                // `R07`: wait for every pre-revocation `BuildPermit` holder to finish
                // (or abort before `factory`) before inspecting `guard.slot.get()` or
                // removing the `Terminating` entry from `entries_map`.
                guard.slot.wait_builders_drained().await;
                let outcome: Result<(), String> = if let Some(managed) = guard.slot.get() {
                    managed.agent.clone().kill_and_wait_checked(reason).await
                } else if guard.slot.startup.has_process() {
                    guard.slot.startup.confirm_termination(retry_startup).await
                } else {
                    debug!(
                        conversation_id = %id_for_log,
                        ?reason,
                        "Kill completed after revoked build permits drained without initializing runtime"
                    );
                    Ok(())
                };
                guard.finish(outcome);
            });
        } else {
            // Pure synchronous unit test without Tokio runtime.
            let active_builders = guard
                .slot
                .build_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_builders;
            let res = if active_builders > 0 {
                Err("cannot confirm synchronous teardown while an async build permit is still active".to_owned())
            } else if let Some(managed) = guard.slot.get() {
                managed.agent.kill(reason).map_err(|e| e.to_string())
            } else if guard.slot.startup.has_process() {
                Err("tokio runtime unavailable to confirm startup process exit".into())
            } else {
                Ok(())
            };
            guard.finish(res);
        }
    }

    /// Atomically transition `Active` / `TeardownUnconfirmed` -> `Terminating` inside
    /// a single `DashMap` shard write lock (`B09` + `B10` + `R07` + `R08`), returning
    /// the shared teardown future if a task existed or was already terminating.
    fn begin_teardown(
        &self,
        conversation_id: &str,
        reason: Option<AgentKillReason>,
        log_awaitable: bool,
        expected: Option<&AgentInstance>,
    ) -> Option<SharedTeardownResult> {
        let (slot, teardown_seq, done_tx, shared, retry_startup) = match self.entries.entry(conversation_id.to_owned())
        {
            dashmap::mapref::entry::Entry::Vacant(_) => return None,
            dashmap::mapref::entry::Entry::Occupied(mut occ) => match occ.get() {
                LifecycleEntry::Terminating { slot, wait, .. } => {
                    return expected
                        .is_none_or(|task| slot.get().is_some_and(|m| m.agent.is_same_task(task)))
                        .then(|| wait.clone());
                }
                LifecycleEntry::Active { slot } | LifecycleEntry::TeardownUnconfirmed { slot, .. } => {
                    if expected
                        .is_some_and(|expected| !slot.get().is_some_and(|managed| managed.agent.is_same_task(expected)))
                    {
                        return None;
                    }
                    let slot = slot.clone();
                    let retry_startup = matches!(occ.get(), LifecycleEntry::TeardownUnconfirmed { .. });
                    let teardown_seq = NEXT_TEARDOWN_SEQ.fetch_add(1, Ordering::Relaxed);
                    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
                    let shared = make_shared_teardown_result(done_rx);
                    slot.revoke_with_wait(shared.clone());
                    occ.insert(LifecycleEntry::Terminating {
                        slot: slot.clone(),
                        teardown_seq,
                        wait: shared.clone(),
                    });
                    (slot, teardown_seq, done_tx, shared, retry_startup)
                }
            },
        };
        self.invalidate_runtime_tokens(conversation_id);
        let agent_type = slot.get().map(|managed| managed.agent.agent_type());
        if matches!(reason, Some(AgentKillReason::IdleTimeout)) {
            info!(
                conversation_id = %conversation_id,
                ?agent_type,
                reason = %"IdleTimeout",
                "Idle kill: task removed from manager"
            );
        } else if log_awaitable {
            info!(conversation_id = %conversation_id, ?reason, "Killing agent task (awaitable)");
        } else {
            info!(conversation_id = %conversation_id, ?reason, "Killing agent task");
        }
        self.spawn_installed_teardown(
            conversation_id.to_owned(),
            slot,
            teardown_seq,
            reason,
            done_tx,
            retry_startup,
        );
        Some(shared)
    }

    fn kill_if_still_idle_inner(
        &self,
        conversation_id: &str,
        idle_threshold_ms: TimestampMs,
        expected: Option<&AgentInstance>,
    ) -> BoxFuture<'static, bool> {
        // B11 + R08 lock order: lease admission -> task map -> idle gate.
        let claimed = {
            let _lease_guard = self.active_leases.lock_for_idle_recheck();
            match self.entries.entry(conversation_id.to_owned()) {
                dashmap::mapref::entry::Entry::Vacant(_) => None,
                dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                    let slot = match occ.get() {
                        LifecycleEntry::Active { slot } => {
                            let Some(managed) = slot.get() else {
                                return Box::pin(std::future::ready(false));
                            };
                            if expected.is_some_and(|agent| !managed.agent.is_same_task(agent)) {
                                return Box::pin(std::future::ready(false));
                            }
                            let claimed = managed.agent.try_claim_idle_stop(|| {
                                self.is_agent_idle_eligible(
                                    conversation_id,
                                    &managed.agent,
                                    now_ms(),
                                    idle_threshold_ms,
                                    slot.reap_on_turn_end.load(Ordering::Acquire),
                                )
                            });
                            if !claimed.is_some_and(|claim| claim.commit()) {
                                return Box::pin(std::future::ready(false));
                            }
                            slot.clone()
                        }
                        LifecycleEntry::TeardownUnconfirmed { slot, .. } if expected.is_none() => slot.clone(),
                        LifecycleEntry::Terminating { .. } | LifecycleEntry::TeardownUnconfirmed { .. } => {
                            return Box::pin(std::future::ready(false));
                        }
                    };
                    let teardown_seq = NEXT_TEARDOWN_SEQ.fetch_add(1, Ordering::Relaxed);
                    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
                    let shared = make_shared_teardown_result(done_rx);
                    slot.revoke_with_wait(shared.clone());
                    occ.insert(LifecycleEntry::Terminating {
                        slot: slot.clone(),
                        teardown_seq,
                        wait: shared.clone(),
                    });
                    Some((slot, teardown_seq, done_tx, shared))
                }
            }
        };
        let Some((slot, teardown_seq, done_tx, shared)) = claimed else {
            return Box::pin(std::future::ready(false));
        };
        self.invalidate_runtime_tokens(conversation_id);
        let agent_type = slot.get().map(|managed| managed.agent.agent_type());
        info!(
            conversation_id = %conversation_id,
            ?agent_type,
            reason = %"IdleTimeout",
            "Idle kill: task removed from manager"
        );
        self.spawn_installed_teardown(
            conversation_id.to_owned(),
            slot,
            teardown_seq,
            Some(AgentKillReason::IdleTimeout),
            done_tx,
            false,
        );
        Box::pin(async move { shared.await.is_ok() })
    }
}

#[async_trait]
impl IWorkerTaskManager for WorkerTaskManagerImpl {
    fn max_leased_idle_ms(&self) -> TimestampMs {
        self.effective_max_leased_idle_ms()
    }

    fn get_task(&self, conversation_id: &str) -> Option<AgentInstance> {
        self.initialised_instance(conversation_id)
    }

    async fn get_or_build_task(
        &self,
        conversation_id: &str,
        mut options: BuildTaskOptions,
    ) -> Result<AgentInstance, AgentError> {
        // `B07` + `B09` + `B10` + `R07`: single-map loop ensuring `G2` NEVER inserts an
        // `OnceCell` while `G1` is `Terminating` or `TeardownUnconfirmed`, and registering
        // a same-generation `BuildPermit` inside the shard lock before building.
        let (slot, build_permit): (TaskSlot, BuildPermit) = loop {
            enum Action {
                Ready(TaskSlot, AgentInstance),
                BuildInSlot(TaskSlot, BuildPermit),
                WaitTerminating(SharedTeardownResult),
                RebuildCapability,
                RetryUnconfirmedTeardown,
            }
            let action = match self.entries.entry(conversation_id.to_owned()) {
                dashmap::mapref::entry::Entry::Vacant(vac) => {
                    let slot = Arc::new(GenerationSlot::new());
                    let permit = slot
                        .try_acquire_build_permit()
                        .expect("freshly created GenerationSlot cannot be revoked");
                    vac.insert(LifecycleEntry::Active { slot: slot.clone() });
                    Action::BuildInSlot(slot, permit)
                }
                dashmap::mapref::entry::Entry::Occupied(occ) => match occ.get() {
                    LifecycleEntry::Active { slot } => {
                        if let Some(existing) = slot.get() {
                            if !existing.runtime_capabilities.satisfies(&options.runtime_capabilities) {
                                Action::RebuildCapability
                            } else if !slot.is_revoked() {
                                Action::Ready(Arc::clone(slot), existing.agent.clone())
                            } else {
                                drop(occ);
                                tokio::task::yield_now().await;
                                continue;
                            }
                        } else if let Some(permit) = slot.try_acquire_build_permit() {
                            Action::BuildInSlot(slot.clone(), permit)
                        } else {
                            drop(occ);
                            tokio::task::yield_now().await;
                            continue;
                        }
                    }
                    LifecycleEntry::Terminating { wait, .. } => Action::WaitTerminating(wait.clone()),
                    LifecycleEntry::TeardownUnconfirmed { .. } => Action::RetryUnconfirmedTeardown,
                },
            };
            match action {
                Action::Ready(slot, agent) => {
                    if let AgentInstance::Session(task) = &agent
                        && (task.is_idle_detached()
                            || (agent.runtime_provider_label() == Some("antigravity")
                                && task.refresh_provider_identity_reap()))
                    {
                        if let Some((slot, false)) = self.mark_provider_reap(conversation_id, &agent) {
                            self.observe_provider_reap(conversation_id.to_owned(), agent, slot);
                        }
                        slot.wait_revoked().await;
                        if let Some(wait) = slot.revoked_teardown_wait() {
                            checked_teardown(conversation_id, wait).await?;
                        }
                    } else {
                        return Ok(agent);
                    }
                }
                Action::BuildInSlot(slot, permit) => break (slot, permit),
                Action::WaitTerminating(wait) => {
                    wait.await.map_err(|e| {
                        AgentError::bad_gateway(format!(
                            "previous runtime teardown for {conversation_id} failed to confirm process exit: {e}"
                        ))
                    })?;
                }
                Action::RebuildCapability => {
                    info!(
                        conversation_id,
                        "Rebuilding agent task because runtime capabilities changed"
                    );
                    self.kill_and_wait_checked(conversation_id, Some(AgentKillReason::RuntimeCapabilityChanged))
                        .await?;
                    self.refresh_runtime_token_for_new_task(&mut options);
                }
                Action::RetryUnconfirmedTeardown => {
                    self.kill_and_wait_checked(conversation_id, Some(AgentKillReason::RuntimeRestart))
                        .await?;
                }
            }
        };

        // The driver, rather than the request future, owns the build permit.
        // A startup that is still inside spawn must reach either process
        // registration or its own result before it can be dropped safely.
        let factory = Arc::clone(&self.factory);
        let runtime_capabilities = options.runtime_capabilities.clone();
        let build_slot = Arc::clone(&slot);
        let entries = Arc::clone(&self.entries);
        let id = conversation_id.to_owned();
        let (mut answer, result) = tokio::sync::oneshot::channel();
        let manager = self.clone();
        tokio::spawn(async move {
            let mut initialized_here = false;
            let managed = build_slot
                .cell
                .get_or_try_init(|| async {
                    if build_slot.is_revoked() || answer.is_closed() {
                        return Err(AgentError::internal(format!(
                            "agent task build for {id} was cancelled before startup"
                        )));
                    }
                    let cleanup = &build_slot.startup;
                    if cleanup.has_process() {
                        let error = "an interrupted startup still owns an unconfirmed process";
                        retain_failed_startup(&entries, &id, &build_slot, error);
                        return Err(AgentError::bad_gateway(error));
                    }

                    if matches!(
                        &options.context.kind,
                        crate::session_context::AgentSessionKind::Acp(_)
                            | crate::session_context::AgentSessionKind::Antigravity(_)
                    ) && options
                        .context
                        .runtime_env
                        .iter()
                        .any(|(key, _)| key == AIONUI_RUNTIME_TOKEN_ENV)
                    {
                        // The caller may have prepared options before the old
                        // generation invalidated its helper token.
                        manager.refresh_runtime_token_for_new_task(&mut options);
                    }
                    let built = {
                        let factory = cleanup.scope(async { factory(options).await });
                        tokio::pin!(factory);
                        tokio::select! {
                            biased;
                            built = &mut factory => Some(built),
                            _ = async {
                                tokio::select! {
                                    _ = answer.closed() => {}
                                    _ = build_slot.wait_revoked() => {}
                                }
                                cleanup.wait_registered().await;
                            } => None
                        }
                    };
                    let error = match built {
                        Some(Ok(agent)) if !answer.is_closed() || build_slot.is_revoked() => {
                            cleanup.release();
                            initialized_here = true;
                            return Ok(ManagedAgentTask {
                                agent,
                                runtime_capabilities,
                            });
                        }
                        Some(Ok(agent)) => {
                            cleanup.replace_process(move || {
                                agent.kill_and_wait_checked(Some(AgentKillReason::RuntimeRestart))
                            });
                            AgentError::internal(format!("agent task build for {id} was abandoned"))
                        }
                        Some(Err(error)) => error,
                        None => AgentError::internal(format!("agent task build for {id} was cancelled during startup")),
                    };
                    if let Err(teardown) = cleanup.confirm_termination(false).await {
                        retain_failed_startup(&entries, &id, &build_slot, &teardown);
                        return Err(AgentError::bad_gateway(format!(
                            "{error}; startup process teardown unconfirmed: {teardown}"
                        )));
                    }
                    Err(error)
                })
                .await
                .map(|managed| managed.agent.clone());
            drop(build_permit);
            if initialized_here && let Ok(agent) = &managed {
                manager.observe_session_identity_reap(&id, &build_slot, agent);
            }
            let _ = answer.send(managed);
        });
        let managed = result.await.map_err(|_| {
            AgentError::internal(format!(
                "agent task build driver for {conversation_id} exited unexpectedly"
            ))
        })??;
        if let Some(wait) = slot.revoked_teardown_wait() {
            // `R07`: the generation was revoked while `factory` was in flight or right as
            // `cell` populated. `drop(build_permit)` has now released the teardown supervisor
            // to confirm-reap `managed.agent` once (preserving the caller's exact `AgentKillReason`).
            // Never publish a revoked `G1` instance: await confirmed teardown and fail closed.
            wait.await.map_err(|e| {
                AgentError::bad_gateway(format!(
                    "runtime teardown for {conversation_id} after build revocation failed to confirm process exit: {e}"
                ))
            })?;
            return Err(AgentError::internal(format!(
                "agent task build for {conversation_id} was superseded by concurrent teardown"
            )));
        }
        Ok(managed)
    }

    fn kill(&self, conversation_id: &str, reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        std::mem::drop(self.begin_teardown(conversation_id, reason, false, None));
        Ok(())
    }

    fn kill_and_wait(
        &self,
        conversation_id: &str,
        reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        if let Some(shared) = self.begin_teardown(conversation_id, reason, true, None) {
            let cid = conversation_id.to_owned();
            return Box::pin(async move {
                if let Err(err) = shared.await {
                    warn!(
                        conversation_id = %cid,
                        ?reason,
                        error = %err,
                        "Agent task teardown failed to confirm OS process exit; slot retained in TeardownUnconfirmed"
                    );
                }
            });
        }
        Box::pin(std::future::ready(()))
    }

    fn kill_and_wait_checked(
        &self,
        conversation_id: &str,
        reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AgentError>> + Send>> {
        self.begin_teardown(conversation_id, reason, true, None)
            .map(|shared| checked_teardown(conversation_id, shared))
            .unwrap_or_else(|| Box::pin(std::future::ready(Ok(()))))
    }

    fn kill_matching_task_and_wait(
        &self,
        conversation_id: &str,
        expected: &AgentInstance,
        reason: Option<AgentKillReason>,
    ) -> Option<CheckedTaskTeardown> {
        self.begin_teardown(conversation_id, reason, true, Some(expected))
            .map(|shared| checked_teardown(conversation_id, shared))
    }

    fn kill_if_still_idle(
        &self,
        conversation_id: &str,
        idle_threshold_ms: TimestampMs,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
        self.kill_if_still_idle_inner(conversation_id, idle_threshold_ms, None)
    }

    async fn clear(&self) {
        let keys: Vec<String> = self.entries.iter().map(|r| r.key().clone()).collect();
        let mut waits = Vec::with_capacity(keys.len());
        for key in keys {
            info!(conversation_id = %key, "Clearing agent task");
            waits.push(self.kill_and_wait(&key, None));
        }
        join_all(waits).await;
        let inflight: Vec<SharedTeardownResult> = self
            .entries
            .iter()
            .filter_map(|e| match e.value() {
                LifecycleEntry::Terminating { wait, .. } => Some(wait.clone()),
                LifecycleEntry::Active { .. } | LifecycleEntry::TeardownUnconfirmed { .. } => None,
            })
            .collect();
        let _ = join_all(inflight).await;
    }

    fn active_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.value(), LifecycleEntry::Active { slot } if slot.get().is_some()))
            .count()
    }

    fn active_conversation_ids(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter_map(|entry| match entry.value() {
                LifecycleEntry::Active { slot } if slot.get().is_some() => Some(entry.key().clone()),
                _ => None,
            })
            .collect()
    }

    fn has_active_provider_tasks(&self, provider: &str) -> bool {
        self.active_provider_tasks(provider).next().is_some()
    }

    fn list_in_flight_by_provider(&self, provider: &str) -> Vec<String> {
        let mut ids: Vec<_> = self
            .active_provider_tasks(provider)
            .filter(|(_, agent)| {
                matches!(agent.status(), Some(ConversationStatus::Running)) || agent.live_background_tasks() > 0
            })
            .map(|(id, _)| id)
            .collect();
        ids.sort_unstable();
        ids
    }

    fn reap_by_provider(
        &self,
        provider: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (usize, usize)> + Send>> {
        // Snapshot before taking the lease lock. Each mark and seal rechecks identity.
        self.reap_provider_targets(self.active_provider_tasks(provider).collect(), true)
    }

    fn reap_by_provider_if_fingerprint_mismatch(
        &self,
        provider: &str,
        current_fingerprint: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = (usize, usize)> + Send>> {
        let mut targets: Vec<_> = self
            .active_provider_tasks(provider)
            .filter(|(_, agent)| {
                agent
                    .provider_identity_fingerprint()
                    .as_deref()
                    .is_some_and(|birth| birth != current_fingerprint)
            })
            .collect();
        // The scan's reading can predate a concurrent switch and task build.
        // Recheck each candidate after taking the task snapshot.
        targets.retain(|(_, agent)| match agent {
            AgentInstance::Session(task) => task.provider_identity_mismatched(),
            _ => true,
        });
        self.reap_provider_targets(targets, false)
    }

    fn collect_idle(&self, idle_threshold_ms: TimestampMs) -> Vec<String> {
        let now = now_ms();
        self.entries
            .iter()
            .filter_map(|entry| {
                let slot = match entry.value() {
                    LifecycleEntry::Active { slot } => slot,
                    LifecycleEntry::TeardownUnconfirmed { .. } => {
                        info!(
                            conversation_id = %entry.key(),
                            reason = %"RetryUnconfirmedTeardown",
                            "Idle scan: selecting unconfirmed teardown slot for retry"
                        );
                        return Some(entry.key().clone());
                    }
                    LifecycleEntry::Terminating { .. } => return None,
                };
                let agent = &slot.get()?.agent;
                if !self.is_agent_idle_eligible(
                    entry.key(),
                    agent,
                    now,
                    idle_threshold_ms,
                    slot.reap_on_turn_end.load(Ordering::Acquire),
                ) {
                    return None;
                }

                let agent_type = agent.agent_type();
                let status = agent.status();
                let idle_ms = now.saturating_sub(agent.last_activity_at());
                let idle_class = if status.is_none() { "WarmupOnly" } else { "Finished" };
                info!(
                    conversation_id = %entry.key(),
                    ?agent_type,
                    ?status,
                    idle_ms,
                    threshold_ms = idle_threshold_ms,
                    idle_class = %idle_class,
                    reason = %"IdleTimeout",
                    "Idle scan: selected idle agent"
                );
                Some(entry.key().clone())
            })
            .collect()
    }
}

/// Wired up by `aionui-app` so deleting a conversation tears down its
/// agent process. Without this hook, ACP/aionrs subprocesses keep
/// streaming events for a `conversation_id` whose DB row is already gone
/// (Sentry ELECTRON-1BD).
#[async_trait]
impl OnConversationDelete for WorkerTaskManagerImpl {
    async fn on_conversation_deleted(&self, _user_id: &str, conversation_id: &str) {
        self.kill_and_wait(conversation_id, Some(AgentKillReason::ConversationDeleted))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_task::{IAgentTask, IMockAgent};
    use crate::protocol::events::AgentStreamEvent;
    use crate::runtime_token::RuntimeTokenError;
    use crate::session_context::{
        AcpSessionBuildContext, AgentSessionContext, AgentSessionKind, ConversationContext, WorkspaceContext,
    };
    use crate::types::{CONVERSATION_RUNTIME_CONTEXT_VERSION, SendMessageData};
    use aionui_common::{AgentKillReason, AgentType, ConversationStatus, ProviderWithModel};
    use futures_util::FutureExt;
    use std::sync::atomic::{AtomicI64, Ordering};
    use tokio::sync::broadcast;

    /// A minimal mock agent for testing task manager logic. Lives behind
    /// the `AgentInstance::Mock` trait-object variant so we don't have to
    /// stand up a real `AcpAgentManager` just to exercise lifecycle
    /// dispatch.
    struct MockAgent {
        agent_type: AgentType,
        conversation_id: String,
        workspace: String,
        status: Arc<std::sync::Mutex<Option<ConversationStatus>>>,
        last_activity: AtomicI64,
        live_background_tasks: usize,
        provider_label: Option<&'static str>,
        provider_identity_fingerprint: Option<String>,
        reap_on_turn_end: AtomicBool,
        reap_ready_notify: Arc<tokio::sync::Notify>,
        killed: Arc<std::sync::atomic::AtomicUsize>,
        kill_notify: tokio::sync::Notify,
        event_tx: broadcast::Sender<AgentStreamEvent>,
    }

    impl MockAgent {
        fn new(conversation_id: &str, status: Option<ConversationStatus>) -> Self {
            let (event_tx, _) = broadcast::channel(16);
            Self {
                agent_type: AgentType::Acp,
                conversation_id: conversation_id.to_owned(),
                workspace: "/tmp/test".to_owned(),
                status: Arc::new(std::sync::Mutex::new(status)),
                last_activity: AtomicI64::new(now_ms()),
                live_background_tasks: 0,
                provider_label: None,
                provider_identity_fingerprint: None,
                reap_on_turn_end: AtomicBool::new(false),
                reap_ready_notify: Arc::new(tokio::sync::Notify::new()),
                killed: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                kill_notify: tokio::sync::Notify::new(),
                event_tx,
            }
        }

        fn with_provider_label(mut self, provider_label: &'static str) -> Self {
            self.provider_label = Some(provider_label);
            self
        }

        fn with_provider_identity_fingerprint(mut self, fingerprint: &str) -> Self {
            self.provider_identity_fingerprint = Some(fingerprint.to_owned());
            self
        }

        fn set_status(&self, status: ConversationStatus) {
            *self.status.lock().unwrap() = Some(status);
            self.reap_ready_notify.notify_waiters();
        }

        fn with_kill_counter(mut self, killed: Arc<std::sync::atomic::AtomicUsize>) -> Self {
            self.killed = killed;
            self
        }

        fn with_agent_type(mut self, t: AgentType) -> Self {
            self.agent_type = t;
            self
        }

        fn with_last_activity(mut self, ts: TimestampMs) -> Self {
            self.last_activity = AtomicI64::new(ts);
            self
        }

        fn with_live_background_tasks(mut self, count: usize) -> Self {
            self.live_background_tasks = count;
            self
        }
    }

    #[async_trait::async_trait]
    impl IAgentTask for MockAgent {
        fn agent_type(&self) -> AgentType {
            self.agent_type
        }
        fn conversation_id(&self) -> &str {
            &self.conversation_id
        }
        fn workspace(&self) -> &str {
            &self.workspace
        }
        fn status(&self) -> Option<ConversationStatus> {
            *self.status.lock().unwrap()
        }
        fn last_activity_at(&self) -> TimestampMs {
            self.last_activity.load(Ordering::Relaxed)
        }
        fn live_background_tasks(&self) -> usize {
            self.live_background_tasks
        }
        fn runtime_provider_label(&self) -> Option<&str> {
            self.provider_label.or(match self.agent_type {
                AgentType::Antigravity => Some("antigravity"),
                AgentType::Codex => Some("codex"),
                _ => None,
            })
        }
        fn provider_identity_fingerprint(&self) -> Option<String> {
            self.provider_identity_fingerprint.clone()
        }
        fn reap_on_turn_end(&self) -> bool {
            self.reap_on_turn_end.load(Ordering::Acquire)
        }
        fn mark_reap_on_turn_end(&self) {
            self.reap_on_turn_end.store(true, Ordering::Release);
            self.reap_ready_notify.notify_waiters();
        }
        fn wait_reap_ready(&self) -> Option<BoxFuture<'static, ()>> {
            let status = Arc::clone(&self.status);
            let notify = Arc::clone(&self.reap_ready_notify);
            let background_count = self.live_background_tasks;
            Some(Box::pin(async move {
                loop {
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if background_count == 0
                        && matches!(*status.lock().unwrap(), None | Some(ConversationStatus::Finished))
                    {
                        return;
                    }
                    notified.await;
                }
            }))
        }
        fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
            self.event_tx.subscribe()
        }
        async fn send_message(
            &self,
            _data: SendMessageData,
        ) -> Result<(), crate::protocol::send_error::AgentSendError> {
            Ok(())
        }
        async fn cancel(&self) -> Result<(), AgentError> {
            Ok(())
        }
        fn kill(&self, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
            self.killed.fetch_add(1, Ordering::SeqCst);
            self.kill_notify.notify_one();
            Ok(())
        }
    }

    impl IMockAgent for MockAgent {}

    fn make_options(conversation_id: &str) -> BuildTaskOptions {
        BuildTaskOptions::new(AgentSessionContext {
            conversation: ConversationContext {
                conversation_id: conversation_id.into(),
                user_id: "user-1".into(),
                agent_type: AgentType::Acp,
                source: None,
            },
            workspace: WorkspaceContext {
                path: "/tmp/test".into(),
                stored_path: "/tmp/test".into(),
                is_custom: true,
            },
            model: ProviderWithModel {
                provider_id: "p1".into(),
                model: "test".into(),
                use_model: None,
            },
            skills: vec![],
            runtime_env: vec![],
            team: None,
            kind: AgentSessionKind::Acp(Box::new(AcpSessionBuildContext {
                config: Default::default(),
                team: None,
                belongs_to_team: false,
                session_id: None,
                session_snapshot: None,
                anchor_ticket: None,
            })),
        })
    }

    fn make_team_options_with_runtime_token(conversation_id: &str, runtime_token: &str) -> BuildTaskOptions {
        let mut options = make_options(conversation_id);
        let team = aionui_api_types::TeamSessionBinding {
            team_id: "team-1".into(),
            slot_id: Some("slot-1".into()),
            role: Some("leader".into()),
            runtime_seed: Default::default(),
            mcp: None,
        };
        options.context.team = Some(team.clone());
        if let AgentSessionKind::Acp(context) = &mut options.context.kind {
            context.team = Some(team);
            context.belongs_to_team = true;
        }
        options
            .context
            .runtime_env
            .push((AIONUI_RUNTIME_TOKEN_ENV.to_owned(), runtime_token.to_owned()));
        options.runtime_capabilities.conversation_runtime_context_version = Some(CONVERSATION_RUNTIME_CONTEXT_VERSION);
        options
    }

    fn mock_instance(agent: MockAgent) -> AgentInstance {
        AgentInstance::Mock(Arc::new(agent))
    }

    fn managed_instance(agent: AgentInstance) -> ManagedAgentTask {
        ManagedAgentTask {
            agent,
            runtime_capabilities: RuntimeCapabilities::default(),
        }
    }

    fn make_manager() -> WorkerTaskManagerImpl {
        let factory: AgentFactory = Arc::new(|opts: BuildTaskOptions| {
            async move { Ok(mock_instance(MockAgent::new(opts.conversation_id(), None))) }.boxed()
        });
        WorkerTaskManagerImpl::new(factory)
    }

    #[test]
    fn resolve_max_leased_idle_ms_honors_positive_env_and_falls_back_on_invalid() {
        assert_eq!(resolve_max_leased_idle_ms(Some("12345")), 12_345);
        assert_eq!(resolve_max_leased_idle_ms(Some(" 1 ")), 1);
        assert_eq!(resolve_max_leased_idle_ms(Some("9223372036854775807")), i64::MAX);
        for invalid in [
            None,
            Some(""),
            Some("0"),
            Some("-2"),
            Some("bad"),
            Some("9223372036854775808"),
        ] {
            assert_eq!(resolve_max_leased_idle_ms(invalid), DEFAULT_MAX_LEASED_IDLE_MS);
        }
    }

    #[tokio::test]
    async fn leased_idle_agent_within_max_cap_is_protected_but_exceeding_max_leased_idle_is_reaped() {
        let cap = 120_000;
        let manager = make_manager().with_max_leased_idle_ms_for_test(cap);
        assert_eq!(manager.max_leased_idle_ms(), cap);
        let now = now_ms();
        let within =
            mock_instance(MockAgent::new("within", Some(ConversationStatus::Finished)).with_last_activity(now - 100));
        let overdue = mock_instance(
            MockAgent::new("overdue", Some(ConversationStatus::Finished)).with_last_activity(now - cap - 100),
        );
        let busy = mock_instance(
            MockAgent::new("busy", Some(ConversationStatus::Finished))
                .with_last_activity(now - cap - 100)
                .with_live_background_tasks(1),
        );
        for (id, agent) in [("within", within.clone()), ("overdue", overdue), ("busy", busy)] {
            manager.insert_slot_for_test(
                id,
                Arc::new(GenerationSlot::with_managed_for_test(managed_instance(agent))),
            );
            manager.active_leases.renew(id);
        }

        let exactly_at_cap = within.last_activity_at() + cap;
        assert!(!manager.is_agent_idle_eligible("within", &within, exactly_at_cap, 1, false));
        assert!(manager.is_agent_idle_eligible("within", &within, exactly_at_cap + 1, 1, false));
        assert_eq!(manager.collect_idle(1), vec!["overdue"]);
        assert!(!manager.kill_if_still_idle("within", 1).await);
        assert!(!manager.kill_if_still_idle("busy", 1).await);
        assert!(manager.active_leases.is_active("overdue"));
        assert!(manager.kill_if_still_idle("overdue", 1).await);
        assert!(manager.get_task("overdue").is_none());
    }

    #[tokio::test]
    async fn reap_by_provider_immediately_reaps_idle_leased_tasks_and_spares_other_providers() {
        let manager = make_manager();
        let now = now_ms();
        let target = Arc::new(
            MockAgent::new("target", Some(ConversationStatus::Finished))
                .with_provider_label("codex")
                .with_last_activity(now),
        );
        let other = Arc::new(MockAgent::new("other", None).with_provider_label("claude"));
        let target_instance = AgentInstance::Mock(target.clone());
        assert!(manager.is_agent_idle_eligible("target", &target_instance, now, 0, false));
        for (id, agent) in [
            ("target", target_instance),
            ("other", AgentInstance::Mock(other.clone())),
        ] {
            manager.insert_slot_for_test(
                id,
                Arc::new(GenerationSlot::with_managed_for_test(managed_instance(agent))),
            );
            manager.active_leases.renew(id);
        }

        assert!(manager.has_active_provider_tasks(" CODEX "));
        assert!(manager.list_in_flight_by_provider("codex").is_empty());
        assert_eq!(manager.reap_by_provider(" CODEX ").await, (1, 0));
        assert_eq!(target.killed.load(Ordering::SeqCst), 1);
        assert!(!manager.active_leases.is_active("target"));
        assert!(!manager.has_active_provider_tasks("codex"));
        assert_eq!(other.killed.load(Ordering::SeqCst), 0);
        assert!(manager.active_leases.is_active("other"));
        assert!(manager.has_active_provider_tasks("claude"));
    }

    #[tokio::test]
    async fn reap_by_provider_marks_running_task_and_reaps_immediately_when_turn_ends() {
        let manager = make_manager();
        let id = "running";
        let agent = Arc::new(MockAgent::new(id, Some(ConversationStatus::Running)).with_provider_label("antigravity"));
        manager.insert_slot_for_test(
            id,
            Arc::new(GenerationSlot::with_managed_for_test(managed_instance(
                AgentInstance::Mock(agent.clone()),
            ))),
        );
        manager.active_leases.renew(id);

        assert_eq!(manager.list_in_flight_by_provider(" ANTIGRAVITY "), vec![id]);
        assert_eq!(manager.reap_by_provider("antigravity").await, (0, 1));
        assert!(agent.reap_on_turn_end());
        assert!(!manager.active_leases.is_active(id));
        assert_eq!(agent.killed.load(Ordering::SeqCst), 0);
        manager.active_leases.renew(id);
        assert!(manager.active_leases.is_active(id));
        agent.set_status(ConversationStatus::Finished);

        tokio::time::timeout(std::time::Duration::from_secs(2), agent.kill_notify.notified())
            .await
            .expect("turn-end notification must drive teardown without another idle scan");
        assert_eq!(agent.killed.load(Ordering::SeqCst), 1);
        assert!(manager.get_task(id).is_none());
    }

    #[tokio::test]
    async fn external_antigravity_fingerprint_scan_reaps_old_sessions_even_on_first_tick() {
        for initial_baseline in [None, Some("fp_a")] {
            let manager = Arc::new(make_manager());
            for (id, fingerprint) in [("old", Some("fp_a")), ("replacement", Some("fp_b")), ("isolated", None)] {
                let agent = MockAgent::new(id, None).with_agent_type(AgentType::Antigravity);
                let agent = match fingerprint {
                    Some(value) => agent.with_provider_identity_fingerprint(value),
                    None => agent,
                };
                let slot = GenerationSlot::with_managed_for_test(managed_instance(mock_instance(agent)));
                manager.insert_slot_for_test(id, Arc::new(slot));
                manager.active_leases.renew(id);
            }
            let old = manager.get_task("old").unwrap();
            let replacement = manager.get_task("replacement").unwrap();
            let isolated = manager.get_task("isolated").unwrap();
            let scanner_manager: Arc<dyn IWorkerTaskManager> = manager.clone();
            let probe: crate::idle_scanner::AntigravityIdentityProbe = Arc::new(|| Some("fp_b".into()));
            let mut baseline = initial_baseline.map(str::to_owned);

            crate::idle_scanner::scan_and_cleanup(&scanner_manager, 600_000, 1_800_000, None, &probe, &mut baseline)
                .await;

            assert_eq!(baseline.as_deref(), Some("fp_b"));
            assert!(old.reap_on_turn_end());
            assert!(manager.get_task("old").is_none());
            assert!(!manager.active_leases.is_active("old"));
            for (id, task) in [("replacement", replacement), ("isolated", isolated)] {
                assert!(manager.get_task(id).unwrap().is_same_task(&task));
                assert!(manager.active_leases.is_active(id));
                assert!(!task.reap_on_turn_end());
            }
        }
    }

    struct ReapNotifyingBackend {
        events: broadcast::Sender<aionui_session::SessionEnvelope>,
        terminated: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl aionui_session::SessionBackend for ReapNotifyingBackend {
        async fn dispatch(
            &self,
            command: aionui_session::Command,
        ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
            assert!(matches!(command, aionui_session::Command::Send { .. }));
            Ok(aionui_session::CommandReceipt {
                accepted: true,
                admission: aionui_session::Admission::Started,
                turn_gen: 1,
            })
        }

        fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
            Box::pin(futures_util::stream::unfold(
                self.events.subscribe(),
                |mut receiver| async move { receiver.recv().await.ok().map(|event| (event, receiver)) },
            ))
        }

        fn capabilities(&self) -> aionui_session::Capabilities {
            aionui_session::Capabilities::default()
        }

        async fn terminate(&self) {
            self.terminated.notify_one();
        }
    }

    #[tokio::test]
    async fn idle_detached_acp_session_reaps_with_active_lease_and_rebuilds_on_lookup() {
        let id = "acp-warmup-detach";
        let (events, _) = broadcast::channel(16);
        let terminated = Arc::new(tokio::sync::Notify::new());
        let runtime_tokens = Arc::new(RuntimeTokenService::new());
        let old_token = runtime_tokens.issue_for_runtime("user-1", id, None).unwrap().token;
        let mut options = make_options(id);
        options
            .context
            .runtime_env
            .push((AIONUI_RUNTIME_TOKEN_ENV.to_owned(), old_token.clone()));
        let manager = WorkerTaskManagerImpl::new(Arc::new({
            let events = events.clone();
            let terminated = Arc::clone(&terminated);
            let runtime_tokens = Arc::clone(&runtime_tokens);
            move |options: BuildTaskOptions| {
                let token = options
                    .context
                    .runtime_env
                    .iter()
                    .find(|(key, _)| key == AIONUI_RUNTIME_TOKEN_ENV)
                    .map(|(_, token)| token.as_str());
                assert!(
                    runtime_tokens
                        .validate_for_runtime(token, "user-1", id, RuntimeTokenScope::ConversationHelper)
                        .is_ok(),
                    "each ACP runtime must get a valid helper token"
                );
                let backend = Arc::new(ReapNotifyingBackend {
                    events: events.clone(),
                    terminated: Arc::clone(&terminated),
                });
                Box::pin(async move {
                    Ok(AgentInstance::Session(crate::session_agent::SessionAgentTask::new(
                        AgentType::Acp,
                        options.conversation_id().to_owned(),
                        "user-1".into(),
                        "/w".into(),
                        backend,
                        None,
                    )))
                })
            }
        }))
        .with_runtime_token_service(Arc::clone(&runtime_tokens));
        let first = manager.get_or_build_task(id, options.clone()).await.unwrap();
        manager.active_leases.renew(id);
        assert!(manager.active_leases.is_active(id));

        events
            .send(aionui_session::SessionEnvelope {
                session_id: id.into(),
                turn_gen: 0,
                event: aionui_session::SessionEvent::Detached {
                    exit: None,
                    redacted_summary: None,
                },
            })
            .unwrap();

        let deadline = std::time::Duration::from_secs(5);
        tokio::time::timeout(deadline, terminated.notified())
            .await
            .expect("idle detach must trigger teardown without a lookup or idle scan");
        assert!(!manager.active_leases.is_active(id));
        assert!(manager.get_task(id).is_none());
        assert_eq!(
            runtime_tokens.validate_for_runtime(Some(&old_token), "user-1", id, RuntimeTokenScope::ConversationHelper),
            Err(RuntimeTokenError::Unknown)
        );

        let replacement = tokio::time::timeout(deadline, manager.get_or_build_task(id, options))
            .await
            .expect("lookup must complete after teardown")
            .unwrap();
        assert!(!replacement.is_same_task(&first));
        assert_eq!(replacement.agent_type(), AgentType::Acp);
        assert!(!replacement.reap_on_turn_end());
        manager.clear().await;
    }

    #[tokio::test]
    async fn antigravity_fingerprint_turn_end_reaps_without_scan_and_rebuilds_on_next_use() {
        let id = "agy-fingerprint";
        let current = Arc::new(std::sync::Mutex::new("fp_a"));
        let probe: crate::idle_scanner::AntigravityIdentityProbe = Arc::new({
            let current = Arc::clone(&current);
            move || Some((*current.lock().unwrap()).to_owned())
        });
        let (events, _) = broadcast::channel(16);
        let terminated = Arc::new(tokio::sync::Notify::new());
        let manager = WorkerTaskManagerImpl::new(Arc::new({
            let events = events.clone();
            let terminated = Arc::clone(&terminated);
            move |options| {
                let backend = Arc::new(ReapNotifyingBackend {
                    events: events.clone(),
                    terminated: Arc::clone(&terminated),
                });
                let probe = Arc::clone(&probe);
                Box::pin(async move {
                    Ok(AgentInstance::Session(
                        crate::session_agent::SessionAgentTask::new_antigravity_with_identity_probe_for_test(
                            options.conversation_id().to_owned(),
                            backend,
                            probe,
                        ),
                    ))
                })
            }
        }));
        let first = manager.get_or_build_task(id, make_options(id)).await.unwrap();
        assert_eq!(first.provider_identity_fingerprint().as_deref(), Some("fp_a"));
        manager.active_leases.renew(id);
        let mut stream = first.subscribe();
        let message = SendMessageData {
            content: "test turn".into(),
            msg_id: "fingerprint-message".into(),
            turn_id: None,
            files: Vec::new(),
            inject_skills: Vec::new(),
        };
        first.send_message(message.clone()).await.unwrap();
        assert_eq!(first.status(), Some(ConversationStatus::Running));
        *current.lock().unwrap() = "fp_b";
        assert!(!first.reap_on_turn_end());
        events
            .send(aionui_session::SessionEnvelope {
                session_id: id.into(),
                turn_gen: 1,
                event: aionui_session::SessionEvent::TurnResult {
                    is_error: false,
                    api_error_status: None,
                    result_text: "done".into(),
                    epoch: 0,
                    outcome: aionui_session::TurnOutcome::EndTurn,
                },
            })
            .unwrap();

        let deadline = std::time::Duration::from_secs(5);
        tokio::time::timeout(deadline, async {
            while !matches!(stream.recv().await.unwrap(), AgentStreamEvent::Finish(_)) {}
        })
        .await
        .expect("the real session event pump must publish the turn terminal");
        assert!(first.reap_on_turn_end());
        tokio::time::timeout(deadline, terminated.notified())
            .await
            .expect("terminal identity check must trigger teardown without an idle scan");
        assert!(!manager.active_leases.is_active(id));
        assert_eq!(
            first.send_message(message.clone()).await.unwrap_err().code(),
            Some(aionui_api_types::AgentErrorCode::UserLlmProviderTimeout)
        );

        let replacement = tokio::time::timeout(deadline, manager.get_or_build_task(id, make_options(id)))
            .await
            .unwrap()
            .unwrap();
        assert!(!replacement.is_same_task(&first));
        assert_eq!(replacement.provider_identity_fingerprint().as_deref(), Some("fp_b"));
        assert_eq!(
            manager
                .reap_by_provider_if_fingerprint_mismatch("antigravity", "fp_a")
                .await,
            (0, 0)
        );
        assert!(manager.get_task(id).unwrap().is_same_task(&replacement));

        *current.lock().unwrap() = "fp_c";
        let next = tokio::time::timeout(deadline, manager.get_or_build_task(id, make_options(id)))
            .await
            .unwrap()
            .unwrap();
        assert!(replacement.reap_on_turn_end());
        assert!(!next.is_same_task(&replacement));
        assert_eq!(next.provider_identity_fingerprint().as_deref(), Some("fp_c"));
        next.send_message(message).await.unwrap();
        manager.clear().await;
    }

    #[tokio::test]
    async fn provider_idle_seal_rejects_a_replacement_generation() {
        let manager = make_manager();
        let id = "same-conversation";
        let first = manager.get_or_build_task(id, make_options(id)).await.unwrap();
        manager.kill_and_wait(id, None).await;
        let replacement = manager.get_or_build_task(id, make_options(id)).await.unwrap();
        manager.active_leases.renew(id);

        assert!(manager.mark_provider_reap(id, &first).is_none());
        assert!(manager.active_leases.is_active(id));
        assert!(!manager.kill_if_still_idle_inner(id, 0, Some(&first)).await);
        assert!(manager.get_task(id).unwrap().is_same_task(&replacement));
        assert!(!replacement.reap_on_turn_end());
    }

    #[tokio::test]
    async fn conditional_teardown_never_claims_a_replacement_task() {
        let manager = make_manager();
        let cid = "stale-teardown";
        let a = manager.get_or_build_task(cid, make_options(cid)).await.unwrap();
        manager
            .kill_matching_task_and_wait(cid, &a, None)
            .unwrap()
            .await
            .unwrap();
        let b = manager.get_or_build_task(cid, make_options(cid)).await.unwrap();
        assert!(manager.kill_matching_task_and_wait(cid, &a, None).is_none());
        assert!(manager.get_task(cid).unwrap().is_same_task(&b));
        let first = manager.kill_matching_task_and_wait(cid, &b, None).unwrap();
        assert!(manager.kill_matching_task_and_wait(cid, &a, None).is_none());
        let joined = manager
            .kill_matching_task_and_wait(cid, &b, None)
            .expect("join teardown for same task");
        first.await.unwrap();
        joined.await.unwrap();
    }

    fn capture_logs(max_level: tracing::Level, f: impl FnOnce()) -> String {
        use std::io::Write;
        use std::sync::{Arc, Mutex};
        use tracing_subscriber::fmt;

        #[derive(Clone)]
        struct SharedBuf(Arc<Mutex<Vec<u8>>>);

        impl Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
        let make_writer = {
            let buffer = Arc::clone(&buffer);
            move || SharedBuf(Arc::clone(&buffer))
        };

        let subscriber = fmt::Subscriber::builder()
            .with_max_level(max_level)
            .with_writer(make_writer)
            .with_ansi(false)
            .finish();

        tracing::subscriber::with_default(subscriber, f);

        String::from_utf8(buffer.lock().unwrap().clone()).unwrap()
    }

    /// Two [`AgentInstance`]s point to the same underlying agent iff they
    /// share an `Arc` — check by pointer identity on the inner trait object.
    fn same_mock(a: &AgentInstance, b: &AgentInstance) -> bool {
        match (a, b) {
            (AgentInstance::Mock(x), AgentInstance::Mock(y)) => Arc::ptr_eq(x, y),
            _ => false,
        }
    }

    #[test]
    fn get_task_returns_none_when_empty() {
        let mgr = make_manager();
        assert!(mgr.get_task("nonexistent").is_none());
    }

    #[tokio::test]
    async fn get_or_build_creates_task() {
        let mgr = make_manager();
        let instance = mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        assert_eq!(instance.conversation_id(), "conv-1");
        assert_eq!(mgr.active_count(), 1);
    }

    #[tokio::test]
    async fn active_conversation_ids_returns_initialized_tasks() {
        let mgr = make_manager();
        mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        mgr.get_or_build_task("conv-2", make_options("conv-2")).await.unwrap();

        let mut ids = mgr.active_conversation_ids();
        ids.sort();

        assert_eq!(ids, vec!["conv-1".to_owned(), "conv-2".to_owned()]);
    }

    #[tokio::test]
    async fn get_or_build_returns_existing() {
        let mgr = make_manager();
        let h1 = mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        let h2 = mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        assert!(same_mock(&h1, &h2));
        assert_eq!(mgr.active_count(), 1);
    }

    #[tokio::test]
    async fn get_or_build_rebuilds_when_existing_task_lacks_requested_runtime_context_capability() {
        let mgr = make_manager();
        let h1 = mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        let mut options = make_options("conv-1");
        options.runtime_capabilities.conversation_runtime_context_version = Some(CONVERSATION_RUNTIME_CONTEXT_VERSION);

        let h2 = mgr.get_or_build_task("conv-1", options).await.unwrap();

        assert!(!same_mock(&h1, &h2));
        assert_eq!(mgr.active_count(), 1);
    }

    #[tokio::test]
    async fn capability_rebuild_refreshes_runtime_token_after_killing_existing_task() {
        let runtime_tokens = Arc::new(RuntimeTokenService::new());
        let old_issue = runtime_tokens.issue(
            "user-1",
            "conv-1",
            TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
            [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
        );
        let observed_tokens = Arc::new(std::sync::Mutex::new(Vec::new()));
        let factory: AgentFactory = Arc::new({
            let observed_tokens = Arc::clone(&observed_tokens);
            move |opts: BuildTaskOptions| {
                let observed_tokens = Arc::clone(&observed_tokens);
                async move {
                    if let Some((_, token)) = opts
                        .context
                        .runtime_env
                        .iter()
                        .find(|(key, _)| key == AIONUI_RUNTIME_TOKEN_ENV)
                    {
                        observed_tokens.lock().unwrap().push(token.clone());
                    }
                    Ok(mock_instance(MockAgent::new(opts.conversation_id(), None)))
                }
                .boxed()
            }
        });
        let mgr = WorkerTaskManagerImpl::new(factory).with_runtime_token_service(Arc::clone(&runtime_tokens));
        let h1 = mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        let generation = crate::team_seat::TeamSeatGeneration::new(
            runtime_tokens.team_seats(),
            "team-1".into(),
            "user-1".into(),
            "generation-2".into(),
        );
        let seat = generation.rotate("slot-1", "conv-1", false).unwrap();

        let h2 = mgr
            .get_or_build_task(
                "conv-1",
                make_team_options_with_runtime_token("conv-1", &old_issue.token),
            )
            .await
            .unwrap();

        assert!(!same_mock(&h1, &h2));
        let tokens = observed_tokens.lock().unwrap().clone();
        assert_eq!(tokens.len(), 1);
        assert_ne!(tokens[0], old_issue.token);
        assert_eq!(
            runtime_tokens.validate(
                Some(&old_issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamCall,
                TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
            ),
            Err(RuntimeTokenError::Unknown)
        );
        let claims = runtime_tokens
            .validate_for_runtime(Some(&tokens[0]), "user-1", "conv-1", RuntimeTokenScope::TeamCall)
            .unwrap();
        assert_eq!(claims.team_seat, Some(seat));
        generation.revoke("slot-1");
        assert_eq!(
            runtime_tokens.validate_for_runtime(
                Some(&tokens[0]),
                "user-1",
                "conv-1",
                RuntimeTokenScope::ConversationHelper
            ),
            Err(RuntimeTokenError::GenerationMismatch)
        );
    }

    #[tokio::test]
    async fn get_or_build_is_single_flight_under_concurrency() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_factory = Arc::clone(&calls);
        let factory: AgentFactory = Arc::new(move |opts: BuildTaskOptions| {
            let calls = Arc::clone(&calls_for_factory);
            async move {
                // Simulate a slow build (CLI spawn + initialize handshake).
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(mock_instance(MockAgent::new(opts.conversation_id(), None)))
            }
            .boxed()
        });
        let mgr = Arc::new(WorkerTaskManagerImpl::new(factory));

        // Ten concurrent callers all racing on the same conversation id.
        let mut joins = Vec::new();
        for _ in 0..10 {
            let mgr = Arc::clone(&mgr);
            joins.push(tokio::spawn(async move {
                mgr.get_or_build_task("conv-race", make_options("conv-race")).await
            }));
        }
        let handles: Vec<_> = futures_util::future::join_all(joins)
            .await
            .into_iter()
            .map(|r| r.unwrap().unwrap())
            .collect();

        assert_eq!(calls.load(Ordering::SeqCst), 1, "factory must run only once");
        assert_eq!(mgr.active_count(), 1);
        for h in handles.iter().skip(1) {
            assert!(same_mock(&handles[0], h), "all callers see the same handle");
        }
    }

    #[tokio::test]
    async fn get_or_build_retries_after_failure() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let fail_next = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&fail_next);
        let factory: AgentFactory = Arc::new(move |opts: BuildTaskOptions| {
            let flag = Arc::clone(&flag);
            async move {
                if flag.swap(false, Ordering::SeqCst) {
                    Err(AgentError::internal("first call fails"))
                } else {
                    Ok(mock_instance(MockAgent::new(opts.conversation_id(), None)))
                }
            }
            .boxed()
        });
        let mgr = WorkerTaskManagerImpl::new(factory);

        // First call fails, slot stays empty.
        assert!(mgr.get_or_build_task("conv-1", make_options("conv-1")).await.is_err());
        // Second call retries and succeeds.
        let h = mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        assert_eq!(h.conversation_id(), "conv-1");
        assert_eq!(mgr.active_count(), 1);
    }

    #[tokio::test]
    async fn kill_and_wait_waits_for_in_flight_build_and_kills_result() {
        let build_started = Arc::new(tokio::sync::Notify::new());
        let release_build = Arc::new(tokio::sync::Notify::new());
        let killed = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let factory: AgentFactory = Arc::new({
            let build_started = Arc::clone(&build_started);
            let release_build = Arc::clone(&release_build);
            let killed = Arc::clone(&killed);
            move |opts: BuildTaskOptions| {
                let build_started = Arc::clone(&build_started);
                let release_build = Arc::clone(&release_build);
                let killed = Arc::clone(&killed);
                async move {
                    build_started.notify_one();
                    release_build.notified().await;
                    Ok(mock_instance(
                        MockAgent::new(opts.conversation_id(), None).with_kill_counter(killed),
                    ))
                }
                .boxed()
            }
        });
        let mgr = Arc::new(WorkerTaskManagerImpl::new(factory));

        let build = {
            let mgr = Arc::clone(&mgr);
            tokio::spawn(async move { mgr.get_or_build_task("conv-1", make_options("conv-1")).await })
        };
        build_started.notified().await;

        let wait = mgr.kill_and_wait("conv-1", Some(AgentKillReason::TeamMcpRebuild));
        let wait_task = tokio::spawn(async move {
            wait.await;
        });

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !wait_task.is_finished(),
            "kill_and_wait must wait for the in-flight build before returning"
        );

        release_build.notify_one();
        assert!(
            build.await.unwrap().is_err(),
            "revoked in-flight build must not publish the killed G1 runtime (R07)"
        );
        wait_task.await.unwrap();

        assert_eq!(killed.load(Ordering::SeqCst), 1);
        assert_eq!(mgr.active_count(), 0);
    }

    #[tokio::test]
    async fn kill_and_wait_invalidates_runtime_tokens_for_removed_task() {
        let runtime_tokens = Arc::new(RuntimeTokenService::new());
        let issue = runtime_tokens.issue(
            "user-1",
            "conv-1",
            TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
            [RuntimeTokenScope::TeamContext, RuntimeTokenScope::TeamCall],
        );
        let mgr = make_manager().with_runtime_token_service(Arc::clone(&runtime_tokens));
        mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();

        mgr.kill_and_wait("conv-1", Some(AgentKillReason::IdleTimeout)).await;

        assert_eq!(
            runtime_tokens.validate(
                Some(&issue.token),
                "user-1",
                "conv-1",
                RuntimeTokenScope::TeamCall,
                TEAM_RUNTIME_TOKEN_SESSION_GENERATION,
            ),
            Err(RuntimeTokenError::Unknown)
        );
    }

    #[tokio::test]
    async fn get_task_finds_existing() {
        let mgr = make_manager();
        mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        let handle = mgr.get_task("conv-1");
        assert!(handle.is_some());
        assert_eq!(handle.unwrap().conversation_id(), "conv-1");
    }

    #[tokio::test]
    async fn kill_removes_task() {
        let mgr = make_manager();
        mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        assert_eq!(mgr.active_count(), 1);

        mgr.kill("conv-1", Some(AgentKillReason::IdleTimeout)).unwrap();
        assert_eq!(mgr.active_count(), 0);
        assert!(mgr.get_task("conv-1").is_none());
    }

    #[test]
    fn kill_nonexistent_is_ok() {
        let factory: AgentFactory = Arc::new(|_| async { unreachable!() }.boxed());
        let mgr = WorkerTaskManagerImpl::new(factory);
        assert!(mgr.kill("nothing", None).is_ok());
    }

    #[tokio::test]
    async fn clear_removes_all() {
        let mgr = make_manager();
        mgr.get_or_build_task("conv-1", make_options("conv-1")).await.unwrap();
        mgr.get_or_build_task("conv-2", make_options("conv-2")).await.unwrap();
        assert_eq!(mgr.active_count(), 2);

        mgr.clear().await;
        assert_eq!(mgr.active_count(), 0);
    }

    #[test]
    fn collect_idle_finds_finished_and_warmup_only_stale_acp_tasks() {
        let factory: AgentFactory = Arc::new(|_| async { unreachable!() }.boxed());
        let mgr = WorkerTaskManagerImpl::new(factory);

        // Helper: insert a pre-initialised slot bypassing the async factory path.
        let insert = |id: &str, instance: AgentInstance| {
            mgr.insert_slot_for_test(
                id,
                Arc::new(GenerationSlot::with_managed_for_test(managed_instance(instance))),
            );
        };

        // ACP + Finished + old activity → should be collected
        insert(
            "conv-stale",
            mock_instance(
                MockAgent::new("conv-stale", Some(ConversationStatus::Finished)).with_last_activity(now_ms() - 600_000),
            ),
        );

        // ACP + warmup-only + old activity → should be collected
        insert(
            "conv-warmup-only",
            mock_instance(MockAgent::new("conv-warmup-only", None).with_last_activity(now_ms() - 600_000)),
        );

        // ACP + Finished + recent activity → should NOT be collected
        insert(
            "conv-recent",
            mock_instance(
                MockAgent::new("conv-recent", Some(ConversationStatus::Finished)).with_last_activity(now_ms()),
            ),
        );

        // ACP + Running + old activity → should NOT be collected
        insert(
            "conv-running",
            mock_instance(
                MockAgent::new("conv-running", Some(ConversationStatus::Running))
                    .with_last_activity(now_ms() - 600_000),
            ),
        );

        // Non-ACP (Aionrs) + Finished + old activity → should NOT be collected
        insert(
            "conv-aionrs",
            mock_instance(
                MockAgent::new("conv-aionrs", Some(ConversationStatus::Finished))
                    .with_agent_type(AgentType::Aionrs)
                    .with_last_activity(now_ms() - 600_000),
            ),
        );

        let idle = mgr.collect_idle(300_000); // 5-min threshold
        assert_eq!(idle.len(), 2);
        assert!(idle.contains(&"conv-stale".to_owned()));
        assert!(idle.contains(&"conv-warmup-only".to_owned()));
    }

    #[test]
    fn collect_idle_skips_tasks_with_active_lease() {
        let active_leases = Arc::new(crate::ActiveLeaseRegistry::new());
        active_leases.renew("conv-active");
        let factory: AgentFactory = Arc::new(|_| async { unreachable!() }.boxed());
        let mgr = WorkerTaskManagerImpl::new_with_active_leases(factory, active_leases);

        mgr.insert_slot_for_test(
            "conv-active",
            Arc::new(GenerationSlot::with_managed_for_test(managed_instance(mock_instance(
                MockAgent::new("conv-active", Some(ConversationStatus::Finished))
                    .with_last_activity(now_ms() - 600_000),
            )))),
        );

        let captured = capture_logs(tracing::Level::DEBUG, || {
            let idle = mgr.collect_idle(300_000);
            assert!(idle.is_empty());
        });

        assert!(captured.contains("reason=ActiveLease"));
        assert!(captured.contains("lease_expires_in_ms="));
    }

    // A background task (workflow / background bash / background subagent)
    // legitimately outlives its turn with status=Finished and no frames, so
    // idle_ms alone misreads a busy agent as idle. Live-verified misfire:
    // five IdleTimeout kills over 2026-08-08..10 each cut down a 10-45 min
    // `just push` gate running as a claude background bash.
    #[test]
    fn collect_idle_skips_tasks_with_live_background_tasks() {
        let factory: AgentFactory = Arc::new(|_| async { unreachable!() }.boxed());
        let mgr = WorkerTaskManagerImpl::new(factory);

        mgr.insert_slot_for_test(
            "conv-bg",
            Arc::new(GenerationSlot::with_managed_for_test(managed_instance(mock_instance(
                MockAgent::new("conv-bg", Some(ConversationStatus::Finished))
                    .with_last_activity(now_ms() - 600_000)
                    .with_live_background_tasks(1),
            )))),
        );

        let captured = capture_logs(tracing::Level::INFO, || {
            let idle = mgr.collect_idle(300_000);
            assert!(
                idle.is_empty(),
                "live background task must protect the agent, got {idle:?}"
            );
        });

        assert!(captured.contains("reason=LiveBackgroundTask"));
        assert!(captured.contains("live_background_tasks=1"));
    }

    #[test]
    fn collect_idle_logs_selected_agent_with_idle_fields() {
        let manager = WorkerTaskManagerImpl::new(Arc::new(|_options| {
            async { Err(AgentError::bad_gateway("not used")) }.boxed()
        }));
        let now = now_ms();
        let agent =
            Arc::new(MockAgent::new("conv_idle", Some(ConversationStatus::Finished)).with_last_activity(now - 10_000));
        let slot = Arc::new(GenerationSlot::with_managed_for_test(managed_instance(
            AgentInstance::Mock(agent),
        )));
        manager.insert_slot_for_test("conv_idle", slot);

        let captured = capture_logs(tracing::Level::INFO, || {
            let ids = manager.collect_idle(5_000);
            assert_eq!(ids, vec!["conv_idle".to_owned()]);
        });

        assert!(captured.contains("Idle scan: selected idle agent"));
        assert!(captured.contains("conversation_id=conv_idle"));
        assert!(captured.contains("agent_type=Acp"));
        assert!(captured.contains("status=Some(Finished)"));
        assert!(captured.contains("idle_ms="));
        assert!(captured.contains("threshold_ms=5000"));
        assert!(captured.contains("idle_class=Finished"));
        assert!(captured.contains("reason=IdleTimeout"));
    }

    #[test]
    fn kill_and_wait_logs_idle_task_removed_with_agent_type() {
        let manager = WorkerTaskManagerImpl::new(Arc::new(|_options| {
            async { Err(AgentError::bad_gateway("not used")) }.boxed()
        }));
        let agent = Arc::new(MockAgent::new("conv_idle", Some(ConversationStatus::Finished)));
        let slot = Arc::new(GenerationSlot::with_managed_for_test(managed_instance(
            AgentInstance::Mock(agent),
        )));
        manager.insert_slot_for_test("conv_idle", slot);

        let captured = capture_logs(tracing::Level::INFO, || {
            let wait = manager.kill_and_wait("conv_idle", Some(AgentKillReason::IdleTimeout));
            drop(wait);
        });

        assert!(captured.contains("Idle kill: task removed from manager"));
        assert!(captured.contains("conversation_id=conv_idle"));
        assert!(captured.contains("agent_type=Some(Acp)"));
        assert!(captured.contains("reason=IdleTimeout"));
    }

    #[test]
    fn collect_idle_empty_when_no_tasks() {
        let mgr = make_manager();
        let idle = mgr.collect_idle(300_000);
        assert!(idle.is_empty());
    }

    #[test]
    fn collect_idle_includes_persistent_antigravity_and_respects_background_and_lease_guards() {
        let active_leases = Arc::new(crate::ActiveLeaseRegistry::new());
        active_leases.renew("agy-leased");
        let factory: AgentFactory = Arc::new(|_| async { unreachable!() }.boxed());
        let mgr = WorkerTaskManagerImpl::new_with_active_leases(factory, active_leases);

        let insert = |id: &str, instance: AgentInstance| {
            mgr.insert_slot_for_test(
                id,
                Arc::new(GenerationSlot::with_managed_for_test(managed_instance(instance))),
            );
        };

        insert(
            "agy-finished",
            mock_instance(
                MockAgent::new("agy-finished", Some(ConversationStatus::Finished))
                    .with_agent_type(AgentType::Antigravity)
                    .with_last_activity(now_ms() - 600_000),
            ),
        );
        insert(
            "agy-warmup",
            mock_instance(
                MockAgent::new("agy-warmup", None)
                    .with_agent_type(AgentType::Antigravity)
                    .with_last_activity(now_ms() - 600_000),
            ),
        );
        insert(
            "agy-bg",
            mock_instance(
                MockAgent::new("agy-bg", Some(ConversationStatus::Finished))
                    .with_agent_type(AgentType::Antigravity)
                    .with_last_activity(now_ms() - 600_000)
                    .with_live_background_tasks(1),
            ),
        );
        insert(
            "agy-leased",
            mock_instance(
                MockAgent::new("agy-leased", Some(ConversationStatus::Finished))
                    .with_agent_type(AgentType::Antigravity)
                    .with_last_activity(now_ms() - 600_000),
            ),
        );

        let mut idle = mgr.collect_idle(300_000);
        idle.sort();
        assert_eq!(idle, vec!["agy-finished".to_owned(), "agy-warmup".to_owned()]);
    }

    #[tokio::test]
    async fn get_or_build_task_waits_for_inflight_teardown_even_after_caller_timeout() {
        use std::sync::atomic::AtomicBool;
        use tokio::sync::Notify;

        let g1_teardown_started = Arc::new(Notify::new());
        let g1_teardown_release = Arc::new(Notify::new());
        let g1_teardown_done = Arc::new(AtomicBool::new(false));
        let g2_saw_g1_alive = Arc::new(AtomicBool::new(false));

        struct SlowTerminateBackend {
            started: Arc<Notify>,
            release: Arc<Notify>,
            done: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for SlowTerminateBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn terminate(&self) {
                self.started.notify_waiters();
                self.release.notified().await;
                self.done.store(true, Ordering::SeqCst);
            }
        }

        let gen_seq = Arc::new(AtomicU64::new(0));
        let gen_clone = Arc::clone(&gen_seq);
        let started_f = Arc::clone(&g1_teardown_started);
        let release_f = Arc::clone(&g1_teardown_release);
        let done_f = Arc::clone(&g1_teardown_done);
        let overlap_flag = Arc::clone(&g2_saw_g1_alive);

        let factory: AgentFactory = Arc::new(move |_opts| {
            let cur = gen_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let started = Arc::clone(&started_f);
            let release = Arc::clone(&release_f);
            let done = Arc::clone(&done_f);
            let overlap = Arc::clone(&overlap_flag);
            async move {
                if cur == 1 {
                    let backend: Arc<dyn aionui_session::SessionBackend> =
                        Arc::new(SlowTerminateBackend { started, release, done });
                    let task = crate::session_agent::SessionAgentTask::new(
                        AgentType::Antigravity,
                        "conv-overlap".into(),
                        "user-1".into(),
                        "/w".into(),
                        backend,
                        None,
                    );
                    Ok(AgentInstance::Session(task))
                } else {
                    if !done.load(Ordering::SeqCst) {
                        overlap.store(true, Ordering::SeqCst);
                    }
                    Ok(mock_instance(MockAgent::new(
                        "conv-overlap",
                        Some(ConversationStatus::Finished),
                    )))
                }
            }
            .boxed()
        });

        let mgr = Arc::new(WorkerTaskManagerImpl::new(factory));
        let _g1 = mgr
            .get_or_build_task("conv-overlap", make_options("conv-overlap"))
            .await
            .unwrap();

        // Simulate a caller (`stop_team_runtime_and_agents`) timing out on `kill_and_wait`
        // and dropping the returned future while `G1` teardown is still running!
        let timed_out = tokio::time::timeout(
            std::time::Duration::from_millis(30),
            mgr.kill_and_wait("conv-overlap", Some(AgentKillReason::Archived)),
        )
        .await;
        assert!(
            timed_out.is_err(),
            "precondition: caller timed out while G1 is still terminating"
        );

        // Spawn `get_or_build_task` for `G2`: it MUST block on `self.terminating` until `G1` finishes!
        let mgr_g2 = Arc::clone(&mgr);
        let g2_task = tokio::spawn(async move {
            mgr_g2
                .get_or_build_task("conv-overlap", make_options("conv-overlap"))
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(
            !g2_task.is_finished(),
            "G2 get_or_build_task must wait while G1 teardown is still in flight"
        );

        g1_teardown_release.notify_waiters();
        let _g2 = tokio::time::timeout(std::time::Duration::from_secs(2), g2_task)
            .await
            .expect("G2 unblocks once G1 finishes")
            .expect("join ok")
            .expect("G2 built");
        assert!(g1_teardown_done.load(Ordering::SeqCst));
        assert!(
            !g2_saw_g1_alive.load(Ordering::SeqCst),
            "G2 factory must NEVER execute before G1 teardown has 100% completed"
        );
    }

    #[tokio::test]
    async fn kill_if_still_idle_aborts_when_task_becomes_running_or_leased_after_scan() {
        let active_leases = Arc::new(crate::ActiveLeaseRegistry::new());
        let factory: AgentFactory = Arc::new(|_| async { unreachable!() }.boxed());
        let mgr = WorkerTaskManagerImpl::new_with_active_leases(factory, Arc::clone(&active_leases));

        let running_agent = Arc::new(
            MockAgent::new("conv-woke", Some(ConversationStatus::Running))
                .with_agent_type(AgentType::Antigravity)
                .with_last_activity(now_ms() - 600_000),
        );
        mgr.insert_slot_for_test(
            "conv-woke",
            Arc::new(GenerationSlot::with_managed_for_test(managed_instance(
                AgentInstance::Mock(running_agent),
            ))),
        );

        let leased_agent = Arc::new(
            MockAgent::new("conv-leased-late", Some(ConversationStatus::Finished))
                .with_agent_type(AgentType::Antigravity)
                .with_last_activity(now_ms() - 600_000),
        );
        mgr.insert_slot_for_test(
            "conv-leased-late",
            Arc::new(GenerationSlot::with_managed_for_test(managed_instance(
                AgentInstance::Mock(leased_agent),
            ))),
        );
        active_leases.renew("conv-leased-late");

        assert!(
            !mgr.kill_if_still_idle("conv-woke", 300_000).await,
            "atomic recheck must refuse to kill an agent that transitioned to Running"
        );
        assert!(mgr.get_task("conv-woke").is_some());

        assert!(
            !mgr.kill_if_still_idle("conv-leased-late", 300_000).await,
            "atomic recheck must refuse to kill an agent that renewed an active lease"
        );
        assert!(mgr.get_task("conv-leased-late").is_some());
    }

    #[tokio::test]
    async fn unconfirmed_teardown_blocks_next_generation_until_retry_succeeds_and_instant_teardown_never_strands() {
        use std::sync::atomic::AtomicBool;

        let fail_kill = Arc::new(AtomicBool::new(true));
        let g2_built = Arc::new(AtomicBool::new(false));

        struct FlakyKillBackend {
            fail_kill: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for FlakyKillBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn terminate(&self) {}
            async fn terminate_checked(&self) -> Result<(), aionui_session::BackendError> {
                if self.fail_kill.load(Ordering::SeqCst) {
                    Err(aionui_session::BackendError::Transport(
                        "TerminateJobObject ACCESS_DENIED".into(),
                    ))
                } else {
                    Ok(())
                }
            }
        }

        let gen_seq = Arc::new(AtomicU64::new(0));
        let gen_clone = Arc::clone(&gen_seq);
        let fail_clone = Arc::clone(&fail_kill);
        let g2_clone = Arc::clone(&g2_built);

        let factory: AgentFactory = Arc::new(move |_opts| {
            let cur = gen_clone.fetch_add(1, Ordering::SeqCst) + 1;
            let fail_kill = Arc::clone(&fail_clone);
            let g2_built = Arc::clone(&g2_clone);
            async move {
                if cur == 1 {
                    let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(FlakyKillBackend { fail_kill });
                    let task = crate::session_agent::SessionAgentTask::new(
                        AgentType::Antigravity,
                        "conv-unconfirmed".into(),
                        "user-1".into(),
                        "/w".into(),
                        backend,
                        None,
                    );
                    Ok(AgentInstance::Session(task))
                } else {
                    g2_built.store(true, Ordering::SeqCst);
                    Ok(mock_instance(MockAgent::new(
                        "conv-unconfirmed",
                        Some(ConversationStatus::Finished),
                    )))
                }
            }
            .boxed()
        });

        let mgr = WorkerTaskManagerImpl::new(factory);
        let _g1 = mgr
            .get_or_build_task("conv-unconfirmed", make_options("conv-unconfirmed"))
            .await
            .unwrap();

        let err = mgr
            .kill_and_wait_checked("conv-unconfirmed", Some(AgentKillReason::RuntimeRestart))
            .await
            .expect_err("failed terminate_checked must surface as Err");
        assert!(err.to_string().contains("ACCESS_DENIED"));

        // G2 MUST be blocked while G1 teardown remains unconfirmed (`B07`).
        let g2_attempt = mgr
            .get_or_build_task("conv-unconfirmed", make_options("conv-unconfirmed"))
            .await;
        assert!(g2_attempt.is_err());
        assert!(
            !g2_built.load(Ordering::SeqCst),
            "G2 factory must never run while G1 teardown is unconfirmed"
        );

        // Once retry succeeds (instant zero-yield completion, testing `B10`), G2 builds cleanly!
        fail_kill.store(false, Ordering::SeqCst);
        let g2 = mgr
            .get_or_build_task("conv-unconfirmed", make_options("conv-unconfirmed"))
            .await
            .expect("retry succeeds and unblocks G2 without stranding Terminating");
        assert_eq!(g2.conversation_id(), "conv-unconfirmed");
        assert!(g2_built.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn cloned_session_send_message_and_kill_if_still_idle_are_mutually_exclusive() {
        use tokio::sync::Notify;

        let dispatch_entered = Arc::new(Notify::new());
        let dispatch_release = Arc::new(Notify::new());

        struct SlowSendBackend {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for SlowSendBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                self.entered.notify_waiters();
                self.release.notified().await;
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn terminate(&self) {}
        }

        let entered = Arc::clone(&dispatch_entered);
        let release = Arc::clone(&dispatch_release);
        let factory: AgentFactory = Arc::new(move |_opts| {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            async move {
                let backend: Arc<dyn aionui_session::SessionBackend> = Arc::new(SlowSendBackend { entered, release });
                let task = crate::session_agent::SessionAgentTask::new(
                    AgentType::Antigravity,
                    "conv-idle-race".into(),
                    "user-1".into(),
                    "/w".into(),
                    backend,
                    None,
                );
                Ok(AgentInstance::Session(task))
            }
            .boxed()
        });
        let mgr = Arc::new(WorkerTaskManagerImpl::new(factory));
        let cloned_handle = mgr
            .get_or_build_task("conv-idle-race", make_options("conv-idle-race"))
            .await
            .unwrap();

        // Cloned handle enters `send_message` (`B11`): `kill_if_still_idle` MUST see
        // `active_sends > 0` via `IdleAdmissionGate` and refuse to reap!
        let send_handle = cloned_handle.clone();
        let send_task = tokio::spawn(async move {
            send_handle
                .send_message(SendMessageData {
                    content: "hello".into(),
                    msg_id: "m-race".into(),
                    turn_id: None,
                    files: Vec::new(),
                    inject_skills: Vec::new(),
                })
                .await
        });
        dispatch_entered.notified().await;

        assert!(
            !mgr.kill_if_still_idle("conv-idle-race", 0).await,
            "kill_if_still_idle must abort while a cloned AgentInstance has an in-flight send"
        );
        assert!(mgr.get_task("conv-idle-race").is_some());

        dispatch_release.notify_waiters();
        send_task.await.unwrap().expect("in-flight send succeeds");
    }

    #[tokio::test]
    async fn fast_background_teardown_before_wait_never_strands_terminating_entry() {
        // `B10` ("后台先完成"): calling sync `kill()` spawns an immediate zero-yield
        // teardown that finishes BEFORE any caller awaits or rebuilds. Because
        // `LifecycleEntry::Terminating` is installed inside the shard lock BEFORE
        // spawning the teardown task, the background completion always removes its
        // own entry and subsequent `get_or_build_task` builds `G2` immediately.
        let builds = Arc::new(AtomicU64::new(0));
        let builds_f = Arc::clone(&builds);
        let factory: AgentFactory = Arc::new(move |opts| {
            let generation = builds_f.fetch_add(1, Ordering::SeqCst) + 1;
            let cid = opts.context.conversation.conversation_id.clone();
            async move {
                Ok(mock_instance(
                    MockAgent::new(&cid, Some(ConversationStatus::Finished)).with_last_activity(generation as i64),
                ))
            }
            .boxed()
        });
        let mgr = WorkerTaskManagerImpl::new(factory);
        let g1 = mgr
            .get_or_build_task("conv-fast-exit", make_options("conv-fast-exit"))
            .await
            .unwrap();
        assert_eq!(g1.last_activity_at(), 1);

        mgr.kill("conv-fast-exit", Some(AgentKillReason::RuntimeRestart))
            .unwrap();
        // Let background teardown complete BEFORE any rebuild runs.
        for _ in 0..20 {
            if !mgr.entries.contains_key("conv-fast-exit") {
                break;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            !mgr.entries.contains_key("conv-fast-exit"),
            "fast background teardown must remove its Terminating entry cleanly without stranding (B10)"
        );

        let g2 = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            mgr.get_or_build_task("conv-fast-exit", make_options("conv-fast-exit")),
        )
        .await
        .expect("G2 must not spin in a Terminating loop (B10)")
        .expect("G2 builds cleanly");
        assert_eq!(g2.last_activity_at(), 2);
    }

    #[tokio::test]
    async fn live_background_task_registration_and_lease_renewal_block_kill_if_still_idle() {
        let active_leases = Arc::new(crate::ActiveLeaseRegistry::new());
        let factory: AgentFactory = Arc::new(|_| async { unreachable!() }.boxed());
        let mgr = WorkerTaskManagerImpl::new_with_active_leases(factory, Arc::clone(&active_leases));

        struct DummyBackend;
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for DummyBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                Ok(aionui_session::CommandReceipt {
                    accepted: true,
                    admission: aionui_session::Admission::Started,
                    turn_gen: 1,
                })
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn terminate(&self) {}
        }

        let task = crate::session_agent::SessionAgentTask::new(
            AgentType::Antigravity,
            "conv-bg-gate".into(),
            "user-1".into(),
            "/w".into(),
            Arc::new(DummyBackend),
            None,
        );
        // Simulate background task registered inside `IdleAdmissionGate` (`B11`):
        task.idle_gate().set_live_background_tasks(1);
        mgr.insert_slot_for_test(
            "conv-bg-gate",
            Arc::new(GenerationSlot::with_managed_for_test(managed_instance(
                AgentInstance::Session(task.clone()),
            ))),
        );

        assert!(
            !mgr.kill_if_still_idle("conv-bg-gate", 0).await,
            "live background task inside IdleAdmissionGate must veto kill_if_still_idle (B11)"
        );
        assert!(mgr.get_task("conv-bg-gate").is_some());

        // Clear background task, renew active lease -> still protected under `ActiveLeaseRegistry::admission_lock`!
        task.idle_gate().set_live_background_tasks(0);
        active_leases.renew("conv-bg-gate");
        assert!(
            !mgr.kill_if_still_idle("conv-bg-gate", 0).await,
            "active lease must veto kill_if_still_idle (B11)"
        );
        assert!(mgr.get_task("conv-bg-gate").is_some());
        task.kill_and_wait(None).await;
    }

    #[tokio::test]
    async fn revoked_pre_factory_and_in_flight_builders_never_spawn_or_leak_g1() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use tokio::sync::Notify;

        // Part 1 (`R07`): A pre-empted builder holding a `BuildPermit` on an empty slot
        // BEFORE entering `factory` MUST keep teardown waiting until its permit drains,
        // and once resumed MUST abort without ever invoking `factory` for `G1`!
        let factory_calls = Arc::new(AtomicUsize::new(0));
        let fc = Arc::clone(&factory_calls);
        let factory1: AgentFactory = Arc::new(move |opts| {
            let n = fc.fetch_add(1, Ordering::SeqCst) + 1;
            let cid = opts.context.conversation.conversation_id.clone();
            async move {
                Ok(mock_instance(
                    MockAgent::new(&cid, Some(ConversationStatus::Finished)).with_last_activity(n as i64),
                ))
            }
            .boxed()
        });
        let mgr1 = Arc::new(WorkerTaskManagerImpl::new(factory1));
        let pre_slot = Arc::new(GenerationSlot::empty_for_test());
        let held_permit = pre_slot
            .try_acquire_build_permit()
            .expect("empty slot grants pre-revocation permit");
        mgr1.insert_slot_for_test("conv-r07-pre", Arc::clone(&pre_slot));

        let mgr1_kill = Arc::clone(&mgr1);
        let kill_task = tokio::spawn(async move {
            mgr1_kill
                .kill_and_wait_checked("conv-r07-pre", Some(AgentKillReason::RuntimeRestart))
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        assert!(
            !kill_task.is_finished(),
            "teardown MUST wait while pre-empted builder still holds a BuildPermit (R07)"
        );

        // Pre-empted builder resumes and tries `cell.get_or_try_init` after revocation:
        let slot_check = Arc::clone(&pre_slot);
        let stale_init = pre_slot
            .cell
            .get_or_try_init(|| async move {
                if slot_check.is_revoked() {
                    return Err(AgentError::internal("revoked before factory"));
                }
                panic!("revoked builder must never run factory for G1 (R07)");
            })
            .await;
        assert!(stale_init.is_err());
        drop(held_permit);

        kill_task
            .await
            .expect("join ok")
            .expect("teardown completes once revoked builder drains");
        assert_eq!(factory_calls.load(Ordering::SeqCst), 0);

        let g2 = mgr1
            .get_or_build_task("conv-r07-pre", make_options("conv-r07-pre"))
            .await
            .expect("G2 builds cleanly after G1 builder drained");
        assert_eq!(g2.last_activity_at(), 1);

        // Part 2 (`R07`): Builder ALREADY inside `factory` when `kill_and_wait_checked` fires:
        // teardown waits for `factory` + confirmed reap of the newly minted `G1`, `G1` is
        // never published, and `G2` builds only AFTER `G1` is confirmed reaped!
        let g1_entered_factory = Arc::new(Notify::new());
        let g1_finish_factory = Arc::new(Notify::new());
        let g1_reaped = Arc::new(AtomicBool::new(false));
        let g2_saw_unreaped_g1 = Arc::new(AtomicBool::new(false));
        let seq = Arc::new(AtomicUsize::new(0));

        struct ReapTrackingBackend {
            reaped: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for ReapTrackingBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                unreachable!()
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn terminate_checked(&self) -> Result<(), aionui_session::BackendError> {
                self.reaped.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let entered_f = Arc::clone(&g1_entered_factory);
        let finish_f = Arc::clone(&g1_finish_factory);
        let reaped_f = Arc::clone(&g1_reaped);
        let saw_unreaped_f = Arc::clone(&g2_saw_unreaped_g1);
        let seq_f = Arc::clone(&seq);
        let factory2: AgentFactory = Arc::new(move |opts| {
            let cur = seq_f.fetch_add(1, Ordering::SeqCst) + 1;
            let entered = Arc::clone(&entered_f);
            let finish = Arc::clone(&finish_f);
            let reaped = Arc::clone(&reaped_f);
            let saw_unreaped = Arc::clone(&saw_unreaped_f);
            let cid = opts.context.conversation.conversation_id.clone();
            async move {
                if cur == 1 {
                    entered.notify_waiters();
                    finish.notified().await;
                    let task = crate::session_agent::SessionAgentTask::new(
                        AgentType::Antigravity,
                        cid,
                        "user-1".into(),
                        "/w".into(),
                        Arc::new(ReapTrackingBackend { reaped }),
                        None,
                    );
                    Ok(AgentInstance::Session(task))
                } else {
                    if !reaped.load(Ordering::SeqCst) {
                        saw_unreaped.store(true, Ordering::SeqCst);
                    }
                    Ok(mock_instance(
                        MockAgent::new(&cid, Some(ConversationStatus::Finished)).with_last_activity(200),
                    ))
                }
            }
            .boxed()
        });
        let mgr2 = Arc::new(WorkerTaskManagerImpl::new(factory2));
        let mgr2_g1 = Arc::clone(&mgr2);
        let g1_build = tokio::spawn(async move {
            mgr2_g1
                .get_or_build_task("conv-r07-inflight", make_options("conv-r07-inflight"))
                .await
        });
        g1_entered_factory.notified().await;

        let mgr2_kill = Arc::clone(&mgr2);
        let kill_inflight = tokio::spawn(async move {
            mgr2_kill
                .kill_and_wait_checked("conv-r07-inflight", Some(AgentKillReason::RuntimeRestart))
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!kill_inflight.is_finished());

        g1_finish_factory.notify_waiters();
        let g1_res = g1_build.await.expect("g1 build join");
        assert!(
            g1_res.is_err(),
            "revoked G1 builder must fail closed and never publish G1"
        );
        kill_inflight
            .await
            .expect("kill join")
            .expect("kill succeeds after G1 reaped");
        assert!(g1_reaped.load(Ordering::SeqCst), "revoked G1 product must be reaped");

        let g2_built = mgr2
            .get_or_build_task("conv-r07-inflight", make_options("conv-r07-inflight"))
            .await
            .expect("G2 builds cleanly");
        assert_eq!(g2_built.last_activity_at(), 200);
        assert!(!g2_saw_unreaped_g1.load(Ordering::SeqCst));
    }

    #[cfg(any(unix, windows))]
    #[tokio::test]
    async fn real_spawn_registry_failure_retains_process_until_retry_confirms_exit() {
        use aionui_common::CommandSpec;
        use aionui_process::{ProcessError, ProcessIdentity, RealSpawner, RegisteredProcess, RegistryStore, Spawner};
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::Duration;
        use tokio::sync::Notify;

        struct FailingRegistry;

        impl RegistryStore for FailingRegistry {
            fn record(&self, _entry: RegisteredProcess) -> Result<(), ProcessError> {
                Err(ProcessError::internal("test registry refused startup record"))
            }

            fn unregister(&self, _id: &ProcessIdentity) -> Result<(), ProcessError> {
                Ok(())
            }

            fn read_all(&self) -> Result<Vec<RegisteredProcess>, ProcessError> {
                Ok(Vec::new())
            }
        }

        let budget = Duration::from_secs(10);
        for cancel_during_spawn in [false, true] {
            let first_kill = Arc::new(Notify::new());
            let retry_started = Arc::new(Notify::new());
            let release_retry = Arc::new(Notify::new());
            let allow_confirmation = Arc::new(AtomicBool::new(false));
            let confirmed_exit = Arc::new(AtomicBool::new(false));
            let factory_calls = Arc::new(AtomicUsize::new(0));
            let attempts = Arc::new(AtomicUsize::new(0));
            let spawner = Arc::new(
                RealSpawner::new(Arc::new(FailingRegistry), uuid::Uuid::new_v4(), "test-machine")
                    .with_startup_termination({
                        let first_kill = Arc::clone(&first_kill);
                        let retry_started = Arc::clone(&retry_started);
                        let release_retry = Arc::clone(&release_retry);
                        let allow_confirmation = Arc::clone(&allow_confirmation);
                        let confirmed_exit = Arc::clone(&confirmed_exit);
                        move |process, grace| {
                            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                            let first_kill = Arc::clone(&first_kill);
                            let retry_started = Arc::clone(&retry_started);
                            let release_retry = Arc::clone(&release_retry);
                            let allow_confirmation = Arc::clone(&allow_confirmation);
                            let confirmed_exit = Arc::clone(&confirmed_exit);
                            async move {
                                if attempt == 0 && cancel_during_spawn {
                                    first_kill.notify_one();
                                    std::future::pending::<()>().await;
                                }
                                if !allow_confirmation.load(Ordering::SeqCst) {
                                    return Err(ProcessError::internal("test startup exit unconfirmed"));
                                }
                                retry_started.notify_one();
                                release_retry.notified().await;
                                process.kill(grace).await?;
                                confirmed_exit.store(true, Ordering::SeqCst);
                                Ok(())
                            }
                        }
                    }),
            );
            let factory: AgentFactory = Arc::new({
                let factory_calls = Arc::clone(&factory_calls);
                let confirmed_exit = Arc::clone(&confirmed_exit);
                move |opts| {
                    let call = factory_calls.fetch_add(1, Ordering::SeqCst);
                    let spawner = Arc::clone(&spawner);
                    let confirmed_exit = Arc::clone(&confirmed_exit);
                    async move {
                        if call == 0 {
                            #[cfg(windows)]
                            let (command, args) = ("cmd.exe", vec!["/d", "/c", "set /p aionui_test_line="]);
                            #[cfg(unix)]
                            let (command, args) = ("sh", vec!["-c", "IFS= read -r aionui_test_line"]);
                            let spec = CommandSpec {
                                command: command.into(),
                                args: args.into_iter().map(str::to_owned).collect(),
                                env: Vec::new(),
                                cwd: None,
                            };
                            let error = spawner
                                .spawn(spec, &[], "r07-test")
                                .await
                                .err()
                                .expect("registry failure");
                            return Err(AgentError::internal(error.to_string()));
                        }
                        assert!(confirmed_exit.load(Ordering::SeqCst), "G2 started before G1 was reaped");
                        Ok(mock_instance(MockAgent::new(
                            &opts.context.conversation.conversation_id,
                            Some(ConversationStatus::Finished),
                        )))
                    }
                    .boxed()
                }
            });
            let manager = Arc::new(WorkerTaskManagerImpl::new(factory));
            let cid = "conv-registry-failure";
            let first = {
                let manager = Arc::clone(&manager);
                tokio::spawn(async move { manager.get_or_build_task(cid, make_options(cid)).await })
            };
            if cancel_during_spawn {
                tokio::time::timeout(budget, first_kill.notified()).await.unwrap();
                first.abort();
                assert!(first.await.err().unwrap().is_cancelled());
            } else {
                let error = tokio::time::timeout(budget, first)
                    .await
                    .unwrap()
                    .unwrap()
                    .err()
                    .expect("startup failure");
                assert!(error.to_string().contains("test registry refused startup record"));
                assert!(error.to_string().contains("test startup exit unconfirmed"));
            }
            tokio::time::timeout(budget, async {
                while !matches!(
                    manager.entries.get(cid).as_deref(),
                    Some(LifecycleEntry::TeardownUnconfirmed { .. })
                ) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();

            let error = tokio::time::timeout(budget, manager.get_or_build_task(cid, make_options(cid)))
                .await
                .unwrap()
                .err()
                .expect("G2 blocked by unconfirmed exit");
            assert!(error.to_string().contains("test startup exit unconfirmed"));
            assert_eq!(factory_calls.load(Ordering::SeqCst), 1);
            assert!(matches!(
                manager.entries.get(cid).as_deref(),
                Some(LifecycleEntry::TeardownUnconfirmed { .. })
            ));

            allow_confirmation.store(true, Ordering::SeqCst);
            let next = {
                let manager = Arc::clone(&manager);
                tokio::spawn(async move { manager.get_or_build_task(cid, make_options(cid)).await })
            };
            tokio::time::timeout(budget, retry_started.notified()).await.unwrap();
            assert!(!next.is_finished());
            assert_eq!(factory_calls.load(Ordering::SeqCst), 1);
            release_retry.notify_one();
            tokio::time::timeout(budget, next).await.unwrap().unwrap().unwrap();
            assert_eq!(factory_calls.load(Ordering::SeqCst), 2);
            manager.kill_and_wait_checked(cid, None).await.unwrap();
        }
    }

    #[test]
    fn teardown_dropped_before_first_poll_is_retryable() {
        let factory: AgentFactory = Arc::new(|opts| {
            async move {
                let cid = opts.context.conversation.conversation_id;
                Ok(mock_instance(MockAgent::new(&cid, Some(ConversationStatus::Finished))))
            }
            .boxed()
        });
        let manager = WorkerTaskManagerImpl::new(factory);
        let cid = "teardown-before-first-poll";
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(manager.get_or_build_task(cid, make_options(cid)))
            .unwrap();
        let wait = {
            let _entered = runtime.enter();
            manager.begin_teardown(cid, None, true, None).unwrap()
        };
        assert!(matches!(
            manager.entries.get(cid).as_deref(),
            Some(LifecycleEntry::Terminating { .. })
        ));
        // This runtime has no workers. Closing it without a second block_on
        // drops the scheduled teardown future before its first poll.
        runtime.shutdown_background();
        let retry = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(retry.block_on(wait).unwrap_err().contains("aborted unexpectedly"));
        assert!(matches!(
            manager.entries.get(cid).as_deref(),
            Some(LifecycleEntry::TeardownUnconfirmed { .. })
        ));
        retry.block_on(manager.kill_and_wait_checked(cid, None)).unwrap();
        assert!(!manager.entries.contains_key(cid));
    }

    #[tokio::test]
    async fn aborted_teardown_task_transitions_to_unconfirmed_and_surfaces_error() {
        use std::sync::atomic::AtomicBool;

        // `R08`: 1) Dropped oneshot sender NEVER resolves as `Ok(())`!
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        drop(tx);
        let shared = make_shared_teardown_result(rx);
        let closed_err = shared
            .await
            .expect_err("closed oneshot channel must be treated as unconfirmed teardown Err (R08)");
        assert!(closed_err.contains("aborted"));

        // `R08`: 2) If a background teardown task panics before calling `guard.finish(...)`,
        // `TeardownCompletionGuard::drop` MUST transition `Terminating` -> `TeardownUnconfirmed`
        // (never stranding `Terminating` in an infinite loop) AND notify waiters with `Err`!
        let panic_on_first_kill = Arc::new(AtomicBool::new(true));
        struct PanickingOnceBackend {
            panic_first: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl aionui_session::SessionBackend for PanickingOnceBackend {
            async fn dispatch(
                &self,
                _cmd: aionui_session::Command,
            ) -> Result<aionui_session::CommandReceipt, aionui_session::BackendError> {
                unreachable!()
            }
            fn events(&self) -> futures_util::stream::BoxStream<'static, aionui_session::SessionEnvelope> {
                Box::pin(futures_util::stream::empty())
            }
            fn capabilities(&self) -> aionui_session::Capabilities {
                aionui_session::Capabilities::default()
            }
            async fn terminate_checked(&self) -> Result<(), aionui_session::BackendError> {
                if self.panic_first.swap(false, Ordering::SeqCst) {
                    panic!("simulated teardown task panic for R08");
                }
                Ok(())
            }
        }

        let pf = Arc::clone(&panic_on_first_kill);
        let builds = Arc::new(AtomicU64::new(0));
        let builds_f = Arc::clone(&builds);
        let factory: AgentFactory = Arc::new(move |opts| {
            let gen_no = builds_f.fetch_add(1, Ordering::SeqCst) + 1;
            let pf = Arc::clone(&pf);
            let cid = opts.context.conversation.conversation_id.clone();
            async move {
                if gen_no == 1 {
                    let task = crate::session_agent::SessionAgentTask::new(
                        AgentType::Antigravity,
                        cid,
                        "user-1".into(),
                        "/w".into(),
                        Arc::new(PanickingOnceBackend { panic_first: pf }),
                        None,
                    );
                    Ok(AgentInstance::Session(task))
                } else {
                    Ok(mock_instance(
                        MockAgent::new(&cid, Some(ConversationStatus::Finished)).with_last_activity(999),
                    ))
                }
            }
            .boxed()
        });
        let mgr = WorkerTaskManagerImpl::new(factory);
        let _g1 = mgr
            .get_or_build_task("conv-r08-panic", make_options("conv-r08-panic"))
            .await
            .unwrap();

        let err = mgr
            .kill_and_wait_checked("conv-r08-panic", Some(AgentKillReason::RuntimeRestart))
            .await
            .expect_err("panicked teardown task must return Err instead of Ok(()) (R08)");
        assert!(err.to_string().contains("aborted unexpectedly"));
        assert!(
            matches!(
                mgr.entries.get("conv-r08-panic").as_deref(),
                Some(LifecycleEntry::TeardownUnconfirmed { .. })
            ),
            "TeardownCompletionGuard::drop must move entry from Terminating to retryable TeardownUnconfirmed (R08)"
        );

        // Next `get_or_build_task` retries the unconfirmed teardown (which now succeeds!)
        // without spinning forever on a stranded `Terminating` entry, then builds `G2`!
        let g2 = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            mgr.get_or_build_task("conv-r08-panic", make_options("conv-r08-panic")),
        )
        .await
        .expect("must not spin on stranded Terminating (R08)")
        .expect("retry teardown succeeds and builds G2");
        assert_eq!(g2.last_activity_at(), 999);
    }
}
